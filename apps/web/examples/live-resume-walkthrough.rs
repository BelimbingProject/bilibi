//! Running proof that a dropped live socket resumes the state it mounted
//! instead of mounting it anew (issue 1256), against an explicitly supplied
//! disposable, migrated DATABASE_URL.
//!
//! A fixture page (`/resume-reference`, which lives only in this executable)
//! and one panel on it each hold a dialog and a typed value. The run opens a
//! socket, opens the dialogs, types into them and drops the socket. A second
//! socket mounting the same address with the same browser page name must get
//! the dialogs back with the typed values; one with another name, another
//! address or another session must not. A dialog the server closed before the
//! drop stays closed.
//!
//! Each line says what was checked; a line starting `FAIL` makes the run exit
//! non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_LIVE_RESUME_DEMO=yes and DATABASE_URL.
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Contribution, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES,
    },
    Layer, Module, Provenance, Service,
};
use bilibi_security::Scope;
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest, PageService, PanelSpec,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/resume_reference";
const SERVICE: &str = "extensions/resume_reference.pages";
const PATH: &str = "/resume-reference";

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A dialog and its typed value, kept by the page or the panel.
#[derive(Default)]
struct Draft {
    open: bool,
    value: String,
}
impl Draft {
    fn handle(&mut self, name: &str, event: &Value) -> bool {
        match name {
            "open" => self.open = true,
            "close" => {
                self.open = false;
                self.value.clear();
            }
            "append" => self.value.push('!'),
            "change" => {
                self.value = event
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
            _ => return false,
        }
        true
    }
    fn html(&self, id: &str) -> String {
        if !self.open {
            return format!("<p id={id}-closed>closed</p>");
        }
        format!(
            "<dialog id={id}-dialog open><label>Name <input id={id}-value name=value value=\"{}\"></label></dialog>",
            escape(&self.value)
        )
    }
}
struct Reference;
struct ReferenceState {
    draft: Draft,
}
impl Page<Scope, Error> for Reference {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            Ok(PageBody {
                html: "<section id=resume-reference><h1>Resume reference</h1><div id=resume-panel></div></section>".into(),
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "page" => Box::new(ReferenceState {
                    draft: Draft::default(),
                }),
                "panel" => Box::new(PanelState(Draft::default())),
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}
impl LiveState<Scope, Error> for ReferenceState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(event) = request.input {
                let name = event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !self.draft.handle(name, event) {
                    return Err(Error::Invalid);
                }
            }
            Ok(LiveBody {
                html: format!(
                    "<section id=resume-reference><h1>Resume reference</h1>{}<div id=resume-panel></div></section>",
                    self.draft.html("page")
                ),
                ..LiveBody::default()
            })
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        vec![PanelSpec {
            id: "resume-panel".into(),
            embed: "extensions/resume_reference.panel".into(),
            path: HashMap::new(),
            query: HashMap::new(),
        }]
    }
}
struct PanelState(Draft);
impl LiveState<Scope, Error> for PanelState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(event) = request.input {
                let name = event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !self.0.handle(name, event) {
                    return Err(Error::Invalid);
                }
            }
            Ok(LiveBody {
                html: format!("<div id=resume-panel>{}</div>", self.0.html("panel")),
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
    Contribution::new(ROUTES, "extensions/resume_reference.page", Provenance {module: MODULE, source: file!(), line: line!()}, &Route { company_scope: CompanyScope::Tenant,
        method: Method::Get, path: PATH, service: SERVICE, operation: "page", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "extensions/resume_reference.panel", Provenance {module: MODULE, source: file!(), line: line!()}, &Embed {
        slot: "resume.panel", context: EmbedContext::Record {kind: "resume"}, service: SERVICE, operation: "panel", access: Access::SignedIn,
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

async fn connect(addr: &str, host: &str, token: &str) -> Result<Socket> {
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
async fn sign_in(db: &mut Db, tenant: i64, user: i64) -> Result<String> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,$2,$3,$4,now()+interval '24 hours','portable')",
        &[&bilibi_base::session::session_id(&token), &tenant, &user, &csrf],
    ).await?;
    db.release();
    Ok(token)
}
async fn send(socket: &mut Socket, value: Value) -> Result<()> {
    socket
        .send(Message::text(value.to_string()))
        .await
        .map_err(internal)
}
async fn next(socket: &mut Socket, seconds: u64) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(seconds), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => return serde_json::from_str(&text).ok(),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => return None,
        }
    }
}
/// Every frame the server sends within the window, joined for a look.
async fn frames(socket: &mut Socket) -> String {
    let mut seen = String::new();
    while let Some(frame) = next(socket, 1).await {
        seen.push_str(frame["html"].as_str().unwrap_or_default());
        seen.push_str(frame["notice"].as_str().unwrap_or_default());
    }
    seen
}
async fn mount(socket: &mut Socket, resume: &str, seq: u64, params: Value) -> String {
    send(
        socket,
        json!({"type": "mount", "path": PATH, "params": params, "resume": {"id": resume, "seq": seq}, "request_id": 1}),
    )
    .await
    .ok();
    frames(socket).await
}
async fn event(socket: &mut Socket, target: &str, payload: Value) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(2);
    send(
        socket,
        json!({"type": "event", "target": target, "payload": payload, "request_id": NEXT.fetch_add(1,Ordering::Relaxed)}),
    )
    .await
    .ok();
    frames(socket).await
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_LIVE_RESUME_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_LIVE_RESUME_DEMO=yes: this installs the walkthrough fixture."
        );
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
    let token = sign_in(db, 1, 1).await?;

    println!("== a dialog and its typed value wait across a drop");
    let mut first = connect(&addr, &host, &token).await?;
    mount(&mut first, "page-a", 1, json!({})).await;
    let seen = event(&mut first, "page", json!({"type": "open"})).await;
    run.expect(
        "the page opens its dialog",
        seen.contains("id=page-dialog"),
        "page-dialog rendered",
    );
    let seen = event(
        &mut first,
        "page",
        json!({"type": "change", "value": "typed"}),
    )
    .await;
    run.expect(
        "the page keeps the typed value",
        seen.contains("value=\"typed\""),
        "value typed",
    );
    let seen = event(&mut first, "resume-panel", json!({"type": "open"})).await;
    run.expect(
        "the panel opens its dialog",
        seen.contains("id=panel-dialog"),
        "panel-dialog rendered",
    );
    let seen = event(
        &mut first,
        "resume-panel",
        json!({"type": "change", "value": "typed-panel"}),
    )
    .await;
    run.expect(
        "the panel keeps the typed value",
        seen.contains("value=\"typed-panel\""),
        "panel value typed",
    );
    // The second socket mounts while the first has not exited: it takes the
    // page instance over and the first hands its state over.
    let mut second = connect(&addr, &host, &token).await?;
    let seen = mount(&mut second, "page-a", 2, json!({})).await;
    run.expect(
        "the reconnect reopens the page dialog with its typed value",
        seen.contains("id=page-dialog") && seen.contains("value=\"typed\""),
        "page dialog and value restored",
    );
    run.expect(
        "the reconnect reopens the panel dialog with its typed value",
        seen.contains("id=panel-dialog") && seen.contains("value=\"typed-panel\""),
        "panel dialog and value restored",
    );
    let action =
        json!({"type":"event","target":"page","payload":{"type":"append"},"request_id":100});
    for _ in 0..2 {
        send(&mut second, action.clone()).await.ok();
        let result = frames(&mut second).await;
        run.expect(
            "a repeated action returns the first result",
            result.contains("value=\"typed!\""),
            "one appended character",
        );
    }
    let _ = first.close(None).await;
    drop(first);
    let _ = second.close(None).await;
    drop(second);
    tokio::time::sleep(Duration::from_millis(500)).await;

    println!("== another page name or address gets a fresh page");
    let mut third = connect(&addr, &host, &token).await?;
    let seen = mount(&mut third, "page-b", 1, json!({})).await;
    run.expect(
        "another browser page name does not resume",
        !seen.contains("id=page-dialog") && !seen.contains("id=panel-dialog"),
        "fresh page",
    );
    let _ = third.close(None).await;
    drop(third);
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut fourth = connect(&addr, &host, &token).await?;
    let seen = mount(&mut fourth, "page-a", 3, json!({"x": "1"})).await;
    run.expect(
        "another address does not resume",
        !seen.contains("id=page-dialog"),
        "fresh page",
    );
    let _ = fourth.close(None).await;
    drop(fourth);
    tokio::time::sleep(Duration::from_millis(500)).await;

    println!("== a dialog the server closed stays closed");
    let mut fifth = connect(&addr, &host, &token).await?;
    mount(&mut fifth, "page-c", 1, json!({})).await;
    event(&mut fifth, "page", json!({"type": "open"})).await;
    event(&mut fifth, "page", json!({"type": "close"})).await;
    let _ = fifth.close(None).await;
    drop(fifth);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut sixth = connect(&addr, &host, &token).await?;
    let seen = mount(&mut sixth, "page-c", 2, json!({})).await;
    run.expect(
        "a closed dialog is not reopened",
        !seen.contains("id=page-dialog"),
        "still closed",
    );
    let _ = sixth.close(None).await;
    drop(sixth);
    tokio::time::sleep(Duration::from_millis(500)).await;

    println!("== another session cannot resume it");
    let other = sign_in(db, 1, 2).await?;
    let mut seventh = connect(&addr, &host, &other).await?;
    let seen = mount(&mut seventh, "page-a", 4, json!({})).await;
    run.expect(
        "another session's page does not resume",
        !seen.contains("id=page-dialog"),
        "fresh page",
    );
    let _ = seventh.close(None).await;

    if run.failures > 0 {
        return Err(Error::Invalid);
    }
    Ok(())
}
