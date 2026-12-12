//! Browser proof that a person is dragged from the Users list onto a
//! company's Access panel and opens its Add staff review (issue 1342), against
//! an explicitly supplied disposable DATABASE_URL.
//!
//! The real host serves the walkthrough fixture on a free local port, and a
//! headless Chromium, driven over a private DevTools pipe, signs in as the
//! fixture's operator and opens one workspace: the company's Access tab beside
//! the Users list. A real mouse drag (press, move, release, with the browser's
//! own drag data) is made from a user's row. The run checks that:
//!
//! - in a narrow tile the Users list draws cards, and dragging a card onto the
//!   Access panel opens Add staff with that person chosen;
//! - in a wide tile the list is a table, and dragging a row does the same;
//! - neither drop writes anything: company access changes only on confirm.
//!
//! Touch has no HTML5 drag; the Add staff button is its equivalent
//! (`DESIGN.md`, Drag and drop between tiles).
//!
//! Each line says what was checked; a line starting `FAIL` makes the run exit
//! non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_DRAG_DROP=yes, DATABASE_URL and
//! WALKTHROUGH_CHROMIUM (a sandbox-capable Chromium or Chrome).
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

const EMAIL: &str = "ai@agent.my";
const COMPANY: &str = "/companies/2";
const WAIT: Duration = Duration::from_secs(60);
const PANEL: &str = "company-panel-user-company-desks";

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
    drag: Option<Value>,
}
impl Browser {
    async fn launch(binary: &str) -> Result<Self> {
        // Chromium puts Unix sockets under TMPDIR, whose path must stay short.
        let profile =
            PathBuf::from("/tmp").join(format!("bilibi-drag-{}", uuid::Uuid::new_v4().simple()));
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
            drag: None,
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
            if reply["method"] == "Input.dragIntercepted" {
                self.drag = Some(reply["params"]["data"].clone());
            }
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
        // A headless page has no window focus; `:focus-within` needs it.
        self.call(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled":true}),
        )
        .await?;
        Ok(())
    }

    /// Draws the page at `width` CSS pixels, or at the window's own size.
    async fn width(&mut self, width: Option<u32>) -> Result<()> {
        match width {
            Some(width) => {
                let metrics =
                    json!({"width":width,"height":900,"deviceScaleFactor":1,"mobile":false});
                self.call("Emulation.setDeviceMetricsOverride", metrics)
                    .await?;
            }
            None => {
                self.call("Emulation.clearDeviceMetricsOverride", json!({}))
                    .await?;
            }
        }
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
                json!({"expression":expression,"returnByValue":true,"awaitPromise":true}),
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

impl Browser {
    /// The centre of `selector` in frame `frame` of the workspace, in page
    /// coordinates, once it is laid out and has stopped moving. An element
    /// still in a loading tile is drawn as an empty box at the tile's corner,
    /// and a drag aimed there landed outside the tile (issue 1397).
    async fn centre(&mut self, frame: usize, selector: &str) -> Result<(f64, f64)> {
        let expression = format!(
            "(() => {{ const f = document.querySelectorAll('#app-content iframe')[{frame}]; \
             const el = f?.contentDocument?.querySelector({selector:?}); if (!el) return null; \
             const a = f.getBoundingClientRect(); const b = el.getBoundingClientRect(); \
             if (b.width === 0 || b.height === 0) return null; \
             return [a.left + b.left + b.width / 2, a.top + b.top + Math.min(b.height / 2, 20)]; }})()"
        );
        let deadline = Instant::now() + WAIT;
        let mut last = None;
        while Instant::now() < deadline {
            let found = self.read(&expression).await;
            if let (Some(x), Some(y)) = (found[0].as_f64(), found[1].as_f64()) {
                if last == Some((x, y)) {
                    return Ok((x, y));
                }
                last = Some((x, y));
            } else {
                last = None;
            }
            sleep(Duration::from_millis(100)).await;
        }
        println!("FAIL  waited for {selector} in tile {frame}: not found");
        Err(Error::Internal)
    }

    /// A real mouse drag: the browser raises its own drag, which is carried to
    /// `to` as the drag, over and drop events a pointer would make.
    async fn drag(&mut self, from: (f64, f64), to: (f64, f64)) -> Result<bool> {
        self.drag = None;
        self.call("Input.setInterceptDrags", json!({"enabled":true}))
            .await?;
        let at = |kind: &str, point: (f64, f64), buttons: u32| json!({"type":kind,"x":point.0,"y":point.1,"button":"left","buttons":buttons,"clickCount":1});
        self.call("Input.dispatchMouseEvent", at("mouseMoved", from, 0))
            .await?;
        self.call("Input.dispatchMouseEvent", at("mousePressed", from, 1))
            .await?;
        for step in 1..=10 {
            let t = f64::from(step) / 10.0;
            let point = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            self.call("Input.dispatchMouseEvent", at("mouseMoved", point, 1))
                .await?;
            if self.drag.is_some() {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        let Some(data) = self.drag.clone() else {
            return Ok(false);
        };
        for kind in ["dragEnter", "dragOver", "drop"] {
            let event = json!({"type":kind,"x":to.0,"y":to.1,"data":data});
            self.call("Input.dispatchDragEvent", event).await?;
        }
        self.call("Input.setInterceptDrags", json!({"enabled":false}))
            .await?;
        Ok(true)
    }
}

async fn desk_count(pool: &bilibi_database_pool::Pool) -> Result<i64> {
    let mut unit = pool.open();
    let count = unit
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id = 1 AND company_id = 2",
            &[],
        )
        .await?
        .get(0);
    unit.release();
    Ok(count)
}

/// Opens the workspace, the company's Access tab beside the Users list, at
/// `width` CSS pixels.
async fn open_workspace(browser: &mut Browser, host: &str, width: u32) -> Result<()> {
    browser.width(Some(width)).await?;
    browser
        .go(&format!("{host}/workspace?t=h.5({COMPANY},/users)"))
        .await?;
    browser
        .until(
            "two tiles",
            "document.querySelectorAll('#app-content iframe').length === 2",
        )
        .await?;
    let people = format!(
        "(() => {{ const d = document.querySelectorAll('#app-content iframe')[0].contentDocument; \
         if (!d) return false; if (d.getElementById('{PANEL}')) return true; \
         d.querySelector('a[href*=\"tab=people\"]')?.click(); return false; }})()"
    );
    browser.until("the company's Access panel", &people).await
}

async fn check_drop(
    browser: &mut Browser,
    run: &mut Run,
    pool: &bilibi_database_pool::Pool,
    host: &str,
    width: u32,
    cards: bool,
    user: i64,
    person: i64,
) -> Result<()> {
    let shape = if cards { "cards" } else { "a table" };
    open_workspace(browser, host, width).await?;
    let row = format!("tr[data-drag-record=\"user:{user}\"]");
    let source = browser.centre(1, &row).await?;
    let display = browser
        .read(&format!(
            "getComputedStyle(document.querySelectorAll('#app-content iframe')[1].contentDocument.querySelector({row:?})).display"
        ))
        .await;
    let drawn_cards = display != json!("table-row");
    run.expect(
        &format!("at {width}px the Users list draws {shape}"),
        drawn_cards == cards,
        &display,
    );
    let before = desk_count(pool).await?;
    let target = browser.centre(0, &format!("#{PANEL}")).await?;
    let dragged = browser.drag(source, target).await?;
    run.expect(
        &format!(
            "a mouse drag starts from the user's {}",
            if cards { "card" } else { "row" }
        ),
        dragged,
        dragged,
    );
    let chosen = format!(
        "(() => {{ const d = document.querySelectorAll('#app-content iframe')[0].contentDocument; \
         return [...d.querySelectorAll('#{PANEL} [data-selected-chip] [data-option]')].some((chip) => chip.dataset.option === '{person}'); }})()"
    );
    let opened = browser
        .until("Add staff open with the person chosen", &chosen)
        .await;
    run.expect(
        &format!("dropping the user from {shape} opens Add staff with them chosen"),
        opened.is_ok(),
        if opened.is_ok() {
            "chosen"
        } else {
            "not opened"
        },
    );
    let after = desk_count(pool).await?;
    run.expect(
        "the drop writes no company access until confirmed",
        before == after,
        format!("{before} -> {after}"),
    );
    Ok(())
}

async fn drive(
    browser: &mut Browser,
    run: &mut Run,
    host: &str,
    pool: &bilibi_database_pool::Pool,
    user: i64,
    person: i64,
) -> Result<()> {
    browser.open_page().await?;
    println!("== the operator signs in");
    browser.go(&format!("{host}/login")).await?;
    browser
        // The whole form, not only its opening tag: the fields and the button
        // are set and clicked at once, and a missing button left the page at
        // /login with nothing sent (issue 1397).
        .until(
            "the sign-in form",
            "document.readyState === 'complete' && !!document.querySelector('#login-submit')",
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
            "the signed-in shell",
            "location.pathname !== '/login' && !!document.querySelector('#app-shell')",
        )
        .await?;
    println!("== a user card is dragged onto the Access panel");
    check_drop(browser, run, pool, host, 1100, true, user, person).await?;
    println!("== a user row is dragged onto the Access panel");
    check_drop(browser, run, pool, host, 1900, false, user, person).await
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_DRAG_DROP").as_deref() != Ok("yes") {
        eprintln!("Set BILIBI_DISPOSABLE_DRAG_DROP=yes: this installs the walkthrough fixture.");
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
    let chosen = db
        .get()
        .await?
        .query_opt(
            "SELECT u.id, u.person_id FROM users u WHERE u.tenant_id = 1 AND u.kind = 'staff' \
             AND u.deleted_at IS NULL AND u.person_id IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM user_desks d WHERE d.tenant_id = 1 AND d.company_id = 2 AND d.person_id = u.person_id) \
             AND u.id <> 6 ORDER BY u.id LIMIT 1",
            &[],
        )
        .await?
        .ok_or_else(|| {
            eprintln!("walkthrough: the fixture has no staff account without company access");
            Error::Internal
        })?;
    let user: i64 = chosen.get(0);
    let person: i64 = chosen.get(1);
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
    let driven = drive(&mut browser, &mut run, &host, &pool, user, person).await;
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
