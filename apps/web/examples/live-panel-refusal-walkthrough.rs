//! Running proof that a panel that refuses never blocks its parent page
//! (issue 1307), against an explicitly supplied disposable, migrated
//! DATABASE_URL.
//!
//! A fixture page (`/panel-refusal-reference`, which lives only in this
//! executable) mounts three panels: one that always renders, one that refuses
//! every mount (`Forbidden`, as a Domain panel does for a person who lacks its
//! own permission) and one that renders until its permission is withdrawn.
//! The page's own action, `open`, opens a confirmation, as Retire contact does
//! on a contact page. The real host serves `/live` on a free local port and
//! the run reads each reply's frames:
//!
//! - opening the page sends the page, the rendered panels, and an empty
//!   anchor for the refusing panel, with no error frame (no "Access denied"
//!   notice on load);
//! - the page's own action is answered under its request ID with the page and
//!   its confirmation, the refusing panel again only an empty anchor. It wrote
//!   nothing, so the page comes without the shell and the panel in a shared
//!   anchor (`live_panel_anchor`) is not sent again;
//! - a panel whose permission is withdrawn while mounted becomes an empty
//!   anchor on the next page action, which still opens its confirmation;
//! - a page action that takes a connection to write, while the shell stays
//!   the same, is answered with the page body only and still refreshes every
//!   permitted panel;
//! - a background refresh sends nothing more for a refused panel.
//!
//! Each line says what was sent and what came back; a line starting `FAIL`
//! makes the run exit non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_LIVE_PANEL_REFUSAL_DEMO=yes and DATABASE_URL.
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Contribution, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES,
    },
    Layer, Module, Provenance, Service,
};
use bilibi_security::Scope;
use bilibi_ui::page::{
    Change, LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest, PageService, PanelSpec, Subscription,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};
use tokio::{net::TcpStream, sync::broadcast};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/panel_refusal_reference";
const SERVICE: &str = "extensions/panel_refusal_reference.pages";
const PATH: &str = "/panel-refusal-reference";
const KIND: &str = "extensions/panel_refusal_reference";
/// The panel every person may see.
const SHOWN: &str = "refusal-shown";
/// The panel that refuses every mount.
const REFUSED: &str = "refusal-refused";
/// The panel that renders until [`WITHDRAWN`] is set.
const LATER: &str = "refusal-later";
/// The page's confirmation, present while its action is open.
const CONFIRM: &str = "refusal-confirm";

/// Set to withdraw the `LATER` panel's permission.
static WITHDRAWN: AtomicBool = AtomicBool::new(false);
/// Wakes the page, as a record change does, for a background refresh.
fn changes() -> &'static broadcast::Sender<Change> {
    static CHANGES: OnceLock<broadcast::Sender<Change>> = OnceLock::new();
    CHANGES.get_or_init(|| broadcast::channel(16).0)
}

struct Reference;
impl Page<Scope, Error> for Reference {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            Ok(PageBody {
                html: body(false),
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "page" => Box::new(PageState { open: false }),
                "shown" => Box::new(PanelState { id: SHOWN }),
                "later" if !WITHDRAWN.load(Ordering::SeqCst) => Box::new(PanelState { id: LATER }),
                "refused" | "later" => return Err(Error::Forbidden),
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}
fn body(open: bool) -> String {
    let anchors: String = [SHOWN, REFUSED, LATER]
        .iter()
        .map(|id| match *id {
            // The shared anchor's markup; the others stand for a page's own.
            SHOWN => format!(
                "<div id=\"{id}-slot\" data-live-ignore data-live-panel-slot><div id=\"{id}\"></div></div>"
            ),
            _ => format!("<div id={id}-slot data-live-ignore><div id={id}></div></div>"),
        })
        .collect();
    let confirm = if open {
        format!("<dialog id={CONFIRM} open>Retire?</dialog>")
    } else {
        String::new()
    };
    format!("<section id=panel-refusal-reference><h1>Record</h1>{confirm}{anchors}</section>")
}
struct PageState {
    open: bool,
}
impl LiveState<Scope, Error> for PageState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(event) = request.input {
                match event["type"].as_str() {
                    Some("refused") => return Err(Error::Forbidden),
                    Some("missing") => return Err(Error::NotFound),
                    Some("failed") => return Err(Error::Internal),
                    Some("open") => self.open = true,
                    Some("cancel") => self.open = false,
                    Some("write") => {
                        request.db.get_mut().await?;
                    }
                    _ => return Err(Error::Invalid),
                }
            }
            Ok(LiveBody {
                html: body(self.open),
                ..LiveBody::default()
            })
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        [(SHOWN, "shown"), (REFUSED, "refused"), (LATER, "later")]
            .iter()
            .map(|(id, embed)| PanelSpec {
                id: (*id).into(),
                embed: format!("extensions/panel_refusal_reference.{embed}"),
                path: HashMap::new(),
                query: HashMap::new(),
            })
            .collect()
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: changes().subscribe(),
        }]
    }
}
struct PanelState {
    id: &'static str,
}
impl LiveState<Scope, Error> for PanelState {
    fn update<'a>(&'a mut self, _request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if self.id == LATER && WITHDRAWN.load(Ordering::SeqCst) {
                return Err(Error::Forbidden);
            }
            Ok(LiveBody {
                html: format!("<div id={}><p>Panel {}</p></div>", self.id, self.id),
                ..LiveBody::default()
            })
        })
    }
}
inventory::submit! {
    Module {id: MODULE, layer: Layer::Extensions,
        dependencies: &["base/ui"], migrations: &[], services: &[Service {
            id: SERVICE, factory: |_| Ok(Arc::new(PageService::<Scope, Error>(Arc::new(Reference)))),
        }],
    }
}
inventory::submit! {
    Contribution::new(ROUTES, "extensions/panel_refusal_reference.page", Provenance {module: MODULE, source: file!(), line: line!()}, &Route { company_scope: CompanyScope::Tenant,
        method: Method::Get, path: PATH, service: SERVICE, operation: "page", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "extensions/panel_refusal_reference.shown", Provenance {module: MODULE, source: file!(), line: line!()}, &Embed {
        slot: "extensions/panel_refusal_reference.shown", context: EmbedContext::Record { kind: KIND },
        service: SERVICE, operation: "shown", access: Access::SignedIn,
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "extensions/panel_refusal_reference.refused", Provenance {module: MODULE, source: file!(), line: line!()}, &Embed {
        slot: "extensions/panel_refusal_reference.refused", context: EmbedContext::Record { kind: KIND },
        service: SERVICE, operation: "refused", access: Access::SignedIn,
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "extensions/panel_refusal_reference.later", Provenance {module: MODULE, source: file!(), line: line!()}, &Embed {
        slot: "extensions/panel_refusal_reference.later", context: EmbedContext::Record { kind: KIND },
        service: SERVICE, operation: "later", access: Access::SignedIn,
    })
}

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
type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// A browser session for Ada, as sign-in stores it, and a framed socket (no
/// shell panels).
async fn connect(db: &mut Db, addr: &str, host: &str) -> Result<Socket> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,1,$2,now()+interval '24 hours','portable')",
        &[&bilibi_base::session::session_id(&token), &csrf],
    ).await?;
    db.release();
    let mut request = format!("ws://{addr}/live?framed=true")
        .into_client_request()
        .map_err(internal)?;
    let headers = request.headers_mut();
    headers.insert("Origin", host.parse().map_err(internal)?);
    headers.insert(
        "Cookie",
        format!("__Host-bilibi_session={token}")
            .parse()
            .map_err(internal)?,
    );
    let (socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(internal)?;
    Ok(socket)
}
/// Every JSON frame until the socket is quiet for `quiet` seconds.
async fn frames(socket: &mut Socket, quiet: u64) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(quiet), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(frame) = serde_json::from_str(&text) {
                    frames.push(frame);
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => return frames,
        }
    }
}
async fn send(socket: &mut Socket, frame: Value) -> Result<Vec<Value>> {
    socket
        .send(Message::text(frame.to_string()))
        .await
        .map_err(internal)?;
    let mut reply = Vec::new();
    // A busy machine can take over 2 s to start answering, so wait up to 30 s.
    for _ in 0..15 {
        reply.extend(frames(socket, 2).await);
        // The host also refreshes the page every 15 s; that answers no request.
        reply.retain(|frame| !frame["request_id"].is_null());
        if !reply.is_empty() {
            break;
        }
    }
    Ok(reply)
}
/// What a reply holds, by frame: `page`, `<panel>` for a rendered panel,
/// `<panel>:empty` for an empty anchor and `error:<target>` for an error.
fn summary(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .map(|frame| {
            let target = frame["target"].as_str().unwrap_or_default();
            match frame["type"].as_str() {
                Some("page") => "page".to_owned(),
                Some("fragment") if frame["html"] == format!("<div id=\"{target}\"></div>") => {
                    format!("{target}:empty")
                }
                Some("fragment") => target.to_owned(),
                Some(kind) => format!("{kind}:{target}"),
                None => "?".to_owned(),
            }
        })
        .collect()
}
fn answered(frames: &[Value], request: u64) -> bool {
    !frames.is_empty() && frames.iter().all(|frame| frame["request_id"] == request)
}
fn has(summary: &[String], entry: &str) -> bool {
    summary.iter().any(|seen| seen == entry)
}
fn errors(summary: &[String]) -> bool {
    summary.iter().any(|seen| seen.starts_with("error:"))
}
/// Whether the page frame came without the shell around it.
fn body_only(frames: &[Value]) -> bool {
    frames
        .iter()
        .any(|frame| frame["type"] == "page" && frame["body_only"] == true)
}
fn confirming(frames: &[Value]) -> bool {
    frames.iter().any(|frame| {
        frame["type"] == "page"
            && frame["html"]
                .as_str()
                .is_some_and(|html| html.contains(&format!("id={CONFIRM}")))
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_LIVE_PANEL_REFUSAL_DEMO").as_deref() != Ok("yes") {
        eprintln!("Set BILIBI_DISPOSABLE_LIVE_PANEL_REFUSAL_DEMO=yes: this installs the walkthrough fixture.");
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let host = format!("http://{addr}");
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
    let mut socket = connect(db, &addr, &host).await?;

    println!("== opening the page with a refusing panel");
    let reply = send(
        &mut socket,
        json!({"type": "mount", "path": PATH, "params": {}, "request_id": 1}),
    )
    .await?;
    let saw = summary(&reply);
    run.expect(
        "the page and its permitted panels render",
        answered(&reply, 1) && has(&saw, "page") && has(&saw, SHOWN) && has(&saw, LATER),
        saw.join(", "),
    );
    run.expect(
        "the refusing panel is an empty anchor and no error is sent",
        has(&saw, &format!("{REFUSED}:empty")) && !errors(&saw),
        saw.join(", "),
    );

    println!("== the page's own action beside a refusing panel");
    let reply = send(
        &mut socket,
        json!({"type": "event", "target": "page", "payload": {"type": "open"}, "request_id": 2}),
    )
    .await?;
    let saw = summary(&reply);
    run.expect(
        "the action is answered under its request with its confirmation",
        answered(&reply, 2) && confirming(&reply),
        saw.join(", "),
    );
    run.expect(
        "the refusing panel stays an empty anchor and no error is sent",
        has(&saw, &format!("{REFUSED}:empty")) && !errors(&saw),
        saw.join(", "),
    );
    run.expect(
        "it wrote nothing: no shell, and the shared anchor's panel is not sent again",
        body_only(&reply) && !has(&saw, SHOWN),
        saw.join(", "),
    );
    send(
        &mut socket,
        json!({"type": "event", "target": "page", "payload": {"type": "cancel"}, "request_id": 3}),
    )
    .await?;

    println!("== a mounted panel's permission is withdrawn");
    WITHDRAWN.store(true, Ordering::SeqCst);
    let reply = send(
        &mut socket,
        json!({"type": "event", "target": "page", "payload": {"type": "open"}, "request_id": 4}),
    )
    .await?;
    let saw = summary(&reply);
    run.expect(
        "the action still opens its confirmation",
        answered(&reply, 4) && confirming(&reply),
        saw.join(", "),
    );
    run.expect(
        "the withdrawn panel becomes an empty anchor, its sibling is left alone, no error",
        has(&saw, &format!("{LATER}:empty")) && !has(&saw, SHOWN) && !errors(&saw),
        saw.join(", "),
    );

    // Errors invalidate the panel cache. Exercise them after the checks
    // for unchanged anchors, then write on the same connection.
    for (id, event) in [(5, "refused"), (6, "missing"), (7, "failed")] {
        let reply = send(
            &mut socket,
            json!({"type": "event", "target": "page", "payload": {"type": event}, "request_id": id}),
        )
        .await?;
        run.expect(
            "a failed action leaves the page open on the same socket",
            answered(&reply, id)
                && reply.iter().any(|frame| {
                    frame["type"] == "error"
                        && frame["target"] == "page"
                        && frame["clear"] == false
                        && frame["message"] != "Sign in again"
                }),
            summary(&reply).join(", "),
        );
    }

    println!("== a page action that may have written");
    let reply = send(
        &mut socket,
        json!({"type": "event", "target": "page", "payload": {"type": "write"}, "request_id": 8}),
    )
    .await?;
    let saw = summary(&reply);
    run.expect(
        "the unchanged shell stays and the permitted panel is refreshed",
        answered(&reply, 8) && has(&saw, "page") && body_only(&reply) && has(&saw, SHOWN),
        saw.join(", "),
    );

    println!("== a background refresh");
    let _ = changes().send(Change {
        tenant: 1,
        user: None,
    });
    let reply = frames(&mut socket, 2).await;
    let saw = summary(&reply);
    run.expect(
        "a refresh sends nothing for the refused panels and no error",
        !saw.iter()
            .any(|seen| seen.starts_with(REFUSED) || seen.starts_with(LATER))
            && !errors(&saw),
        if saw.is_empty() {
            "nothing".to_owned()
        } else {
            saw.join(", ")
        },
    );

    if run.failures > 0 {
        println!("{} check(s) failed", run.failures);
        std::process::exit(1);
    }
    println!("all checks passed");
    Ok(())
}
