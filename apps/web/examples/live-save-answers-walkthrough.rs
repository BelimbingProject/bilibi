//! Running proof that a live save and the drawings around it never answer from
//! access or settings read before the save (Base Authz README, "One page load
//! asks once"), against an explicitly supplied disposable, migrated
//! DATABASE_URL.
//!
//! A fixture page (`/save-answers-reference`, which lives only in this
//! executable) and its two panels each show what the reader may do and one
//! setting. The real host serves `/live` on a free local port:
//!
//! - one drawing asks a question once, the page's panels share one drawing, and
//!   the save itself asks every time;
//! - a permission another request removes between the read that finds the
//!   field's version and the save refuses the save;
//! - a save that changes a setting, a field restriction, a desk, a role or a
//!   denied permission is answered by a page and panels that show the change;
//! - two people saving at the same time each see their own answers;
//! - with the shell around the page, a save redraws its menu with the change,
//!   and the page, panels and shell are one drawing;
//! - a retried save is not run again, and one new drawing of the page, panels
//!   and shell answers it.
//!
//! A line starting `FAIL` makes the run exit non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_LIVE_SAVE_ANSWERS_DEMO=yes and DATABASE_URL.
use bilibi_base::settings::{Settings, Target};
use bilibi_database::{page_load, Db, Error, Result};
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Contribution, Embed, EmbedContext, Method, Route, EMBEDS, ROUTES,
    },
    Layer, Module, Provenance, Service,
};
use bilibi_tenancy::{AccessQuestion, Scope};
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest, PageService, PanelSpec,
};
use bilibi_ui::{Html, InlineEdit, InlineField};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc, OnceLock,
    },
    time::Duration,
};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/save_answers_reference";
const SERVICE: &str = "extensions/save_answers_reference.pages";
const PATH: &str = "/save-answers-reference";
const PANELS: [&str; 2] = ["save-answers-one", "save-answers-two"];
const KEY: &str = bilibi_company::VIEW;
const VIEWER: i64 = 2;
const ADMIN: i64 = 4;
const DENY: &str = "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,2,'admin.company.view',false) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false";
const ALLOW: &str = "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=2";

/// What one save changes, each of which the page must show at once.
const CHANGES: [(&str, &str); 5] = [
    ("setting", "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('localization.timezone',1,'tenant',1,'\"Pacific/Chatham\"',false) ON CONFLICT(key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value"),
    ("restriction", "INSERT INTO field_restrictions(tenant_id,table_id,field_id,role_id) SELECT 1,'companies','website',role_id FROM principal_roles WHERE tenant_id=1 AND user_id=2"),
    ("desk", "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,2,2)"),
    ("role", "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1,2,id FROM roles WHERE tenant_id=1 AND code='hr'"),
    ("denial", DENY),
];

/// The menu link in the shell, and the change that removes the permission it
/// needs.
const LINK: &str = "href=\"/companies\"";
const UNLIST: (&str, &str) = ("unlisted", "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,2,'admin.company.list',false) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false");

/// Removes the viewer's permission once the next save has begun.
static REVOKE: AtomicBool = AtomicBool::new(false);
/// Removes the menu's permission once the second panel is next drawn, which is
/// before the shell is.
static UNLIST_MIDWAY: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicUsize = AtomicUsize::new(0);
/// How often [`Counted`] was asked of the database by a drawing and a save.
static DRAWN: AtomicUsize = AtomicUsize::new(0);
static ACTED: AtomicUsize = AtomicUsize::new(0);
static SETTINGS: OnceLock<Arc<Settings>> = OnceLock::new();
static POOL: OnceLock<bilibi_database_pool::Pool> = OnceLock::new();

#[derive(Eq, Hash, PartialEq)]
struct Counted;
impl AccessQuestion for Counted {
    type Answer = ();
}
async fn count(scope: &Scope, asked: &'static AtomicUsize) -> Result<()> {
    scope
        .remembered(Counted, async {
            asked.fetch_add(1, SeqCst);
            Ok(())
        })
        .await
}

/// Everything the page shows that a save can change.
async fn verdict(db: &Db, scope: &Scope) -> Result<String> {
    let client = &**db.get().await?;
    let holds = bilibi_authz::holds(client, scope, KEY).await?;
    let keys =
        bilibi_authz::effective_capabilities_in_company(client, scope, scope.user(), None).await?;
    let works = bilibi_company::work_companies(client, scope, &[bilibi_company::VIEW]).await?;
    let works: Vec<_> = works.iter().map(|one| one.id.get()).collect();
    let desk = bilibi_company::authorize_work_target(client, scope, 2, KEY)
        .await
        .is_ok();
    let withheld = bilibi_authz::fields::restricted(client, scope).await?;
    let withheld: usize = withheld.values().map(|fields| fields.len()).sum();
    let settings = SETTINGS.get().ok_or(Error::Internal)?;
    let zone = settings
        .get(client, scope, Target::Tenant, "localization.timezone")
        .await?
        .value;
    Ok(format!(
        "user {} holds {holds}, {} keys, works in {works:?}, second desk {desk}, {withheld} withheld, {zone}",
        scope.user(),
        keys.allowed.len(),
    )
    .replace('"', ""))
}
async fn drawn(db: &Db, scope: &Scope) -> Result<String> {
    count(scope, &DRAWN).await?;
    count(scope, &DRAWN).await?;
    Ok(format!("<p>[{}]</p>", verdict(db, scope).await?))
}

/// Writes as another request does, on a connection and a task of its own.
async fn elsewhere(sql: &'static str) -> Result<()> {
    let pool = POOL.get().ok_or(Error::Internal)?.clone();
    tokio::spawn(async move {
        let other = pool.open();
        other.get().await?.batch_execute(sql).await?;
        Ok::<_, Error>(())
    })
    .await
    .map_err(internal)?
}

struct Reference;
impl Page<Scope, Error> for Reference {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async {
            Ok(PageBody {
                html: String::new(),
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "page" => Box::new(PageState),
                "one" => Box::new(PanelState(PANELS[0])),
                "two" => Box::new(PanelState(PANELS[1])),
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}
struct PageState;
impl PageState {
    async fn save(&self, db: &mut Db, scope: &Scope, change: &str) -> Result<()> {
        if REVOKE.swap(false, SeqCst) {
            elsewhere(DENY).await?;
        }
        count(scope, &ACTED).await?;
        count(scope, &ACTED).await?;
        // Asked before the transaction too, where a kept answer would pass.
        bilibi_authz::authorize_key(&**db.get().await?, scope, KEY).await?;
        verdict(db, scope).await?;
        let sql = CHANGES.iter().chain([&UNLIST]).find(|one| one.0 == change);
        let tx = db.get_mut().await?.transaction().await?;
        bilibi_authz::authorize_key(&*tx, scope, KEY).await?;
        if let Some((_, sql)) = sql {
            tx.batch_execute(sql).await?;
        }
        tx.commit().await?;
        SAVED.fetch_add(1, SeqCst);
        Ok(())
    }
    async fn draw(&self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        let mut field = InlineField::new("save-answers-name", "name", "Name", "Ada").version(1);
        field.id_value = "1".into();
        let field = Html::render(&InlineEdit { field }).map_err(|_| Error::Internal)?;
        let anchors =
            PANELS.map(|id| format!("<div data-live-ignore><div id=\"{id}\"></div></div>"));
        Ok(LiveBody {
            html: format!(
                "<section id=\"save-answers\">{}{}{}</section>",
                drawn(db, scope).await?,
                field.as_str(),
                anchors.concat()
            ),
            ..LiveBody::default()
        })
    }
}
impl LiveState<Scope, Error> for PageState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(event) = request.input {
                let change = event["value"].as_str().unwrap_or_default();
                self.save(request.db, request.scope, change).await?;
            }
            page_load::redraw(self.draw(request.db, request.scope)).await
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        PANELS
            .iter()
            .zip(["one", "two"])
            .map(|(id, embed)| PanelSpec {
                id: (*id).into(),
                embed: format!("extensions/save_answers_reference.{embed}"),
                path: HashMap::new(),
                query: HashMap::new(),
            })
            .collect()
    }
}
struct PanelState(&'static str);
impl LiveState<Scope, Error> for PanelState {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let shown = drawn(request.db, request.scope).await?;
            if self.0 == PANELS[1] && UNLIST_MIDWAY.swap(false, SeqCst) {
                elsewhere(UNLIST.1).await?;
            }
            Ok(LiveBody {
                html: format!("<div id=\"{}\">{shown}</div>", self.0),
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
    Contribution::new(ROUTES, "extensions/save_answers_reference.page", Provenance {module: MODULE, source: file!(), line: line!()}, &Route { company_scope: CompanyScope::Tenant,
        method: Method::Get, path: PATH, service: SERVICE, operation: "page", access: Access::SignedIn, framed: true,
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "extensions/save_answers_reference.one", Provenance {module: MODULE, source: file!(), line: line!()}, &Embed {
        slot: "extensions/save_answers_reference.one", context: EmbedContext::Record { kind: MODULE },
        service: SERVICE, operation: "one", access: Access::SignedIn,
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "extensions/save_answers_reference.two", Provenance {module: MODULE, source: file!(), line: line!()}, &Embed {
        slot: "extensions/save_answers_reference.two", context: EmbedContext::Record { kind: MODULE },
        service: SERVICE, operation: "two", access: Access::SignedIn,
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

/// Opens the page for `user` and returns the replies and the session token
/// with the socket. A framed socket has no shell around the page.
async fn open(
    db: &mut Db,
    host: &str,
    user: i64,
    framed: bool,
) -> Result<(Socket, String, Vec<Value>)> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,$2,$3,now()+interval '24 hours','portable')",
        &[&bilibi_base::session::session_id(&token), &user, &csrf],
    ).await?;
    db.release();
    let mut request = format!("{}/live?framed={framed}", host.replacen("http", "ws", 1))
        .into_client_request()
        .map_err(internal)?;
    let headers = request.headers_mut();
    headers.insert("Origin", host.parse().map_err(internal)?);
    let cookie = format!("__Host-bilibi_session={token}");
    headers.insert("Cookie", cookie.parse().map_err(internal)?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(internal)?;
    let mount = json!({"type": "mount", "path": PATH, "params": {}, "request_id": 1});
    let reply = send(&mut socket, mount).await?;
    Ok((socket, token, reply))
}
/// Every reply to one request: the page or an error, then the panels.
async fn send(socket: &mut Socket, frame: Value) -> Result<Vec<Value>> {
    let request = frame["request_id"].clone();
    socket
        .send(Message::text(frame.to_string()))
        .await
        .map_err(internal)?;
    let mut reply: Vec<Value> = Vec::new();
    // A busy machine can take long to answer, so wait up to 60 s.
    while reply.len() < 1 + PANELS.len() && !reply.iter().any(|one| one["type"] == "error") {
        let frame = tokio::time::timeout(Duration::from_secs(60), socket.next())
            .await
            .map_err(internal)?
            .ok_or(Error::Internal)?
            .map_err(internal)?;
        if let Message::Text(text) = frame {
            let frame: Value = serde_json::from_str(&text).map_err(internal)?;
            // The timer's refresh answers no request.
            if frame["request_id"] == request {
                reply.push(frame);
            }
        }
    }
    Ok(reply)
}
/// The frame that saves the inline field, as the browser sends it.
fn save_frame(request: u64, value: &str) -> Value {
    json!({"type": "event", "target": "page", "request_id": request, "payload": {
        "type": "save_field", "id": "1", "field": "name", "value": value,
        "fact": "save-answers-name", "original": "Ada",
    }})
}
async fn save(socket: &mut Socket, request: u64, value: &str) -> Result<Vec<Value>> {
    send(socket, save_frame(request, value)).await
}
/// The shell around the page, when the reply drew it again.
fn shell(reply: &[Value]) -> Option<&str> {
    reply.first().filter(|frame| frame["target"] == "app")?["html"].as_str()
}
/// What the page and each panel showed.
fn shown(reply: &[Value]) -> Vec<&str> {
    reply
        .iter()
        .filter_map(|frame| {
            let html = frame["html"].as_str()?;
            Some(html.split_once("<p>[")?.1.split_once("]</p>")?.0)
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_LIVE_SAVE_ANSWERS_DEMO").as_deref() != Ok("yes") {
        eprintln!("Set BILIBI_DISPOSABLE_LIVE_SAVE_ANSWERS_DEMO=yes on a freshly migrated disposable database.");
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    db.get().await?.batch_execute(
        "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human'),(11,1,'lee_viewer','Lee Viewer','human') ON CONFLICT DO NOTHING; \
         UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; UPDATE users SET person_id=11 WHERE tenant_id=1 AND id=2; \
         INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,2,1) ON CONFLICT DO NOTHING; \
         SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));",
    ).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let host = format!("http://{}", listener.local_addr().map_err(internal)?);
    let app = bilibi_web::App::new(&pool, &host)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    if SETTINGS.set(settings).is_err() || POOL.set(pool.clone()).is_err() {
        return Err(Error::Internal);
    }
    let router = bilibi_web::staff_router(app.clone());
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut run = Run { failures: 0 };
    let (mut viewer, token, _) = open(db, &host, VIEWER, true).await?;
    let (mut admin, admin_token, _) = open(db, &host, ADMIN, true).await?;

    println!("== what one save asks");
    DRAWN.store(0, SeqCst);
    ACTED.store(0, SeqCst);
    let reply = save(&mut viewer, 2, "none").await?;
    let (drawings, acting) = (DRAWN.load(SeqCst), ACTED.load(SeqCst));
    run.expect(
        "the save is answered by the page and both panels",
        shown(&reply).len() == 3,
        reply.len(),
    );
    run.expect(
        "the version read, the page and the panels together each ask once",
        drawings == 3,
        drawings,
    );
    run.expect("the save asks every time", acting == 2, acting);

    println!("== a permission removed once the save has begun");
    let before = SAVED.load(SeqCst);
    REVOKE.store(true, SeqCst);
    let reply = save(&mut viewer, 3, "none").await?;
    run.expect(
        "the save is refused and writes nothing",
        reply[0]["type"] == "error"
            && reply[0]["message"] == bilibi_ui::forbidden("perform this action")
            && SAVED.load(SeqCst) == before,
        reply[0]["message"].clone(),
    );
    db.get().await?.batch_execute(ALLOW).await?;
    db.release();

    println!("== a save that changes what its own answer shows");
    for (nth, (change, _)) in CHANGES.iter().enumerate() {
        let scope = app.security.guard(db, &token).await?;
        let old = verdict(db, &scope).await?;
        db.release();
        let reply = save(&mut viewer, 4 + nth as u64, change).await?;
        let scope = app.security.guard(db, &token).await?;
        let new = verdict(db, &scope).await?;
        db.release();
        let saw = shown(&reply);
        run.expect(
            &format!("{change}: the page and both panels show the change"),
            new != old && saw.len() == 3 && saw.iter().all(|one| *one == new),
            format!("{old} -> {}", saw.join(" | ")),
        );
    }
    db.get().await?.batch_execute(ALLOW).await?;
    db.release();

    println!("== two people saving at the same time");
    let mut expected = Vec::new();
    for token in [&token, &admin_token] {
        let scope = app.security.guard(db, token).await?;
        expected.push(verdict(db, &scope).await?);
    }
    db.release();
    run.expect(
        "their answers differ",
        expected[0] != expected[1],
        expected.join(" | "),
    );
    let mut own = true;
    for request in 20..25 {
        let (one, two) = tokio::join!(
            save(&mut viewer, request, "none"),
            save(&mut admin, request, "none")
        );
        for (reply, expected) in [one?, two?].iter().zip(&expected) {
            let saw = shown(reply);
            own &= saw.len() == 3 && saw.iter().all(|one| one == expected);
        }
    }
    run.expect(
        "each page shows its own reader's answers",
        own,
        "5 saves each",
    );
    // Their timers would draw, and count, beside the sockets below.
    drop((viewer, admin));

    println!("== the shell around the page");
    let (mut unframed, token, mounted) = open(db, &host, VIEWER, false).await?;
    // A tab out of view is not refreshed on the timer.
    let hidden = json!({"type": "visibility", "hidden": true});
    unframed
        .send(Message::text(hidden.to_string()))
        .await
        .map_err(internal)?;
    run.expect(
        "the shell's menu starts with the link",
        shell(&mounted).is_some_and(|html| html.contains(LINK)),
        LINK,
    );
    let reply = save(&mut unframed, 30, UNLIST.0).await?;
    run.expect(
        "a save that removes the permission redraws the menu without the link",
        shell(&reply).is_some_and(|html| !html.contains(LINK)),
        shown(&reply).join(" | "),
    );
    db.get().await?.batch_execute(ALLOW).await?;
    db.release();
    UNLIST_MIDWAY.store(true, SeqCst);
    let reply = save(&mut unframed, 31, "none").await?;
    let scope = app.security.guard(db, &token).await?;
    let now = verdict(db, &scope).await?;
    db.release();
    let before = shown(&reply);
    run.expect(
        "the page, panels and shell are one drawing",
        before.len() == 3
            && before.iter().all(|one| *one != now)
            && shell(&reply).is_some_and(|html| html.contains(LINK)),
        format!("{} then {now}", before.join(" | ")),
    );

    println!("== a retried save");
    DRAWN.store(0, SeqCst);
    ACTED.store(0, SeqCst);
    let saved = SAVED.load(SeqCst);
    let mut retry = save_frame(31, "none");
    retry["retry"] = json!(true);
    let reply = send(&mut unframed, retry).await?;
    let (drawings, acting) = (DRAWN.load(SeqCst), ACTED.load(SeqCst));
    run.expect(
        "the save is not run again",
        acting == 0 && SAVED.load(SeqCst) == saved,
        acting,
    );
    let saw = shown(&reply);
    run.expect(
        "the page and both panels show what changed since",
        saw.len() == 3 && saw.iter().all(|one| *one == now),
        saw.join(" | "),
    );
    run.expect(
        "the shell's menu shows it too",
        shell(&reply).is_some_and(|html| !html.contains(LINK)),
        LINK,
    );
    run.expect("one drawing answers the retry", drawings == 1, drawings);
    db.get().await?.batch_execute(ALLOW).await?;
    db.release();

    if run.failures > 0 {
        println!("{} check(s) failed", run.failures);
        std::process::exit(1);
    }
    println!("all checks passed");
    Ok(())
}
