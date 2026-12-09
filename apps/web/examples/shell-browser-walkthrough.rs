//! Browser smoke of the signed-in shell, against an explicitly supplied
//! disposable DATABASE_URL. A change to the shell's front-end files alone runs
//! this walkthrough instead of all of them (`scripts/select-walkthroughs.py`).
//!
//! The real host serves the walkthrough fixture on a free local port, and a
//! headless Chromium, driven over a private DevTools pipe, signs in as the
//! fixture's manager and uses the shell. The run checks that:
//!
//! - a My settings page the account had pinned before, and one reached and
//!   pinned in this session, show the My settings icon in the pinned bar;
//! - a pinned page of the menu shows its menu icon, and a pinned page with no
//!   menu entry shows its label alone;
//! - the pins and their icons are the same after a reload;
//! - no browser process is left behind.
//!
//! Each line says what was checked; a line starting `FAIL` makes the run exit
//! non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_SHELL_BROWSER=yes, DATABASE_URL and
//! WALKTHROUGH_CHROMIUM (a sandbox-capable Chromium or Chrome).
use bilibi_database::{Error, Result};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{sleep, timeout, Instant},
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const EMAIL: &str = "manager@example.test";
/// A My settings page the account pinned before this session, with no icon.
const SAVED: &str = "/settings/profile";
/// A My settings page reached and pinned in the session.
const REACHED: &str = "/settings/appearance";
/// A page with its own menu entry, and so its own icon.
const MENU: &str = "/companies";
/// A record page: no menu entry, so no icon.
const RECORD: &str = "/companies/1";
const WAIT: Duration = Duration::from_secs(60);

struct Run {
    failures: u32,
}
impl Run {
    fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}
fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("walkthrough: {error:?}");
    Error::Internal
}

/// One headless Chromium on a profile of its own, and its one page. It exits
/// when the pipe closes, so a killed run leaves none behind either.
struct Browser {
    child: Child,
    tx: ChildStdin,
    rx: BufReader<ChildStdout>,
    profile: PathBuf,
    session: Option<String>,
    next: u64,
}
impl Browser {
    async fn launch(binary: &str) -> Result<Self> {
        // Chromium puts Unix sockets under TMPDIR, whose path must stay short.
        let profile =
            PathBuf::from("/tmp").join(format!("bilibi-shell-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&profile).map_err(internal)?;
        let mut child = Command::new("sh")
            // DevTools reads commands on fd 3 and answers on fd 4.
            .arg("-c")
            .arg(r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#)
            .arg(binary)
            .args([
                "--headless",
                "--remote-debugging-pipe",
                "--window-size=1280,900",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-extensions",
                "--disable-sync",
                "--disable-dev-shm-usage",
                "--disable-gpu",
            ])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .env("TMPDIR", &profile)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(internal)?;
        let tx = child.stdin.take().ok_or(Error::Internal)?;
        let rx = BufReader::new(child.stdout.take().ok_or(Error::Internal)?);
        Ok(Self {
            child,
            tx,
            rx,
            profile,
            session: None,
            next: 0,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let mut message = json!({"id":self.next,"method":method,"params":params});
        if let Some(session) = &self.session {
            message["sessionId"] = json!(session);
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        self.tx.write_all(&bytes).await.map_err(internal)?;
        loop {
            let mut reply = Vec::new();
            let read = timeout(WAIT, self.rx.read_until(0, &mut reply))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            if read == 0 {
                eprintln!("walkthrough: Chromium closed its pipe during {method}");
                return Err(Error::Internal);
            }
            reply.pop();
            let reply: Value = serde_json::from_slice(&reply).map_err(internal)?;
            if reply["id"].as_u64() != Some(self.next) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(internal((method, error)));
            }
            return Ok(reply["result"].clone());
        }
    }

    async fn open_page(&mut self) -> Result<()> {
        let target = self
            .call("Target.createTarget", json!({"url":"about:blank"}))
            .await?;
        let attached = self
            .call(
                "Target.attachToTarget",
                json!({"targetId":target["targetId"],"flatten":true}),
            )
            .await?;
        self.session = Some(
            attached["sessionId"]
                .as_str()
                .ok_or(Error::Internal)?
                .to_owned(),
        );
        Ok(())
    }

    async fn go(&mut self, url: &str) -> Result<()> {
        self.call("Page.navigate", json!({ "url": url })).await?;
        Ok(())
    }

    /// The value of `expression` in the page, or `Null` while it cannot be
    /// read (the page is between two documents).
    async fn read(&mut self, expression: &str) -> Value {
        match self
            .call(
                "Runtime.evaluate",
                json!({"expression":expression,"returnByValue":true}),
            )
            .await
        {
            Ok(reply) if reply.get("exceptionDetails").is_none() => {
                reply["result"]["value"].clone()
            }
            _ => Value::Null,
        }
    }

    /// Waits until `expression` is true.
    async fn until(&mut self, what: &str, expression: &str) -> Result<()> {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self.read(expression).await == json!(true) {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        let at = self.read("location.href").await;
        println!("FAIL  waited for {what}: not seen at {at}");
        Err(Error::Internal)
    }

    /// Pins the page on screen with its header's pin.
    async fn pin(&mut self, path: &str) -> Result<()> {
        let button = r#"document.querySelector('#app-content [data-page-pin-slot]:not([hidden]) [data-role="page-pin"][data-pinned="false"]')"#;
        self.until(
            &format!("the pin of {path}"),
            &format!("location.pathname === '{path}' && !!{button}"),
        )
        .await?;
        self.read(&format!("{button}.click()")).await;
        self.until(
            &format!("{path} in the pinned bar"),
            &format!("!!{}", pinned_link(path)),
        )
        .await
    }

    /// Closes the browser and names the processes still on its profile.
    async fn close(mut self) -> Vec<String> {
        self.session = None;
        let _ = self.call("Browser.close", json!({})).await;
        if timeout(Duration::from_secs(10), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        let mut left = processes_of(&self.profile);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !left.is_empty() && Instant::now() < deadline {
            sleep(Duration::from_millis(100)).await;
            left = processes_of(&self.profile);
        }
        for pid in &left {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", pid])
                .status();
        }
        let _ = std::fs::remove_dir_all(&self.profile);
        left
    }
}

/// The IDs of the processes whose command line names this profile folder.
fn processes_of(profile: &std::path::Path) -> Vec<String> {
    let needle = profile.display().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().into_string().ok()?;
            let line = std::fs::read(entry.path().join("cmdline")).ok()?;
            String::from_utf8_lossy(&line)
                .contains(&needle)
                .then_some(pid)
        })
        .collect()
}

fn pinned_link(path: &str) -> String {
    format!(
        r#"document.querySelector('#app-pinned-items [data-pinned-item="{path}"] .app-pinned-link')"#
    )
}

/// Checks each pin's icon against the one the shell itself draws elsewhere:
/// the account menu's My settings link and the menu's own row.
async fn check_pins(browser: &mut Browser, run: &mut Run, when: &str) -> Result<()> {
    let settings = "document.querySelector('#app-user-password svg')?.innerHTML";
    let menu = format!(
        r#"document.querySelector('#app-nav a[href="{MENU}"] svg.app-nav-icon')?.innerHTML"#
    );
    for (path, what, oracle) in [
        (SAVED, "the My settings icon", Some(settings)),
        (REACHED, "the My settings icon", Some(settings)),
        (MENU, "its menu icon", Some(menu.as_str())),
        (RECORD, "no icon", None),
    ] {
        let expected = match oracle {
            Some(oracle) => {
                let icon = browser.read(oracle).await;
                if icon.as_str().is_none_or(str::is_empty) {
                    run.expect(&format!("{when}, the shell draws {what}"), false, "none");
                    continue;
                }
                icon
            }
            None => Value::Null,
        };
        let link = pinned_link(path);
        browser
            .until(
                &format!("{path} in the pinned bar {when}"),
                &format!("!!{link}"),
            )
            .await?;
        let drawn = browser
            .read(&format!("{link}.querySelector('svg')?.innerHTML ?? null"))
            .await;
        let saw = if drawn == expected {
            "as expected"
        } else if drawn.is_null() {
            "it shows no icon"
        } else {
            "it shows another icon"
        };
        run.expect(
            &format!("{when}, the pin of {path} shows {what}"),
            drawn == expected,
            saw,
        );
    }
    Ok(())
}

/// Sets the stored server role, as Server Instance would.
async fn set_role(pool: &bilibi_database_pool::Pool, role: &str) -> Result<()> {
    let mut unit = pool.open();
    bilibi_walkthrough_fixture::set_instance_role(&unit, role).await?;
    unit.release();
    Ok(())
}

/// The one rule for the role tag: the status bar shows it whenever the role
/// is not Production, the top bar never shows it, and Production shows none.
async fn check_role_tags(
    browser: &mut Browser,
    run: &mut Run,
    host: &str,
    pool: &bilibi_database_pool::Pool,
) -> Result<()> {
    let topbar = "document.querySelector('#app-topbar [data-instance]')";
    let status = "document.querySelector('#app-statusbar #app-env')";
    for (role, shown) in [("staging", true), ("production", false)] {
        set_role(pool, role).await?;
        browser.go(&format!("{host}/")).await?;
        browser
            .until(
                &format!("the {role} shell"),
                "!!document.querySelector('#app-shell')",
            )
            .await?;
        let saw_status = browser.read(&format!("!!{status}")).await;
        let saw_topbar = browser.read(&format!("!!{topbar}")).await;
        run.expect(
            &format!("on {role}, the status bar shows the role tag"),
            saw_status == json!(shown),
            if saw_status == json!(true) {
                "shown"
            } else {
                "none"
            },
        );
        run.expect(
            &format!("on {role}, the top bar shows no role tag"),
            saw_topbar == json!(false),
            if saw_topbar == json!(true) {
                "shown"
            } else {
                "none"
            },
        );
    }
    set_role(pool, "development").await
}

async fn drive(
    browser: &mut Browser,
    run: &mut Run,
    host: &str,
    pool: &bilibi_database_pool::Pool,
) -> Result<()> {
    browser.open_page().await?;
    println!("== the manager signs in");
    browser.go(&format!("{host}/login")).await?;
    browser
        .until(
            "the sign-in form",
            "!!document.querySelector('#login-form')",
        )
        .await?;
    let password = bilibi_walkthrough_fixture::PASSWORD;
    browser
        .read(&format!(
            "document.querySelector('#login-form input[type=email]').value = '{EMAIL}';\
             document.querySelector('#login-form input[type=password]').value = '{password}';\
             document.querySelector('#login-submit').click()"
        ))
        .await;
    browser
        .until(
            "the signed-in shell with the saved pin",
            &format!("location.pathname !== '/login' && !!{}", pinned_link(SAVED)),
        )
        .await?;

    println!("== the manager reaches and pins pages");
    browser.go(&format!("{host}{SAVED}")).await?;
    let tab = "document.querySelector('#settings-nav-appearance')";
    browser
        .until("the Theme tab of My settings", &format!("!!{tab}"))
        .await?;
    browser
        .until(
            "the shell on My settings",
            "!!document.querySelector('#app-content [data-page-pin-slot]:not([hidden])')",
        )
        .await?;
    browser.read(&format!("{tab}.click()")).await;
    browser.pin(REACHED).await?;
    for path in [MENU, RECORD] {
        browser.go(&format!("{host}{path}")).await?;
        browser.pin(path).await?;
    }
    check_pins(browser, run, "once pinned").await?;

    println!("== the manager reloads");
    browser
        .read("window.beforeReload = true; location.reload()")
        .await;
    browser
        .until(
            "the reloaded page",
            "!window.beforeReload && document.readyState === 'complete'",
        )
        .await?;
    check_pins(browser, run, "after a reload").await?;

    println!("== the role tag lives only in the status bar");
    check_role_tags(browser, run, host, pool).await
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_SHELL_BROWSER").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_SHELL_BROWSER=yes: this installs the walkthrough fixture."
        );
        return Err(Error::Invalid);
    }
    let chromium = std::env::var("WALKTHROUGH_CHROMIUM")
        .ok()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            eprintln!("Set WALKTHROUGH_CHROMIUM to a sandbox-capable Chromium or Chrome.");
            Error::Invalid
        })?;
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO user_pins(tenant_id,user_id,label,url,url_hash,sort_order) VALUES(1,1,'Profile',$1,md5($1),0)",
            &[&SAVED],
        )
        .await?;
    db.release();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let host = format!("http://{}", listener.local_addr().map_err(internal)?);
    let app = bilibi_web::App::new(&pool, &host)?;
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let mut run = Run { failures: 0 };
    let mut browser = Browser::launch(&chromium).await?;
    let driven = drive(&mut browser, &mut run, &host, &pool).await;
    let left = browser.close().await;
    run.expect(
        "no browser process is left behind",
        left.is_empty(),
        format!("{} left", left.len()),
    );
    driven?;
    if run.failures > 0 {
        eprintln!("walkthrough: {} check(s) failed", run.failures);
        return Err(Error::Internal);
    }
    Ok(())
}
