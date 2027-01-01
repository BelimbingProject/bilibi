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
//! - a pin moves one place earlier from the keyboard in the top bar and one
//!   place later in the Pinned pages dropdown, focus stays on that pin, the
//!   live region says its new place, and the order is saved and kept after a
//!   reload;
//! - every sidebar row is at most 16 px tall with a mouse and at least 40 px
//!   tall with a coarse pointer (DESIGN.md, Compact scale);
//! - closing an active sidebar section collapses it during the current visit,
//!   while navigating to or reloading a page inside it opens every ancestor
//!   branch automatically and keeps other sections' saved state;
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
/// The live region the shell speaks pin changes in.
const ANNOUNCEMENT: &str = "document.querySelector('#app-pinned-announcement').textContent";
/// The pinned pages drawn, in order.
const DRAWN_ORDER: &str = "Array.from(document.querySelectorAll('#app-pinned-items [data-pinned-item]'), (row) => row.dataset.pinnedItem).join(' ')";
/// The account's pins as the server keeps them, in order.
const SAVED_ORDER: &str = "fetch('/api/pins').then((reply) => reply.json()).then((reply) => reply.pins.map((pin) => pin.url).join(' '))";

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
        // A headless page has no window focus; `:focus-within` needs it.
        self.call(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled":true}),
        )
        .await?;
        Ok(())
    }

    /// Presses and releases one key, as a person would.
    async fn press(&mut self, key: &str) -> Result<()> {
        let (code, text) = match key {
            "Tab" => (9, ""),
            "Enter" => (13, "\r"),
            _ => return Err(Error::Invalid),
        };
        let down =
            json!({"type":"keyDown","key":key,"code":key,"windowsVirtualKeyCode":code,"text":text});
        self.call("Input.dispatchKeyEvent", down).await?;
        let up = json!({"type":"keyUp","key":key,"code":key,"windowsVirtualKeyCode":code});
        self.call("Input.dispatchKeyEvent", up).await?;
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
        self.drawn().await
    }

    /// Draws the page as a touch screen does: a coarse pointer, 1280 px wide.
    async fn touch(&mut self, on: bool) -> Result<()> {
        self.touch_at(on, 1280).await
    }

    /// Draws the page as a touch screen at `width` CSS pixels.
    async fn touch_at(&mut self, on: bool, width: u32) -> Result<()> {
        self.call(
            "Emulation.setTouchEmulationEnabled",
            if on {
                json!({"enabled":true,"maxTouchPoints":5})
            } else {
                json!({"enabled":false})
            },
        )
        .await?;
        if on {
            let metrics = json!({"width":width,"height":900,"deviceScaleFactor":1,"mobile":true});
            self.call("Emulation.setDeviceMetricsOverride", metrics)
                .await?;
        } else {
            self.call("Emulation.clearDeviceMetricsOverride", json!({}))
                .await?;
        }
        self.drawn().await
    }

    /// Returns once the page has drawn frames at its new size. The layout
    /// follows a resize at once, but `matchMedia` listeners hear of it only
    /// with the next frame, and the shell closes its Pinned pages menu then: a
    /// menu opened before that shuts again.
    async fn drawn(&mut self) -> Result<()> {
        self.until(
            "a frame at the new size",
            "new Promise((drawn) => requestAnimationFrame(() => requestAnimationFrame(() => drawn(true))))",
        )
        .await
    }

    /// Loads `url`. `Page.navigate` answers before the document is in, and a
    /// form filled or a row measured then is only half there.
    async fn go(&mut self, url: &str) -> Result<()> {
        self.read("window.leaving = true").await;
        self.call("Page.navigate", json!({ "url": url })).await?;
        self.loaded(url).await
    }

    /// Waits until the document marked `window.leaving` has given way to one
    /// whose styles are applied and scripts have run.
    async fn loaded(&mut self, what: &str) -> Result<()> {
        self.until(
            what,
            "!window.leaving && document.readyState === 'complete'",
        )
        .await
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

/// One keyboard move of a pin: Tab `tabs` times from its link to its `word`
/// (earlier or later) button, then Enter.
struct Move<'a> {
    place: &'a str,
    path: &'a str,
    tabs: usize,
    word: &'a str,
    /// The move button focus is on after the move.
    lands: &'a str,
    expected: &'a [&'a str],
    /// How the live region's sentence ends.
    said: &'a str,
}

/// Moves a pin from the keyboard and checks that the order is drawn and saved
/// as expected, that focus stays on the pin and what the live region says.
async fn move_pin(browser: &mut Browser, run: &mut Run, step: Move<'_>) -> Result<()> {
    let Move {
        place,
        path,
        tabs,
        word,
        lands,
        expected,
        said,
    } = step;
    let link = pinned_link(path);
    browser
        .until(
            &format!("{path} {place}"),
            &format!("!!{link}?.offsetParent"),
        )
        .await?;
    browser.read(&format!("{link}.focus()")).await;
    for _ in 0..tabs {
        browser.press("Tab").await?;
    }
    let focused = "document.activeElement?.getAttribute('aria-label') ?? ''";
    let label = browser.read(focused).await;
    let reached = label
        .as_str()
        .is_some_and(|label| label.starts_with("Move ") && label.ends_with(&format!(" {word}")));
    run.expect(
        &format!("{place}, Tab from the pin of {path} reaches Move {word}"),
        reached,
        &label,
    );
    if !reached {
        return Ok(());
    }
    browser.press("Enter").await?;
    let order = expected.join(" ");
    browser
        .until(
            &format!("the moved pin's announcement {place}"),
            &format!("{ANNOUNCEMENT}.endsWith({said:?})"),
        )
        .await?;
    let drawn = browser.read(DRAWN_ORDER).await;
    run.expect(
        &format!("{place}, the pins are drawn in the new order"),
        drawn == json!(order),
        &drawn,
    );
    let saved = browser.read(SAVED_ORDER).await;
    run.expect(
        &format!("{place}, the new order is saved"),
        saved == json!(order),
        &saved,
    );
    let row = format!(
        r#"document.activeElement?.closest('[data-pinned-item]')?.dataset.pinnedItem === '{path}'"#
    );
    let landed =
        format!("document.activeElement?.getAttribute('aria-label')?.endsWith(' {lands}')");
    let kept = browser.read(&format!("{row} && {landed}")).await == json!(true);
    let at = browser.read(focused).await;
    run.expect(
        &format!("{place}, focus stays on the moved pin's Move {lands}"),
        kept,
        &at,
    );
    let heard = browser.read(ANNOUNCEMENT).await;
    let spoken = heard
        .as_str()
        .is_some_and(|text| text.starts_with("Moved ") && text.ends_with(said));
    run.expect(
        &format!("{place}, the live region says the new place"),
        spoken,
        &heard,
    );
    Ok(())
}

async fn reload(browser: &mut Browser) -> Result<()> {
    browser
        .read("window.leaving = true; location.reload()")
        .await;
    browser.loaded("the reloaded page").await
}

async fn drive(browser: &mut Browser, run: &mut Run, host: &str) -> Result<()> {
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

    println!("== the shell announces no server role");
    for selector in [
        "#app-statusbar #app-env",
        "#app-statusbar [data-instance]",
        "#app-topbar [data-instance]",
    ] {
        let present = browser
            .read(&format!("!!document.querySelector('{selector}')"))
            .await;
        run.expect(
            &format!("no {selector} in the shell"),
            present == json!(false),
            if present == json!(true) {
                "shown"
            } else {
                "none"
            },
        );
    }

    let operator_badge = browser
        .read(
            "(() => {\
                const el = document.querySelector('#app-user-platform-operator');\
                if (!el) return {present: false};\
                return {\
                    present: true,\
                    text: el.textContent.trim(),\
                    hasSvg: !!el.querySelector('svg'),\
                    hasWarningClass: /warning/.test(el.outerHTML),\
                    hasBadge: !!el.querySelector('[data-badge]')\
                };\
            })()",
        )
        .await;
    run.expect(
        "Platform-operator in account menu is a calm neutral badge without warning icon",
        operator_badge["present"] == json!(true)
            && operator_badge["text"]
                .as_str()
                .is_some_and(|text| text.contains("Platform-operator"))
            && operator_badge["hasSvg"] == json!(false)
            && operator_badge["hasWarningClass"] == json!(false)
            && operator_badge["hasBadge"] == json!(true),
        &operator_badge,
    );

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

    println!("== the manager moves a pin earlier in the top bar from the keyboard");
    // Link, Open in a tile, then Move earlier.
    let step = Move {
        place: "in the top bar",
        path: RECORD,
        tabs: 2,
        word: "earlier",
        lands: "earlier",
        expected: &[SAVED, REACHED, RECORD, MENU],
        said: "to position 3 of 4.",
    };
    move_pin(browser, run, step).await?;

    println!("== the manager reloads");
    reload(browser).await?;
    check_pins(browser, run, "after a reload").await?;
    let kept = format!("{DRAWN_ORDER} === '{SAVED} {REACHED} {RECORD} {MENU}'");
    let ordered = browser.read(&kept).await == json!(true);
    run.expect(
        "after a reload, the moved pin keeps its place",
        ordered,
        browser.read(DRAWN_ORDER).await,
    );

    println!("== the manager moves the pin back later in the Pinned pages dropdown");
    browser.width(Some(800)).await?;
    let menu = "document.querySelector('#app-pinned-button')";
    browser
        .until(
            "the Pinned pages button",
            &format!("!!{menu}?.offsetParent"),
        )
        .await?;
    browser.read(&format!("{menu}.focus()")).await;
    browser.press("Enter").await?;
    // Link, Open in a tile, Move earlier, then Move later. The pin is then
    // last, so focus moves to its Move earlier.
    let step = Move {
        place: "in the dropdown",
        path: RECORD,
        tabs: 3,
        word: "later",
        lands: "earlier",
        expected: &[SAVED, REACHED, MENU, RECORD],
        said: "to position 4 of 4.",
    };
    move_pin(browser, run, step).await?;
    let open = browser
        .read("document.querySelector('#app-pinned-items').dataset.open === 'true'")
        .await;
    run.expect(
        "in the dropdown, the dropdown stays open after a move",
        open == json!(true),
        &open,
    );
    reload(browser).await?;
    let kept = format!("{DRAWN_ORDER} === '{SAVED} {REACHED} {MENU} {RECORD}'");
    browser
        .until(
            "the pins after a reload",
            &format!("!!{}", pinned_link(RECORD)),
        )
        .await?;
    let ordered = browser.read(&kept).await == json!(true);
    run.expect(
        "after a reload, the dropdown's move is kept",
        ordered,
        browser.read(DRAWN_ORDER).await,
    );
    browser.width(None).await?;
    println!("== the sidebar keeps its compact pitch");
    check_menu_pitch(browser, run, host).await?;
    println!("== a closed sidebar section reopens for the current page");
    check_active_branch_expansion(browser, run, host).await?;
    println!("== phone side menu aligns nested groups and hides pin clutter");
    check_phone_menu_nesting_and_pins(browser, run).await
}

/// Signs in as the fixture administrator (whose menu contains nested sections
/// under Administration), closes a section and its nested branches by hand,
/// then navigates to and reloads a page inside them to prove the active path
/// always opens while other sections keep the reader's saved state.
async fn check_active_branch_expansion(
    browser: &mut Browser,
    run: &mut Run,
    host: &str,
) -> Result<()> {
    browser
        .call("Network.clearBrowserCookies", json!({}))
        .await?;
    browser.width(Some(1280)).await?;
    browser.go(&format!("{host}/login")).await?;
    browser
        .until(
            "the sign-in form for admin",
            "!!document.querySelector('#login-form')",
        )
        .await?;
    let password = bilibi_walkthrough_fixture::PASSWORD;
    browser
        .read(&format!(
            "document.querySelector('#login-form input[type=email]').value = 'admin@example.test';\
             document.querySelector('#login-form input[type=password]').value = '{password}';\
             document.querySelector('#login-submit').click()"
        ))
        .await;
    browser
        .until(
            "the signed-in admin shell",
            "location.pathname !== '/login'",
        )
        .await?;
    browser
        .read("localStorage.removeItem('sidebarExpandedBranches')")
        .await;

    browser.go(&format!("{host}/privacy/requests")).await?;
    browser
        .until(
            "the Requests link in the sidebar",
            "!!document.querySelector('#app-nav a[href=\"/privacy/requests\"][aria-current=\"page\"]')",
        )
        .await?;
    let initial = browser
        .read(
            "(() => {\
                const admin = document.querySelector('#app-nav [data-nav-branch=\"admin\"]');\
                const privacy = document.querySelector('#app-nav [data-nav-branch=\"admin.privacy\"]');\
                const link = document.querySelector('#app-nav a[href=\"/privacy/requests\"][aria-current=\"page\"]');\
                return {\
                    adminOpen: admin?.dataset.navExpanded === 'true',\
                    privacyOpen: privacy?.dataset.navExpanded === 'true',\
                    visible: !!link?.offsetParent\
                };\
            })()",
        )
        .await;
    run.expect(
        "on /privacy/requests, Administration and Personal data open with Requests visible",
        initial["adminOpen"] == json!(true)
            && initial["privacyOpen"] == json!(true)
            && initial["visible"] == json!(true),
        &initial,
    );

    // Close Core (an unrelated section) and close Administration by hand.
    let after_close = browser
        .read(
            "(() => {\
                const close = (id) => {\
                    const branch = document.querySelector(`#app-nav [data-nav-branch=\"${id}\"]`);\
                    if (branch?.dataset.navExpanded === 'true') {\
                        branch.querySelector(':scope > .app-nav-parent [data-nav-toggle]')?.click();\
                    }\
                    return branch?.dataset.navExpanded ?? null;\
                };\
                const core = document.querySelector('#app-nav [data-nav-branch=\"core\"]');\
                if (core && core.dataset.navExpanded !== 'true') {\
                    core.querySelector(':scope > .app-nav-parent [data-nav-toggle]')?.click();\
                }\
                const coreState = close('core');\
                const adminState = close('admin');\
                const link = document.querySelector('#app-nav a[href=\"/privacy/requests\"][aria-current=\"page\"]');\
                return {coreState, adminState, visible: !!link?.offsetParent};\
            })()",
        )
        .await;
    run.expect(
        "closing Administration by hand collapses it immediately during the current visit",
        after_close["coreState"] == json!("false")
            && after_close["adminState"] == json!("false")
            && after_close["visible"] == json!(false),
        &after_close,
    );

    let check_roles = "(() => {\
        const admin = document.querySelector('#app-nav [data-nav-branch=\"admin\"]');\
        const security = document.querySelector('#app-nav [data-nav-branch=\"admin.security\"]');\
        const access = document.querySelector('#app-nav [data-nav-branch=\"admin.authz\"]');\
        const core = document.querySelector('#app-nav [data-nav-branch=\"core\"]');\
        const link = document.querySelector('#app-nav a[href=\"/authz/roles\"][aria-current=\"page\"]');\
        return {\
            adminOpen: admin?.dataset.navExpanded === 'true',\
            securityOpen: security?.dataset.navExpanded === 'true',\
            accessOpen: access?.dataset.navExpanded === 'true',\
            coreOpen: core?.dataset.navExpanded === 'true',\
            visible: !!link?.offsetParent\
        };\
    })()";

    browser.go(&format!("{host}/authz/roles")).await?;
    browser
        .until(
            "the Roles link in the sidebar",
            "!!document.querySelector('#app-nav a[href=\"/authz/roles\"][aria-current=\"page\"]')",
        )
        .await?;
    let navigated = browser.read(check_roles).await;
    run.expect(
        "navigating to /authz/roles reopens Administration > Security > Access while Core stays closed",
        navigated["adminOpen"] == json!(true)
            && navigated["securityOpen"] == json!(true)
            && navigated["accessOpen"] == json!(true)
            && navigated["coreOpen"] == json!(false)
            && navigated["visible"] == json!(true),
        &navigated,
    );

    // Close nested branches as well, then reload and verify the whole active path reopens.
    browser
        .read(
            "for (const id of ['admin.authz', 'admin.security', 'admin']) {\
                const branch = document.querySelector(`#app-nav [data-nav-branch=\"${id}\"]`);\
                if (branch?.dataset.navExpanded === 'true') {\
                    branch.querySelector(':scope > .app-nav-parent [data-nav-toggle]')?.click();\
                }\
            }",
        )
        .await;

    reload(browser).await?;
    browser
        .until(
            "the Roles link after reload",
            "!!document.querySelector('#app-nav a[href=\"/authz/roles\"][aria-current=\"page\"]')",
        )
        .await?;
    let reloaded = browser.read(check_roles).await;
    run.expect(
        "reloading /authz/roles reopens every nested ancestor branch while Core stays closed",
        reloaded["adminOpen"] == json!(true)
            && reloaded["securityOpen"] == json!(true)
            && reloaded["accessOpen"] == json!(true)
            && reloaded["coreOpen"] == json!(false)
            && reloaded["visible"] == json!(true),
        &reloaded,
    );
    browser.width(None).await
}

/// Checks that on a phone (390 px and 360 px, coarse pointer) routable groups
/// such as Companies align with their siblings, their children indent deeper,
/// three-level nesting steps cleanly at each level, and unpinned rows hide
/// their pin buttons until Pin pages is toggled on (while desktop stays clean).
async fn check_phone_menu_nesting_and_pins(browser: &mut Browser, run: &mut Run) -> Result<()> {
    browser.width(Some(1280)).await?;
    let desktop_toggle = browser
        .read("Boolean(document.querySelector('#app-sidebar-pin-toggle')?.offsetParent)")
        .await;
    run.expect(
        "on desktop with a mouse, Pin pages toggle stays hidden",
        desktop_toggle == json!(false),
        &desktop_toggle,
    );

    for width in [390u32, 360u32] {
        browser.touch_at(true, width).await?;
        browser
            .read(
                "if (document.querySelector('#app-shell')?.dataset.sidebarOpen !== 'true') {\
                    document.querySelector('#app-sidebar-toggle')?.click();\
                 }\
                 for (const id of ['core', 'admin.company', 'admin', 'admin.security', 'admin.authz']) {\
                    const branch = document.querySelector(`#app-nav [data-nav-branch=\"${id}\"]`);\
                    if (branch && branch.dataset.navExpanded !== 'true') {\
                        branch.querySelector(':scope > .app-nav-parent [data-nav-toggle]')?.click();\
                    }\
                 }",
            )
            .await;
        browser.drawn().await?;
        let layout = browser
            .read(
                "(() => {\
                    const left = (sel) => document.querySelector(sel)?.getBoundingClientRect().left ?? null;\
                    const toggle = document.querySelector('#nav-toggle-admin-company')?.getBoundingClientRect();\
                    const compLabel = document.querySelector('#nav-admin-company .app-nav-label')?.getBoundingClientRect();\
                    const pinToggle = document.querySelector('#app-sidebar-pin-toggle')?.getBoundingClientRect();\
                    const unpinnedVisible = Array.from(document.querySelectorAll('#app-nav .app-nav-pin'))\
                        .filter((btn) => btn.dataset.pinned !== 'true' && btn.offsetParent).length;\
                    return {\
                        core: left('#nav-toggle-core .app-nav-label'),\
                        companies: compLabel?.left ?? null,\
                        companiesRight: compLabel?.right ?? null,\
                        contacts: left('#nav-admin-contacts .app-nav-label'),\
                        deptTypes: left('#nav-admin-company-department-type .app-nav-label'),\
                        admin: left('#nav-toggle-admin .app-nav-label'),\
                        security: left('#nav-toggle-admin-security .app-nav-label'),\
                        access: left('#nav-toggle-admin-authz .app-nav-label'),\
                        roles: left('#nav-admin-authz-role .app-nav-label'),\
                        toggleLeft: toggle?.left ?? null,\
                        toggleW: toggle?.width ?? 0,\
                        toggleH: toggle?.height ?? 0,\
                        pinToggleH: pinToggle?.height ?? 0,\
                        unpinnedVisible,\
                    };\
                })()",
            )
            .await;
        let num = |key: &str| layout[key].as_f64();
        let aligned = match (num("companies"), num("contacts")) {
            (Some(c), Some(s)) => (c - s).abs() <= 1.0,
            _ => false,
        };
        let child_deeper = match (num("companies"), num("deptTypes")) {
            (Some(c), Some(d)) => d > c + 8.0,
            _ => false,
        };
        let toggle_trailing = match (num("companiesRight"), num("toggleLeft")) {
            (Some(r), Some(t)) => t >= r - 1.0,
            _ => false,
        };
        let three_levels = match (num("admin"), num("security"), num("access"), num("roles")) {
            (Some(a), Some(s), Some(ac), Some(r)) => a + 8.0 < s && s + 8.0 < ac && ac + 8.0 < r,
            _ => false,
        };
        run.expect(
            &format!("at {width} px phone width, Companies aligns with sibling Contacts and indents its children deeper"),
            aligned && child_deeper && toggle_trailing
                && layout["toggleW"].as_f64().unwrap_or(0.0) >= 40.0
                && layout["toggleH"].as_f64().unwrap_or(0.0) >= 40.0,
            &layout,
        );
        run.expect(
            &format!("at {width} px phone width, nested groups three levels deep step deeper at each level"),
            three_levels,
            &layout,
        );
        run.expect(
            &format!("at {width} px phone width, unpinned row pin buttons stay hidden until Pin pages is toggled"),
            layout["unpinnedVisible"] == json!(0)
                && layout["pinToggleH"].as_f64().unwrap_or(0.0) >= 40.0,
            &layout,
        );
    }

    // Turn Pin pages on, pin Contacts from the sidebar, then turn Pin pages off.
    browser
        .read("document.querySelector('#app-sidebar-pin-toggle')?.click()")
        .await;
    browser.drawn().await?;
    let revealed = browser
        .read(
            "(() => {\
                const btn = document.querySelector('#app-sidebar-pin-toggle');\
                const unpinnedVisible = Array.from(document.querySelectorAll('#app-nav .app-nav-pin'))\
                    .filter((pin) => pin.dataset.pinned !== 'true' && pin.offsetParent).length;\
                return {pressed: btn?.getAttribute('aria-pressed'), unpinnedVisible};\
            })()",
        )
        .await;
    run.expect(
        "toggling Pin pages reveals pin buttons on unpinned rows",
        revealed["pressed"] == json!("true")
            && revealed["unpinnedVisible"].as_u64().unwrap_or(0) > 0,
        &revealed,
    );
    browser
        .read("document.querySelector('#nav-pin-admin-contacts')?.click()")
        .await;
    browser
        .until(
            "Contacts marked pinned in sidebar",
            "document.querySelector('#nav-pin-admin-contacts')?.dataset.pinned === 'true'",
        )
        .await?;
    browser
        .read("document.querySelector('#app-sidebar-pin-toggle')?.click()")
        .await;
    browser.drawn().await?;
    let after_pin = browser
        .read(
            "(() => {\
                const contactsPin = document.querySelector('#nav-pin-admin-contacts');\
                const unpinnedVisible = Array.from(document.querySelectorAll('#app-nav .app-nav-pin'))\
                    .filter((pin) => pin.dataset.pinned !== 'true' && pin.offsetParent).length;\
                return {\
                    contactsVisible: Boolean(contactsPin?.offsetParent),\
                    contactsPinned: contactsPin?.dataset.pinned,\
                    unpinnedVisible,\
                };\
            })()",
        )
        .await;
    run.expect(
        "after leaving Pin pages, Contacts stays pinned and unpinned rows hide their pin buttons again",
        after_pin["contactsVisible"] == json!(true)
            && after_pin["contactsPinned"] == json!("true")
            && after_pin["unpinnedVisible"] == json!(0),
        &after_pin,
    );

    browser.touch_at(false, 1280).await?;
    browser.width(None).await
}

/// The tallest and shortest visible sidebar row, measured as drawn.
const SIDEBAR_ROWS: &str = "(() => { const rows = Array.from(document.querySelectorAll('#app-nav .app-nav-item, #app-nav .app-nav-parent-link, #app-nav .app-nav-container')).filter((row) => row.offsetParent).map((row) => row.getBoundingClientRect().height); return {count: rows.length, min: Math.min(...rows), max: Math.max(...rows), coarse: matchMedia('(pointer: coarse)').matches}; })()";

async fn check_menu_pitch(browser: &mut Browser, run: &mut Run, host: &str) -> Result<()> {
    browser.go(&format!("{host}{MENU}")).await?;
    browser.width(Some(1280)).await?;
    browser
        .until(
            "the sidebar rows",
            "document.querySelectorAll('#app-nav .app-nav-item').length > 0",
        )
        .await?;
    let fine = browser.read(SIDEBAR_ROWS).await;
    let max = fine["max"].as_f64().unwrap_or(f64::MAX);
    run.expect(
        "with a mouse, no sidebar row is taller than 16 px",
        fine["count"].as_u64().unwrap_or(0) > 0 && fine["coarse"] == json!(false) && max <= 16.0,
        &fine,
    );
    browser.touch(true).await?;
    let coarse = browser.read(SIDEBAR_ROWS).await;
    let min = coarse["min"].as_f64().unwrap_or(0.0);
    run.expect(
        "with a coarse pointer, every sidebar row is at least 40 px tall",
        coarse["count"].as_u64().unwrap_or(0) > 0 && coarse["coarse"] == json!(true) && min >= 40.0,
        &coarse,
    );
    browser.touch(false).await?;
    browser.width(None).await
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
    let driven = drive(&mut browser, &mut run, &host).await;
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
