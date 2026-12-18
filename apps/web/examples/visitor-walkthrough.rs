//! Manual walkthrough of public visitor sessions (issue 513, ADR 27) against an
//! explicitly supplied disposable, migrated DATABASE_URL.
//!
//! A fixture channel (`walkthrough/chat`, which lives only in this executable)
//! keeps conversations in memory, takes its sites from a small table, and
//! stores a visitor's files through Base Media's attachment path as the
//! declared system principal `walkthrough-visitor`, so the scan decides who
//! may read them. The real host serves `/visitor/v1`.
//!
//! `prepare` (default) serves the host on a free local port and plays a
//! browser by hand: it opens sessions from allowed and refused origins, chats
//! over the socket (messages, typing, a clean and an infected file, an
//! oversize file, a broken chunk, a file of several chunks, the in-transit
//! budget, one sender's share of it and a stalled file, a site that takes
//! no files or only small ones), downloads staff-sent attachments (safe headers,
//! filename cleaning, scan and cross-conversation isolation, rate limit), sees a staff reply
//! arrive, hits each rate limit (a frame over its budget costs no session
//! read), fills a site's and a sender's sockets, sends requests through a
//! proxy on another machine before and after the operator lists it,
//! expires, renews, ends and revokes a session, proves another
//! tenant's visitor sees none of this tenant's conversations, and sends a
//! visitor token to every kind of staff route. Each line says what was sent
//! and what answered; a line starting `FAIL` makes the run exit non-zero.
//!
//! `serve` runs the host for a real browser on BIND_ADDR (PUBLIC_ORIGIN, or
//! APP_ORIGIN when unset, must be its address; Base Public binds tenant 1's
//! site to that name only when it is not APP_ORIGIN's), a customer's page on another origin on PAGE_ADDR (default
//! 127.0.0.1:3992, which embeds the client under a strict Content-Security-
//! Policy: `/?site=other-desk` embeds the other tenant's site) and a staff
//! control address on CONTROL_ADDR (default 127.0.0.1:3991): `/reply?subject=…&text=…`,
//! `/send-file?subject=…&name=…&content=…` (optional `tenant`), `/revoke?subject=…`,
//! `/origins?site=…&list=…` (comma-separated; empty closes the site),
//! `/uploads?site=…&max=…` (the site's own file size limit in bytes, `0`
//! for no files; no `max` removes it) and `/state`. The page's
//! `?position=left` embeds the client with `data-position="left"`. VISITOR_ORIGINS (comma-separated) lists the origins the sites
//! allow; the sites are `front-desk` (tenant 1) and `other-desk` (tenant 2).
//!
//! Environment: BILIBI_DISPOSABLE_VISITOR_DEMO=yes, DATABASE_URL and
//! BILIBI_MEDIA_DEMO_ROOT (an empty directory the media disk may use).
use bilibi_authz::{
    SystemAuthentication, SystemPrincipalDefinition, SystemScope, VocabularyContribution,
    VOCABULARY,
};
use bilibi_base::media::{
    AttachmentSubject, Media, Rules, ScanFacts, ScanFuture, Scanner, Subject, SubjectAction,
    SubjectOwner, Upload as MediaUpload, Verdict, SUBJECTS,
};
use bilibi_base::settings::{Settings, Target};
use bilibi_base::visitor::{
    Channel, ChannelFuture, ChannelService, Download, Frame, Hello, Outbox, Site, Upload,
    VisitorChannel, VisitorScope, Visitors, CHANNELS,
};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance, Service, Services};
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, Scope};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream, sync::broadcast};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const MODULE: &str = "extensions/visitor_walkthrough";
const CHANNEL: &str = "walkthrough/chat";
const SERVICE: &str = "extensions/visitor_walkthrough.channel";
const SUBJECT_KIND: &str = "walkthrough.chat";
const PRINCIPAL: &str = "walkthrough-visitor";
macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! { Contribution::new(VOCABULARY, "visitor_walkthrough.principals", provenance!(), &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[], roles: &[],
    system_principals: &[SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &[] }],
}) }
inventory::submit! { Contribution::new(CHANNELS, CHANNEL, provenance!(), &Channel { key: CHANNEL, service: SERVICE }) }
inventory::submit! { Module {
    id: MODULE, layer: Layer::Extensions,
    dependencies: &["base/visitor", "base/media", "base/tenancy", "base/authz"],
    migrations: &[],
    services: &[Service { id: SERVICE, factory: |_| Ok(Arc::new(ChannelService(conversations()))) }],
} }

/// The fixture channel's data: sites, conversations and what staff did.
struct Conversations {
    sites: Mutex<HashMap<String, (i64, Vec<String>)>>,
    /// A site's own file size limit, where the fixture set one.
    upload_limits: Mutex<HashMap<String, u64>>,
    chats: Mutex<HashMap<(i64, String), Chat>>,
    next: Mutex<u32>,
    /// The subject the latest visitor was admitted under.
    last: Mutex<String>,
    services: OnceLock<Arc<Services>>,
}
struct Chat {
    items: Vec<Value>,
    wake: broadcast::Sender<()>,
}
fn conversations() -> Arc<Conversations> {
    static CHANNEL: OnceLock<Arc<Conversations>> = OnceLock::new();
    CHANNEL
        .get_or_init(|| {
            Arc::new(Conversations {
                sites: Mutex::default(),
                upload_limits: Mutex::default(),
                chats: Mutex::default(),
                next: Mutex::default(),
                last: Mutex::default(),
                services: OnceLock::new(),
            })
        })
        .clone()
}
impl Conversations {
    fn push(&self, tenant: i64, subject: &str, mut item: Value) -> Option<u64> {
        let mut chats = self.chats.lock().unwrap();
        let chat = chats.get_mut(&(tenant, subject.to_owned()))?;
        let seq = chat.items.len() as u64 + 1;
        item["seq"] = json!(seq);
        chat.items.push(item);
        let _ = chat.wake.send(());
        Some(seq)
    }
    fn exists(&self, tenant: i64, subject: &str) -> bool {
        self.chats
            .lock()
            .unwrap()
            .contains_key(&(tenant, subject.to_owned()))
    }
    /// A staff member's reply into the conversation.
    fn reply(&self, tenant: i64, subject: &str, text: &str) -> bool {
        self.push(tenant, subject, json!({"from": "agent", "text": text}))
            .is_some()
    }
    /// A file the visitor sent, stored as a draft attachment of the
    /// conversation by the declared principal: Media decides its type, the
    /// scanner its verdict.
    async fn store(&self, db: &mut Db, scope: &VisitorScope, file: Upload) -> Result<Value> {
        let services = self.services.get().ok_or(Error::Internal)?;
        let sealed = {
            let client = db.get().await?;
            let system = SystemScope::rehydrate(&**client, scope.tenant(), Some(PRINCIPAL)).await?;
            services
                .get::<Authentication>("base/tenancy.authentication")?
                .for_system(&**client, &system)
                .await?
        };
        let attachment = services
            .get::<Media>("base/media.store")?
            .upload_attachment(
                db,
                &sealed,
                AttachmentSubject {
                    kind: SUBJECT_KIND,
                    id: scope.subject(),
                },
                MediaUpload {
                    filename: file.name.clone(),
                    bytes: file.bytes,
                },
                Rules::default(),
            )
            .await
            .map_err(|_| Error::Invalid)?;
        Ok(json!({"attachment": attachment.public_id, "name": file.name}))
    }
    /// A staff-sent file stored under the conversation through Base Media,
    /// then announced to the visitor with a downloadable reference.
    async fn send_staff_file(
        &self,
        db: &mut Db,
        tenant: i64,
        subject: &str,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<String> {
        let services = self.services.get().ok_or(Error::Internal)?;
        let sealed = {
            let client = db.get().await?;
            let system = SystemScope::rehydrate(&**client, tenant, Some(PRINCIPAL)).await?;
            services
                .get::<Authentication>("base/tenancy.authentication")?
                .for_system(&**client, &system)
                .await?
        };
        let attachment = services
            .get::<Media>("base/media.store")?
            .upload_attachment(
                db,
                &sealed,
                AttachmentSubject {
                    kind: SUBJECT_KIND,
                    id: subject,
                },
                MediaUpload {
                    filename: filename.to_owned(),
                    bytes,
                },
                Rules::default(),
            )
            .await
            .map_err(|_| Error::Invalid)?;
        self.push(
            tenant,
            subject,
            json!({
                "from": "agent",
                "text": "Here is the file you asked for.",
                "attachment": { "name": filename, "file": attachment.public_id },
            }),
        );
        Ok(attachment.public_id)
    }
    /// Reads one clean attachment belonging to `scope.subject()` in
    /// `scope.tenant()` through Base Media, releasing the DB connection before
    /// reading stored bytes (ADR 38).
    async fn fetch_attachment(
        &self,
        db: &mut Db,
        scope: &VisitorScope,
        file: &str,
    ) -> Result<Download> {
        let services = self.services.get().ok_or(Error::Internal)?;
        let sealed = {
            let client = db.get().await?;
            let owned = client
                .query_opt(
                    "SELECT 1 FROM base_media_attachments WHERE tenant_id=$1 AND subject_type=$2 AND subject_id=$3 AND public_id=$4",
                    &[&scope.tenant(), &SUBJECT_KIND, &scope.subject(), &file],
                )
                .await?;
            if owned.is_none() {
                return Err(Error::NotFound);
            }
            let system = SystemScope::rehydrate(&**client, scope.tenant(), Some(PRINCIPAL)).await?;
            services
                .get::<Authentication>("base/tenancy.authentication")?
                .for_system(&**client, &system)
                .await?
        };
        let file = services
            .get::<Media>("base/media.store")?
            .open_attachment(db, &sealed, file)
            .await
            .map_err(|_| Error::Forbidden)?;
        let filename = file.filename.clone();
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut file.into_reader(), &mut bytes)
            .await
            .map_err(|_| Error::Internal)?;
        Ok(Download { filename, bytes })
    }
}
impl VisitorChannel for Conversations {
    fn site<'a>(&'a self, _db: &'a mut Db, key: &'a str) -> ChannelFuture<'a, Option<Site>> {
        Box::pin(async move {
            let sites = self.sites.lock().unwrap();
            match sites.get(key) {
                Some((tenant, origins)) if !origins.is_empty() => {
                    let site = Site::new(*tenant, key, origins.clone())?;
                    Ok(Some(match self.upload_limits.lock().unwrap().get(key) {
                        Some(max) => site.limit_uploads(*max),
                        None => site,
                    }))
                }
                _ => Ok(None),
            }
        })
    }
    fn admit<'a>(
        &'a self,
        _db: &'a mut Db,
        site: &'a Site,
        _hello: &'a Hello,
    ) -> ChannelFuture<'a, String> {
        Box::pin(async move {
            let subject = {
                let mut next = self.next.lock().unwrap();
                *next += 1;
                format!("chat-{}", *next)
            };
            *self.last.lock().unwrap() = subject.clone();
            self.chats.lock().unwrap().insert(
                (site.tenant(), subject.clone()),
                Chat {
                    items: Vec::new(),
                    wake: broadcast::channel(16).0,
                },
            );
            self.push(
                site.tenant(),
                &subject,
                json!({"from": "agent", "text": "Hello! How can we help?"}),
            );
            Ok(subject)
        })
    }
    fn receive<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a VisitorScope,
        frame: Frame,
    ) -> ChannelFuture<'a, Option<Value>> {
        Box::pin(async move {
            match frame {
                Frame::Message(body) => {
                    let text = body
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or(Error::Invalid)?;
                    let seq = self
                        .push(
                            scope.tenant(),
                            scope.subject(),
                            json!({"from": "visitor", "text": text}),
                        )
                        .ok_or(Error::NotFound)?;
                    Ok(Some(json!({"seq": seq})))
                }
                Frame::Typing(_) => Ok(None),
                Frame::Upload(file) => {
                    let stored = self.store(db, scope, file).await?;
                    let mut item = stored.clone();
                    item["from"] = json!("visitor");
                    self.push(scope.tenant(), scope.subject(), item);
                    Ok(Some(stored))
                }
            }
        })
    }
    fn since<'a>(
        &'a self,
        _db: &'a mut Db,
        scope: &'a VisitorScope,
        cursor: Option<&'a str>,
    ) -> ChannelFuture<'a, Outbox> {
        Box::pin(async move {
            let after: u64 = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
            let chats = self.chats.lock().unwrap();
            let chat = chats
                .get(&(scope.tenant(), scope.subject().to_owned()))
                .ok_or(Error::NotFound)?;
            let items: Vec<Value> = chat
                .items
                .iter()
                .filter(|item| item["seq"].as_u64().unwrap_or(0) > after)
                .cloned()
                .collect();
            Ok(Outbox {
                cursor: Some(chat.items.len().to_string()),
                items,
            })
        })
    }
    fn watch(&self, scope: &VisitorScope) -> Option<broadcast::Receiver<()>> {
        let chats = self.chats.lock().unwrap();
        Some(
            chats
                .get(&(scope.tenant(), scope.subject().to_owned()))?
                .wake
                .subscribe(),
        )
    }
    fn download<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a VisitorScope,
        file: &'a str,
    ) -> ChannelFuture<'a, Download> {
        Box::pin(async move { self.fetch_attachment(db, scope, file).await })
    }
}
/// The conversation's own rule for who may file under it: the declared
/// principal, for a conversation of the scope's tenant that exists.
struct ChatSubjects;
impl SubjectOwner for ChatSubjects {
    fn authorize<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let allowed = scope.principal() == Some(PRINCIPAL)
                && matches!(action, SubjectAction::Upload | SubjectAction::Download)
                && conversations().exists(scope.tenant(), subject_id);
            allowed.then_some(()).ok_or(Error::Forbidden)
        })
    }
}
static SUBJECT_OWNER: ChatSubjects = ChatSubjects;
inventory::submit! { Contribution::new(SUBJECTS, SUBJECT_KIND, Provenance { module: "base/media", source: file!(), line: line!() }, &Subject { owner: &SUBJECT_OWNER }) }

/// Fixture scanner: the EICAR test string is infected, everything else clean.
struct FixtureScanner;
impl Scanner for FixtureScanner {
    fn name(&self) -> &str {
        "fixture-scanner"
    }
    fn version(&self) -> String {
        "1.0 (walkthrough)".into()
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async move {
            let mut bytes = Vec::new();
            if tokio::io::AsyncReadExt::read_to_end(file, &mut bytes)
                .await
                .is_err()
            {
                return Verdict::Unavailable;
            }
            let test = eicar();
            if bytes.windows(test.len()).any(|window| window == test) {
                Verdict::Infected {
                    signature: "Eicar-Test-Signature".into(),
                }
            } else {
                Verdict::Clean
            }
        })
    }
}
/// The EICAR anti-virus test string, in two halves so this source file is not
/// itself flagged.
fn eicar() -> Vec<u8> {
    [
        r"X5O!P%@AP[4\PZX54(P^)7CC)7}$",
        "EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*",
    ]
    .concat()
    .into_bytes()
}

fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("walkthrough: {error:?}");
    Error::Internal
}
struct Setup {
    services: Arc<Services>,
    root: String,
}
async fn actor(
    setup: &Setup,
    client: &tokio_postgres::Client,
    tenant: i64,
    user: i64,
) -> Result<Scope> {
    setup
        .services
        .get::<Authentication>("base/tenancy.authentication")?
        .authenticate(client, tenant, user, "walkthrough".into())
        .await
}
async fn setting(setup: &Setup, db: &mut Db, key: &str, value: Value) -> Result<()> {
    let client = db.get_mut().await?;
    let operator = actor(setup, client, 1, 6).await?;
    let boundary = setup
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = setup.services.get::<Settings>("base/settings.store")?;
    let mut tx = boundary
        .begin(
            client,
            operator.mutation_context("visitor.walkthrough.configure"),
        )
        .await?;
    let result = async {
        settings
            .put(&mut tx, &operator, Target::Global, key, value)
            .await?;
        tx.commit().await?;
        Ok::<(), Error>(())
    }
    .await;
    db.release();
    result?;
    if key.starts_with("visitor.") {
        // The host reuses a reading of the limits for a moment.
        tokio::time::sleep(bilibi_base::visitor::POLICY_FRESH + Duration::from_millis(200)).await;
    }
    Ok(())
}
/// Gives `tenant`'s public site `host` and turns it on.
async fn public_site(db: &mut Db, app: &bilibi_web::App, tenant: i64, host: &str) -> Result<()> {
    app.services
        .get::<bilibi_base::public::Public>(bilibi_base::public::SERVICE)?
        .bind_hostname(db, &app.mutations, tenant, host, true)
        .await?
        .map_err(|_| Error::Invalid)?;
    Ok(())
}

async fn prepare_host(db: &mut Db, services: Arc<Services>) -> Result<Setup> {
    let root = std::env::var("BILIBI_MEDIA_DEMO_ROOT").map_err(|_| Error::Invalid)?;
    bilibi_walkthrough_fixture::install(db).await?;
    let _ = conversations().services.set(services.clone());
    let client = db.get_mut().await?;
    client
        .execute(
            "INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    std::fs::create_dir_all(&root).map_err(internal)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).map_err(internal)?;
    let setup = Setup { services, root };
    let disks = json!({"local": setup.root});
    setting(&setup, db, "media.disks", disks).await?;
    setting(&setup, db, "media.attachment_disk", json!("local")).await?;
    setup
        .services
        .get::<Media>("base/media.store")?
        .bind_scanner(Arc::new(FixtureScanner))?;
    Ok(setup)
}
fn open_sites(front: &[String], other: &[String]) {
    let channel = conversations();
    let mut sites = channel.sites.lock().unwrap();
    sites.insert("front-desk".into(), (1, front.to_vec()));
    sites.insert("other-desk".into(), (2, other.to_vec()));
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_VISITOR_DEMO").as_deref() != Ok("yes") {
        eprintln!("Set BILIBI_DISPOSABLE_VISITOR_DEMO=yes: this installs the walkthrough fixture.");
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
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(&pool, db).await,
        None | Some("prepare") => prepare(&pool, db).await,
        Some(_) => Err(Error::Invalid),
    }
}

async fn serve(pool: &bilibi_database_pool::Pool, db: &mut Db) -> Result<()> {
    // Base Public refuses to bind the staff site's own name (APP_ORIGIN), so
    // the public site, the only router served here, may have a name of its own.
    let staff = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://127.0.0.1:3000".into());
    let origin = std::env::var("PUBLIC_ORIGIN").unwrap_or_else(|_| staff.clone());
    let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let control = std::env::var("CONTROL_ADDR").unwrap_or_else(|_| "127.0.0.1:3991".into());
    let pages: Vec<String> = std::env::var("VISITOR_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .filter(|origin| !origin.is_empty())
        .map(str::to_owned)
        .collect();
    let page = std::env::var("PAGE_ADDR").unwrap_or_else(|_| "127.0.0.1:3992".into());
    open_sites(&pages, &pages);
    let app = bilibi_web::App::new(pool, &staff)?.at_public_site(&origin);
    let setup = prepare_host(db, app.services.clone()).await?;
    // The public listener answers for tenant 1's site at the origin's name.
    if let Some(name) = url::Url::parse(&origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    {
        if let Err(error) = public_site(db, &app, 1, &name).await {
            eprintln!(
                "Bind a hostname to tenant 1's public site first ({error}); {name} is not one."
            );
        }
    }
    db.release();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor(pool, &setup.services)?.run(stopped));
    tokio::spawn(control_server(
        pool.clone(),
        setup.services.clone(),
        control.clone(),
    ));
    tokio::spawn(page_server(page.clone(), origin.clone()));
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(internal)?;
    println!("Bilibi at {origin}; customer page at http://{page}; staff control at http://{control}; sites allow {pages:?}");
    let served = axum::serve(
        listener,
        bilibi_web::public_router(app)
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await;
    let _ = stop.send(true);
    let _ = running.await;
    served.map_err(internal)
}
fn executor(pool: &bilibi_database_pool::Pool, services: &Services) -> Result<Arc<Executor>> {
    Executor::from_services(
        services,
        pool,
        Config {
            concurrency: 4,
            poll_interval: Duration::from_millis(200),
            ..Config::default()
        },
    )
}
/// A customer's page on its own origin: nothing but the embed, under a
/// policy that allows scripts and connections to the Bilibi host only (no
/// inline script, no inline style, no frames, no images).
async fn page_server(address: String, host: String) {
    use axum::{extract::Query, http::header, response::IntoResponse, routing::get, Router};
    let socket = host.replacen("http", "ws", 1);
    let policy = format!(
        "default-src 'none'; script-src {host}; connect-src {host} {socket}; style-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let router = Router::new().route(
        "/",
        get(move |Query(q): Query<HashMap<String, String>>| {
            let policy = policy.clone();
            let host = host.clone();
            async move {
                let site = q.get("site").map_or("front-desk", String::as_str);
                let site: String = site.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
                let position = match q.get("position").map(String::as_str) {
                    Some("left") => " data-position=\"left\"",
                    Some("right") => " data-position=\"right\"",
                    _ => "",
                };
                let body = format!(
                    "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>A customer's website</title></head><body><h1>A customer's website</h1><p>This page is served from another origin than Bilibi. It embeds the visitor chat with one script tag.</p><script src=\"{host}/visitor/v1/client.js\" data-channel=\"{CHANNEL}\" data-site=\"{site}\" data-title=\"Chat with us\"{position} async></script></body></html>"
                );
                ([(header::CONTENT_SECURITY_POLICY, policy), (header::CONTENT_TYPE, "text/html; charset=utf-8".into())], body).into_response()
            }
        }),
    );
    if let Ok(listener) = tokio::net::TcpListener::bind(&address).await {
        let _ = axum::serve(listener, router).await;
    }
}
/// The staff side for a browser proof, on its own local address.
async fn control_server(
    pool: bilibi_database_pool::Pool,
    services: Arc<Services>,
    address: String,
) {
    use axum::{extract::Query, routing::get, Router};
    let channel = conversations();
    let reply = {
        let channel = channel.clone();
        get(move |Query(q): Query<HashMap<String, String>>| {
            let channel = channel.clone();
            async move {
                let tenant = q.get("tenant").and_then(|t| t.parse().ok()).unwrap_or(1);
                let ok = channel.reply(
                    tenant,
                    q.get("subject").map_or("", String::as_str),
                    q.get("text").map_or("", String::as_str),
                );
                format!("replied: {ok}")
            }
        })
    };
    let revoke = {
        let services = services.clone();
        let pool = pool.clone();
        get(move |Query(q): Query<HashMap<String, String>>| {
            let services = services.clone();
            // Each staff request is a unit of work of its own (ADR 38).
            let db = pool.open();
            async move {
                let subject = q.get("subject").cloned().unwrap_or_default();
                let client = db.get().await.map_err(|_| "database")?;
                let staff = services
                    .get::<Authentication>("base/tenancy.authentication")
                    .map_err(|_| "services")?
                    .authenticate(&**client, 1, 1, "walkthrough".into())
                    .await
                    .map_err(|_| "staff")?;
                let ended = services
                    .get::<Visitors>(bilibi_base::visitor::SERVICE)
                    .map_err(|_| "services")?
                    .revoke_subject(&**client, &staff, CHANNEL, &subject)
                    .await
                    .map_err(|_| "revoke")?;
                Ok::<_, &str>(format!("revoked: {ended}"))
            }
        })
    };
    let origins = {
        let channel = channel.clone();
        get(move |Query(q): Query<HashMap<String, String>>| {
            let channel = channel.clone();
            async move {
                let site = q.get("site").cloned().unwrap_or_default();
                let list: Vec<String> = q
                    .get("list")
                    .map(|l| {
                        l.split(',')
                            .filter(|o| !o.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut sites = channel.sites.lock().unwrap();
                match sites.get_mut(&site) {
                    Some(entry) => {
                        entry.1 = list.clone();
                        format!("{site} allows {list:?}")
                    }
                    None => "no such site".into(),
                }
            }
        })
    };
    let uploads = {
        let channel = channel.clone();
        get(move |Query(q): Query<HashMap<String, String>>| {
            let channel = channel.clone();
            async move {
                let site = q.get("site").cloned().unwrap_or_default();
                let mut limits = channel.upload_limits.lock().unwrap();
                match q.get("max").and_then(|max| max.parse::<u64>().ok()) {
                    Some(max) => {
                        limits.insert(site.clone(), max);
                        format!("{site} takes files up to {max} bytes")
                    }
                    None => {
                        limits.remove(&site);
                        format!("{site} takes files up to the operator's limit")
                    }
                }
            }
        })
    };
    let state = {
        let channel = channel.clone();
        get(move || {
            let channel = channel.clone();
            async move {
                let chats = channel.chats.lock().unwrap();
                let mut keys: Vec<_> = chats
                    .iter()
                    .map(|((tenant, subject), chat)| json!({"tenant": tenant, "subject": subject, "items": chat.items}))
                    .collect();
                keys.sort_by_key(|v| v["subject"].to_string());
                json!(keys).to_string()
            }
        })
    };
    let send_file = {
        let channel = channel.clone();
        let pool = pool.clone();
        get(move |Query(q): Query<HashMap<String, String>>| {
            let channel = channel.clone();
            let mut db = pool.open();
            async move {
                let tenant = q.get("tenant").and_then(|t| t.parse().ok()).unwrap_or(1);
                let subject = q.get("subject").cloned().unwrap_or_default();
                let name = q
                    .get("name")
                    .cloned()
                    .unwrap_or_else(|| "brochure.txt".into());
                let content = q
                    .get("content")
                    .cloned()
                    .unwrap_or_else(|| "Staff attachment contents.\n".into());
                match channel
                    .send_staff_file(&mut db, tenant, &subject, &name, content.into_bytes())
                    .await
                {
                    Ok(public_id) => format!("sent: {public_id}"),
                    Err(error) => format!("failed: {error:?}"),
                }
            }
        })
    };
    let router = Router::new()
        .route("/reply", reply)
        .route("/send-file", send_file)
        .route("/revoke", revoke)
        .route("/origins", origins)
        .route("/uploads", uploads)
        .route("/state", state);
    if let Ok(listener) = tokio::net::TcpListener::bind(&address).await {
        let _ = axum::serve(listener, router).await;
    }
}

// ---- prepare: a browser played by hand ----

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
struct Reply {
    status: u16,
    headers: String,
    body: String,
}
impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}: ")))
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}
/// The hostname a listener address answers for: a public listener answers
/// only for a hostname of a site (`base/public`), never its bare address.
static HOSTS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
fn name_listener(addr: &str, host: &str) {
    HOSTS
        .get_or_init(Mutex::default)
        .lock()
        .expect("hosts")
        .insert(addr.to_owned(), host.to_owned());
}
fn host_of(addr: &str) -> String {
    HOSTS
        .get_or_init(Mutex::default)
        .lock()
        .expect("hosts")
        .get(addr)
        .cloned()
        .unwrap_or_else(|| addr.to_owned())
}
/// One HTTP/1.1 request on a fresh connection.
async fn http(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let host = host_of(addr);
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers: String = lines
        .map(|l| {
            let (name, value) = l.split_once(": ").unwrap_or((l, ""));
            format!("{}: {value}\n", name.to_ascii_lowercase())
        })
        .collect();
    let body = if headers.contains("transfer-encoding: chunked") {
        let mut out = String::new();
        let mut rest = rest;
        while let Some((size, tail)) = rest.split_once("\r\n") {
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            out.push_str(&tail[..n.min(tail.len())]);
            rest = tail.get(n + 2..).unwrap_or("");
        }
        out
    } else {
        rest.to_owned()
    };
    Reply {
        status,
        headers,
        body,
    }
}
async fn post(addr: &str, path: &str, origin: Option<&str>, body: Value) -> Reply {
    let mut headers = vec![("Content-Type", "text/plain;charset=UTF-8")];
    if let Some(origin) = origin {
        headers.push(("Origin", origin));
    }
    http(addr, "POST", path, &headers, &body.to_string()).await
}
/// A staff route to try: what it is, its path and the headers to send.
type StaffCase<'a> = (&'a str, &'a str, Vec<(&'a str, &'a str)>);
type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;
async fn socket(addr: &str, origin: Option<&str>) -> std::result::Result<Socket, String> {
    socket_from(addr, origin, None).await
}
/// A socket as a loopback proxy would forward it for `sender`.
async fn socket_from(
    addr: &str,
    origin: Option<&str>,
    sender: Option<&str>,
) -> std::result::Result<Socket, String> {
    let mut request = format!("ws://{addr}/visitor/v1/live")
        .into_client_request()
        .map_err(|e| e.to_string())?;
    request
        .headers_mut()
        .insert("Host", host_of(addr).parse().map_err(|_| "host")?);
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("Origin", origin.parse().map_err(|_| "origin")?);
    }
    if let Some(sender) = sender {
        request
            .headers_mut()
            .insert("X-Forwarded-For", sender.parse().map_err(|_| "sender")?);
    }
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(socket, _)| socket)
        .map_err(|e| e.to_string())
}
async fn say(ws: &mut Socket, value: Value) {
    ws.send(Message::text(value.to_string()))
        .await
        .expect("send");
}
/// The next JSON frame within `seconds`, `None` when none came or the socket
/// closed.
async fn next(ws: &mut Socket, seconds: u64) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(seconds), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => return serde_json::from_str(&text).ok(),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            other => {
                eprintln!("  (socket gave nothing more: {other:?})");
                return None;
            }
        }
    }
}
/// Frames until one of type `kind`; others are skipped.
async fn until(ws: &mut Socket, kind: &str, seconds: u64) -> Option<Value> {
    while let Some(frame) = next(ws, seconds).await {
        if frame["type"] == kind {
            return Some(frame);
        }
    }
    None
}
async fn hello(ws: &mut Socket, token: &str, cursor: Option<&str>) {
    say(
        ws,
        json!({"type": "hello", "token": token, "cursor": cursor}),
    )
    .await;
}
fn shorten(token: &str) -> String {
    format!("{}…", &token[..8.min(token.len())])
}
async fn open(addr: &str, site: &str, origin: Option<&str>) -> Reply {
    post(
        addr,
        "/visitor/v1/sessions",
        origin,
        json!({"channel": CHANNEL, "site": site}),
    )
    .await
}
/// Plays a connection from another machine: a request that names
/// `X-Walkthrough-Peer` reaches the host as if that address had connected.
/// Only this walkthrough's server has it.
async fn played_peer(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let peer = request
        .headers()
        .get("x-walkthrough-peer")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<std::net::IpAddr>().ok());
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                peer, 40_000,
            )));
    }
    next.run(request).await
}
/// Opens three sessions as connections from `peer` carrying `forwarded`,
/// and answers their statuses.
async fn open_through(addr: &str, peer: &str, forwarded: &str) -> Vec<u16> {
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let reply = http(
            addr,
            "POST",
            "/visitor/v1/sessions",
            &[
                ("Content-Type", "text/plain;charset=UTF-8"),
                ("Origin", "https://shop.example.test"),
                ("X-Walkthrough-Peer", peer),
                ("X-Forwarded-For", forwarded),
            ],
            &json!({"channel": CHANNEL, "site": "front-desk"}).to_string(),
        )
        .await;
        statuses.push(reply.status);
    }
    statuses
}
/// Waits for the next minute when this one is more than `seconds` old: the
/// host counts each budget by the clock's minute.
async fn early_in_minute(seconds: u64) {
    let into = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() % 60);
    if into > seconds {
        tokio::time::sleep(Duration::from_secs(61 - into)).await;
    }
}
/// One upload chunk: `[entry id][offset][bytes]`.
async fn chunk(ws: &mut Socket, id: u32, offset: u32, bytes: &[u8]) {
    let mut frame = id.to_be_bytes().to_vec();
    frame.extend_from_slice(&offset.to_be_bytes());
    frame.extend_from_slice(bytes);
    ws.send(Message::Binary(frame.into())).await.expect("send");
}
async fn count(db: &mut Db, sql: &str) -> i64 {
    let result = match db.get().await {
        Ok(client) => client
            .query_one(sql, &[])
            .await
            .map(|r| r.get(0))
            .unwrap_or(-1),
        Err(_) => -1,
    };
    db.release();
    result
}

async fn prepare(pool: &bilibi_database_pool::Pool, db: &mut Db) -> Result<()> {
    const PAGE: &str = "https://shop.example.test";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    // Each tenant's public site has its own hostname; the listener answers
    // for a site's hostname at its own port, never for its bare address.
    let port = addr
        .rsplit_once(':')
        .map_or("", |(_, port)| port)
        .to_owned();
    name_listener(&addr, &format!("one.visitor.localhost:{port}"));
    let host = format!("http://one.visitor.localhost:{port}");
    open_sites(&[PAGE.into()], &[PAGE.into()]);
    let staff_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let staff_addr = staff_listener.local_addr().map_err(internal)?.to_string();
    let staff_host = format!("http://{staff_addr}");
    let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let other_addr = other_listener.local_addr().map_err(internal)?.to_string();
    let other_port = other_addr
        .rsplit_once(':')
        .map_or("", |(_, port)| port)
        .to_owned();
    name_listener(&other_addr, &format!("two.visitor.localhost:{other_port}"));
    let staff_app = bilibi_web::App::new(pool, &staff_host)?;
    let app = staff_app.clone().at_public_site(&host);
    let other_app = staff_app
        .clone()
        .at_public_site(&format!("http://two.visitor.localhost:{other_port}"));
    let setup = prepare_host(db, app.services.clone()).await?;
    public_site(db, &app, 1, "one.visitor.localhost").await?;
    public_site(db, &app, 2, "two.visitor.localhost").await?;
    tokio::spawn(async move {
        let _ = axum::serve(
            staff_listener,
            bilibi_web::staff_router(staff_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    tokio::spawn(async move {
        let _ = axum::serve(
            other_listener,
            bilibi_web::public_router(other_app)
                .layer(axum::middleware::from_fn(played_peer))
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(executor(pool, &setup.services)?.run(stopped));
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::public_router(app)
                .layer(axum::middleware::from_fn(played_peer))
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let mut run = Run { failures: 0 };
    let visitors = setup
        .services
        .get::<Visitors>(bilibi_base::visitor::SERVICE)?;
    let staff = actor(&setup, &**db.get().await?, 1, 1).await?;

    // The cases below open many sessions from one address; the rate-limit
    // cases tighten this again.
    setting(
        &setup,
        db,
        "visitor.sessions_per_sender_per_minute",
        json!(10_000),
    )
    .await?;
    println!("== opening a session: the origin allow-list");
    let opened = open(&addr, "front-desk", Some(PAGE)).await;
    let first_subject = conversations().last.lock().unwrap().clone();
    let token = opened.json()["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    run.expect(
        "listed origin",
        opened.status == 200
            && opened.header("access-control-allow-origin") == Some(PAGE)
            && token.starts_with("vst_"),
        format!(
            "{} token {} allow-origin {:?} vary {:?}",
            opened.status,
            shorten(&token),
            opened.header("access-control-allow-origin"),
            opened.header("vary")
        ),
    );
    run.expect(
        "the session is stored as a digest, never the token",
        count(db, &format!("SELECT count(*) FROM visitor_sessions WHERE position('{token}' in encode(token_digest,'hex')) > 0 OR encode(token_digest,'hex') = '{token}'")).await == 0
            && count(db, "SELECT count(*) FROM visitor_sessions").await == 1,
        "one row, 32-byte digest",
    );
    let refused_origins: [(&str, Option<&str>); 7] = [
        ("unlisted origin", Some("https://evil.example.test")),
        ("no Origin header", None),
        ("opaque origin `null`", Some("null")),
        (
            "listed host on another scheme",
            Some("http://shop.example.test"),
        ),
        (
            "listed host on another port",
            Some("https://shop.example.test:8443"),
        ),
        (
            "a suffix of a listed host",
            Some("https://shop.example.test.evil.test"),
        ),
        ("an origin with a path", Some("https://shop.example.test/")),
    ];
    for (label, origin) in refused_origins {
        let reply = open(&addr, "front-desk", origin).await;
        run.expect(
            label,
            reply.status == 403
                && reply.header("access-control-allow-origin").is_none()
                && reply.json()["error"] == "refused",
            format!("{} {} (no allow-origin header)", reply.status, reply.body),
        );
    }
    let unknown = open(&addr, "no-such-site", Some(PAGE)).await;
    let closed = {
        conversations()
            .sites
            .lock()
            .unwrap()
            .insert("closed".into(), (1, vec![]));
        open(&addr, "closed", Some(PAGE)).await
    };
    let channel = post(
        &addr,
        "/visitor/v1/sessions",
        Some(PAGE),
        json!({"channel": "nobody/chat", "site": "front-desk"}),
    )
    .await;
    run.expect(
        "unknown site, closed site and unknown channel answer alike",
        [&unknown, &closed, &channel]
            .iter()
            .all(|r| r.status == 403 && r.body == opened_refusal()),
        format!("{} / {} / {}", unknown.body, closed.body, channel.body),
    );
    let malformed = post(
        &addr,
        "/visitor/v1/sessions",
        Some(PAGE),
        json!({"channel": CHANNEL, "site": "front-desk", "surprise": 1}),
    )
    .await;
    run.expect(
        "an unknown field is invalid",
        malformed.status == 400,
        malformed.body.clone(),
    );
    let huge = post(
        &addr,
        "/visitor/v1/sessions",
        Some(PAGE),
        json!({"channel": CHANNEL, "site": "front-desk", "details": "x".repeat(5000)}),
    )
    .await;
    run.expect(
        "oversize details are invalid",
        huge.status == 400,
        huge.body.clone(),
    );
    let preflight = http(
        &addr,
        "OPTIONS",
        "/visitor/v1/sessions",
        &[("Origin", PAGE), ("Access-Control-Request-Method", "POST")],
        "",
    )
    .await;
    run.expect(
        "a preflight is never answered with permission",
        preflight.header("access-control-allow-origin").is_none(),
        format!("{}", preflight.status),
    );

    let script = http(&addr, "GET", "/visitor/v1/client.js", &[], "").await;
    run.expect(
        "the embeddable script is served as JavaScript any page may load, with no cookie",
        script.status == 200
            && script
                .header("content-type")
                .is_some_and(|t| t.starts_with("text/javascript"))
            && script.header("cross-origin-resource-policy") == Some("cross-origin")
            && script.header("set-cookie").is_none()
            && script.body.contains("Bilibi visitor chat client v1"),
        format!(
            "{} {:?} {} bytes",
            script.status,
            script.header("content-type"),
            script.body.len()
        ),
    );

    println!("== chatting over the socket");
    let mut ws = socket(&addr, Some(PAGE)).await.expect("socket");
    hello(&mut ws, &token, None).await;
    let ready = next(&mut ws, 5).await;
    let greeting = until(&mut ws, "items", 5).await;
    run.expect(
        "ready, then the conversation so far",
        ready
            .as_ref()
            .is_some_and(|f| f["type"] == "ready" && f["upload_max_bytes"] == 5_242_880)
            && greeting
                .as_ref()
                .is_some_and(|f| f["items"][0]["text"] == "Hello! How can we help?"),
        format!("{ready:?} {greeting:?}"),
    );
    let subject = first_subject.clone();
    say(
        &mut ws,
        json!({"type": "message", "id": 1, "body": {"text": "Is the red one in stock?"}}),
    )
    .await;
    let ack = until(&mut ws, "ack", 5).await;
    let echoed = until(&mut ws, "items", 5).await;
    run.expect(
        "a message is acknowledged and appears in the conversation",
        ack.as_ref()
            .is_some_and(|f| f["id"] == 1 && f["reply"]["seq"] == 2)
            && echoed
                .as_ref()
                .is_some_and(|f| f["items"][0]["text"] == "Is the red one in stock?"),
        format!("{ack:?}"),
    );
    say(&mut ws, json!({"type": "typing", "body": {"typing": true}})).await;
    run.expect(
        "typing is accepted without an answer",
        next(&mut ws, 1).await.is_none(),
        "silence",
    );
    conversations().reply(1, &subject, "Yes, two left.");
    let pushed = until(&mut ws, "items", 5).await;
    run.expect(
        "a staff reply is pushed to the open socket",
        pushed
            .as_ref()
            .is_some_and(|f| f["items"][0]["text"] == "Yes, two left."),
        format!("{pushed:?}"),
    );
    say(
        &mut ws,
        json!({"type": "message", "id": 2, "body": "not an object"}),
    )
    .await;
    let bad = until(&mut ws, "error", 5).await;
    run.expect(
        "a message the channel rejects is invalid, the socket stays open",
        bad.as_ref().is_some_and(|f| f["code"] == "invalid"),
        format!("{bad:?}"),
    );
    say(
        &mut ws,
        json!({"type": "message", "id": 3, "body": {"text": "x".repeat(17_000)}}),
    )
    .await;
    let big = until(&mut ws, "error", 5).await;
    run.expect(
        "a message over 16 KiB is invalid",
        big.as_ref().is_some_and(|f| f["code"] == "invalid"),
        format!("{big:?}"),
    );
    say(&mut ws, json!({"type": "hello", "token": token})).await;
    let again = until(&mut ws, "error", 5).await;
    run.expect(
        "a second hello is invalid",
        again.as_ref().is_some_and(|f| f["code"] == "invalid"),
        format!("{again:?}"),
    );

    println!("== sending files (Base Media and its scan)");
    let clean = send_file(&mut ws, 7, "note.txt", b"A clean note.\n").await;
    run.expect(
        "a clean file is acknowledged",
        clean
            .as_ref()
            .is_some_and(|f| f["type"] == "ack" && f["reply"]["attachment"].is_string()),
        format!("{clean:?}"),
    );
    let infected = send_file(&mut ws, 8, "invoice.txt", &eicar()).await;
    run.expect(
        "a file holding the test virus is acknowledged too (the scan decides later)",
        infected.as_ref().is_some_and(|f| f["type"] == "ack"),
        format!("{infected:?}"),
    );
    let mut states = Vec::new();
    for _ in 0..300 {
        states = db.get().await?
            .query("SELECT s.original_filename, s.scan_state, a.uploaded_by_principal FROM base_media_assets s JOIN base_media_attachments a ON a.media_asset_id = s.id WHERE a.subject_type = $1 ORDER BY a.id", &[&SUBJECT_KIND])
            .await?
            .iter()
            .map(|r| format!("{}={} by {}", r.get::<_, Option<String>>(0).unwrap_or_default(), r.get::<_, String>(1), r.get::<_, Option<String>>(2).unwrap_or_default()))
            .collect();
        db.release();
        if states.len() == 2 && !states.iter().any(|s| s.contains("=pending")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    run.expect(
        "the queue's scan settles each file; the virus is quarantined",
        states
            .iter()
            .any(|s| s.starts_with("note.txt=clean by walkthrough-visitor"))
            && states.iter().any(|s| s.starts_with("invoice.txt=infected")),
        states.join("; "),
    );
    let too_big = {
        say(
            &mut ws,
            json!({"type": "upload", "id": 9, "name": "huge.bin", "size": 6_000_000}),
        )
        .await;
        until(&mut ws, "error", 5).await
    };
    run.expect(
        "a file over the operator's limit is refused before any byte",
        too_big.as_ref().is_some_and(|f| f["code"] == "invalid"),
        format!("{too_big:?}"),
    );
    say(
        &mut ws,
        json!({"type": "upload", "id": 10, "name": "a.txt", "size": 10}),
    )
    .await;
    let ready_upload = until(&mut ws, "upload_ready", 5).await;
    let mut frame = 10u32.to_be_bytes().to_vec();
    frame.extend_from_slice(&5u32.to_be_bytes());
    frame.extend_from_slice(b"hello");
    ws.send(Message::Binary(frame.into())).await.expect("send");
    let skipped = until(&mut ws, "error", 5).await;
    run.expect(
        "a chunk that skips ahead drops the file",
        ready_upload.is_some() && skipped.as_ref().is_some_and(|f| f["code"] == "invalid"),
        format!("{skipped:?}"),
    );

    println!("== a site's own file size limit");
    let fixture = conversations();
    let site_limit = |max: Option<u64>| {
        let mut limits = fixture.upload_limits.lock().unwrap();
        match max {
            Some(max) => limits.insert("front-desk".into(), max),
            None => limits.remove("front-desk"),
        };
    };
    site_limit(Some(0));
    let mut limited = socket(&addr, Some(PAGE)).await.expect("socket");
    hello(&mut limited, &token, None).await;
    let none = until(&mut limited, "ready", 5).await;
    say(
        &mut limited,
        json!({"type": "upload", "id": 30, "name": "a.txt", "size": 10}),
    )
    .await;
    let refused_file = until(&mut limited, "error", 5).await;
    run.expect(
        "a site that takes no files says so in ready (0) and refuses a file before any byte",
        none.as_ref().is_some_and(|f| f["upload_max_bytes"] == 0)
            && refused_file
                .as_ref()
                .is_some_and(|f| f["id"] == 30 && f["code"] == "invalid"),
        format!("{none:?}, then {refused_file:?}"),
    );
    site_limit(Some(1_000));
    say(
        &mut limited,
        json!({"type": "upload", "id": 31, "name": "big.txt", "size": 2_000}),
    )
    .await;
    let over_site = until(&mut limited, "error", 5).await;
    say(
        &mut limited,
        json!({"type": "upload", "id": 32, "name": "small.txt", "size": 500}),
    )
    .await;
    let small = until(&mut limited, "upload_ready", 5).await;
    run.expect(
        "a site's smaller limit refuses a larger file and takes a smaller one",
        over_site
            .as_ref()
            .is_some_and(|f| f["id"] == 31 && f["code"] == "invalid")
            && small.as_ref().is_some_and(|f| f["id"] == 32),
        format!("{over_site:?}, then {small:?}"),
    );
    site_limit(Some(0));
    chunk(&mut limited, 32, 0, &[b's'; 500]).await;
    let stopped = until(&mut limited, "error", 5).await;
    run.expect(
        "a file in flight when the site stops taking files is dropped",
        stopped
            .as_ref()
            .is_some_and(|f| f["id"] == 32 && f["code"] == "invalid"),
        format!("{stopped:?}"),
    );
    site_limit(Some(10_000_000));
    let _ = limited.close(None).await;
    let mut lifted = socket(&addr, Some(PAGE)).await.expect("socket");
    hello(&mut lifted, &token, None).await;
    let operator = until(&mut lifted, "ready", 5).await;
    run.expect(
        "a site's limit above the operator's leaves the operator's",
        operator
            .as_ref()
            .is_some_and(|f| f["upload_max_bytes"] == 5_242_880),
        format!("{operator:?}"),
    );
    let _ = lifted.close(None).await;
    site_limit(None);

    println!("== downloading staff-sent attachments");
    let current_subject = conversations().last.lock().unwrap().clone();
    let staff_bytes = b"Staff brochure content.\n";
    let staff_file = conversations()
        .send_staff_file(
            db,
            1,
            &current_subject,
            "../brochure.html",
            staff_bytes.to_vec(),
        )
        .await?;
    for _ in 0..300 {
        let scan: String = db
            .get()
            .await?
            .query_one(
                "SELECT s.scan_state FROM base_media_assets s JOIN base_media_attachments a ON a.media_asset_id = s.id WHERE a.public_id = $1",
                &[&staff_file],
            )
            .await?
            .get(0);
        db.release();
        if scan != "pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let dl_post = |origin: Option<&str>, tok: &str, file: &str| {
        let body = json!({"token": tok, "file": file}).to_string();
        let origin = origin.map(str::to_owned);
        let addr = addr.clone();
        async move {
            let mut headers = vec![("Content-Type", "text/plain;charset=UTF-8")];
            if let Some(origin) = origin.as_deref() {
                headers.push(("Origin", origin));
            }
            http(&addr, "POST", "/visitor/v1/files/download", &headers, &body).await
        }
    };
    let ok_dl = dl_post(Some(PAGE), &token, &staff_file).await;
    let cd = ok_dl.header("content-disposition").unwrap_or("").to_owned();
    let cto = ok_dl
        .header("x-content-type-options")
        .unwrap_or("")
        .to_owned();
    let cc = ok_dl.header("cache-control").unwrap_or("").to_owned();
    let csp = ok_dl
        .header("content-security-policy")
        .unwrap_or("")
        .to_owned();
    let ct = ok_dl.header("content-type").unwrap_or("").to_owned();
    let acao = ok_dl
        .header("access-control-allow-origin")
        .unwrap_or("")
        .to_owned();
    run.expect(
        "clean staff-sent attachment downloads with safe headers, cleaned filename and exact bytes",
        ok_dl.status == 200
            && ok_dl.body.as_bytes() == staff_bytes
            && ct == "application/octet-stream"
            && cd == "attachment; filename*=UTF-8''brochure.html"
            && cto == "nosniff"
            && cc == "private, no-store"
            && csp == "default-src 'none'; sandbox"
            && acao == PAGE,
        format!(
            "status={} ct={ct} cd={cd} cto={cto} cc={cc} csp={csp} acao={acao}",
            ok_dl.status
        ),
    );
    // Staff-sent attachments stay downloadable even when visitor uploads are disabled.
    site_limit(Some(0));
    let dl_when_uploads_off = dl_post(Some(PAGE), &token, &staff_file).await;
    run.expect(
        "staff-sent attachment still downloads when site disables visitor uploads (upload_max_bytes=0)",
        dl_when_uploads_off.status == 200 && dl_when_uploads_off.body.as_bytes() == staff_bytes,
        format!("status={}", dl_when_uploads_off.status),
    );
    site_limit(None);
    // Quarantined/infected attachment is refused.
    let infected_id = infected
        .as_ref()
        .and_then(|f| f["reply"]["attachment"].as_str())
        .unwrap_or_default()
        .to_owned();
    let dl_infected = dl_post(Some(PAGE), &token, &infected_id).await;
    run.expect(
        "an infected attachment is refused on download",
        dl_infected.status == 403 && dl_infected.header("access-control-allow-origin").is_none(),
        format!("status={} body={}", dl_infected.status, dl_infected.body),
    );
    // Another conversation in the same tenant cannot download this visitor's file.
    let other_conv = open(&addr, "front-desk", Some(PAGE)).await.json();
    let other_conv_token = other_conv["token"].as_str().unwrap_or_default().to_owned();
    let dl_other_conv = dl_post(Some(PAGE), &other_conv_token, &staff_file).await;
    run.expect(
        "another visitor conversation in the same tenant cannot download this conversation's file",
        dl_other_conv.status == 403,
        format!(
            "status={} body={}",
            dl_other_conv.status, dl_other_conv.body
        ),
    );
    // Restore `last` to the main conversation subject for later steps.
    *conversations().last.lock().unwrap() = current_subject.clone();
    // Wrong or missing origin is refused with no CORS header.
    let dl_bad_origin = dl_post(Some("https://evil.example"), &token, &staff_file).await;
    let dl_no_origin = dl_post(None, &token, &staff_file).await;
    run.expect(
        "wrong or missing Origin is refused with no ACAO header",
        dl_bad_origin.status == 403
            && dl_bad_origin
                .header("access-control-allow-origin")
                .is_none()
            && dl_no_origin.status == 403
            && dl_no_origin.header("access-control-allow-origin").is_none(),
        format!(
            "bad={} missing={}",
            dl_bad_origin.status, dl_no_origin.status
        ),
    );
    // Invalid file references return 400; GET is never accepted (no token in URL).
    let dl_empty = dl_post(Some(PAGE), &token, "").await;
    let dl_ctrl = dl_post(Some(PAGE), &token, "bad\nref").await;
    let dl_get = http(
        &addr,
        "GET",
        &format!("/visitor/v1/files/download?token={token}&file={staff_file}"),
        &[("Origin", PAGE)],
        "",
    )
    .await;
    run.expect(
        "invalid file references return 400 and GET is refused (no token in URL)",
        dl_empty.status == 400 && dl_ctrl.status == 400 && dl_get.status == 405,
        format!(
            "empty={} ctrl={} get={}",
            dl_empty.status, dl_ctrl.status, dl_get.status
        ),
    );
    // Per-session download rate limit holds.
    let limited_session = open(&addr, "front-desk", Some(PAGE)).await.json();
    let limited_tok = limited_session["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let limited_subject = conversations().last.lock().unwrap().clone();
    let limited_file = conversations()
        .send_staff_file(db, 1, &limited_subject, "small.txt", b"ok".to_vec())
        .await?;
    *conversations().last.lock().unwrap() = current_subject.clone();
    for _ in 0..300 {
        let scan: String = db
            .get()
            .await?
            .query_one(
                "SELECT s.scan_state FROM base_media_assets s JOIN base_media_attachments a ON a.media_asset_id = s.id WHERE a.public_id = $1",
                &[&limited_file],
            )
            .await?
            .get(0);
        db.release();
        if scan != "pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    setting(&setup, db, "visitor.messages_per_minute", json!(5)).await?;
    early_in_minute(45).await;
    let mut statuses = Vec::new();
    let mut last_body = String::new();
    for _ in 0..6 {
        let reply = dl_post(Some(PAGE), &limited_tok, &limited_file).await;
        statuses.push(reply.status);
        last_body = reply.body;
    }
    let last_json: Value = serde_json::from_str(&last_body).unwrap_or(Value::Null);
    run.expect(
        "per-session download rate limit returns 429 rate_limited",
        statuses == [200, 200, 200, 200, 200, 429] && last_json["error"] == "rate_limited",
        format!("statuses={statuses:?} last={last_body}"),
    );
    setting(&setup, db, "visitor.messages_per_minute", json!(60)).await?;
    // Ended session cannot download.
    let _ = http(
        &addr,
        "POST",
        "/visitor/v1/session/end",
        &[
            ("Origin", PAGE),
            ("Content-Type", "text/plain;charset=UTF-8"),
        ],
        &json!({"token": limited_tok}).to_string(),
    )
    .await;
    let dl_ended = dl_post(Some(PAGE), &limited_tok, &limited_file).await;
    run.expect(
        "an ended session cannot download files",
        dl_ended.status == 403,
        format!("status={}", dl_ended.status),
    );

    println!("== files of several chunks, and the memory files in transit may hold");
    setting(&setup, db, "visitor.uploads_per_minute", json!(100)).await?;
    say(
        &mut ws,
        json!({"type": "message", "id": 4, "body": {"text": "x".repeat(40_000)}}),
    )
    .await;
    let wide = until(&mut ws, "error", 5).await;
    run.expect(
        "a text frame over 32 KiB is invalid, the socket stays open",
        wide.as_ref().is_some_and(|f| f["code"] == "invalid"),
        format!("{wide:?}"),
    );
    // Four chunks: three of 64 KiB and a short last one.
    let long: Vec<u8> = (0..)
        .flat_map(|line: u32| format!("line {line} of a long note\n").into_bytes())
        .take(200_000)
        .collect();
    let several = send_file(&mut ws, 11, "long-note.txt", &long).await;
    let stored: Option<i64> = db.get().await?
        .query_opt(
            "SELECT s.file_size FROM base_media_assets s JOIN base_media_attachments a ON a.media_asset_id = s.id WHERE a.subject_type = $1 AND s.original_filename = 'long-note.txt'",
            &[&SUBJECT_KIND],
        )
        .await?
        .and_then(|row| row.get(0));
    db.release();
    run.expect(
        "a 200,000-byte file sent as four chunks is acknowledged and stored whole",
        several.as_ref().is_some_and(|f| f["type"] == "ack") && stored == Some(200_000),
        format!("{several:?}; Media holds {stored:?} bytes"),
    );
    setting(&setup, db, "visitor.upload_buffer_bytes", json!(2_048)).await?;
    say(
        &mut ws,
        json!({"type": "upload", "id": 12, "name": "held.txt", "size": 1_500}),
    )
    .await;
    let held = until(&mut ws, "upload_ready", 5).await;
    chunk(&mut ws, 12, 0, &[b'h'; 1_000]).await;
    let mut second = socket(&addr, Some(PAGE)).await.expect("socket");
    hello(&mut second, &token, None).await;
    let _ = until(&mut second, "ready", 5).await;
    say(
        &mut second,
        json!({"type": "upload", "id": 13, "name": "waiting.txt", "size": 1_500}),
    )
    .await;
    let announced = until(&mut second, "upload_ready", 5).await;
    chunk(&mut second, 13, 0, &[b'w'; 1_500]).await;
    let over = until(&mut second, "error", 5).await;
    run.expect(
        "an announced file holds nothing; bytes beyond the server's in-transit budget are refused",
        held.is_some()
            && announced.is_some()
            && over
                .as_ref()
                .is_some_and(|f| f["id"] == 13 && f["code"] == "rate_limited"),
        format!("announced {announced:?}, then {over:?}"),
    );
    let waited = std::time::Instant::now();
    let stalled = until(&mut ws, "error", 40).await;
    run.expect(
        "a file with no chunk for 30 seconds is dropped",
        stalled
            .as_ref()
            .is_some_and(|f| f["id"] == 12 && f["code"] == "invalid")
            && waited.elapsed() >= Duration::from_secs(25),
        format!("{stalled:?} after {} s", waited.elapsed().as_secs()),
    );
    let freed = send_file(&mut second, 14, "waiting.txt", &[b'w'; 1_500]).await;
    run.expect(
        "the dropped file gave its bytes back: the refused one now goes through",
        freed.as_ref().is_some_and(|f| f["type"] == "ack"),
        format!("{freed:?}"),
    );
    drop(second);
    setting(
        &setup,
        db,
        "visitor.upload_buffer_bytes",
        json!(268_435_456u64),
    )
    .await?;
    // One sender may hold one file's size limit of the budget, whatever the
    // number of its sessions and sockets.
    setting(&setup, db, "visitor.upload_max_bytes", json!(2_048)).await?;
    let share_a = open(&addr, "front-desk", Some(PAGE)).await.json();
    let share_b = open(&addr, "front-desk", Some(PAGE)).await.json();
    let mut near = socket_from(&addr, Some(PAGE), Some("203.0.113.40"))
        .await
        .expect("socket");
    hello(
        &mut near,
        share_a["token"].as_str().unwrap_or_default(),
        None,
    )
    .await;
    let _ = until(&mut near, "ready", 5).await;
    say(
        &mut near,
        json!({"type": "upload", "id": 15, "name": "first.txt", "size": 1_500}),
    )
    .await;
    let _ = until(&mut near, "upload_ready", 5).await;
    chunk(&mut near, 15, 0, &[b'a'; 1_000]).await;
    let mut beside = socket_from(&addr, Some(PAGE), Some("203.0.113.40"))
        .await
        .expect("socket");
    hello(
        &mut beside,
        share_b["token"].as_str().unwrap_or_default(),
        None,
    )
    .await;
    let _ = until(&mut beside, "ready", 5).await;
    say(
        &mut beside,
        json!({"type": "upload", "id": 16, "name": "second.txt", "size": 1_500}),
    )
    .await;
    let _ = until(&mut beside, "upload_ready", 5).await;
    chunk(&mut beside, 16, 0, &[b'b'; 1_500]).await;
    let shared = until(&mut beside, "error", 5).await;
    let mut far = socket(&addr, Some(PAGE)).await.expect("socket");
    hello(
        &mut far,
        share_b["token"].as_str().unwrap_or_default(),
        None,
    )
    .await;
    let _ = until(&mut far, "ready", 5).await;
    let apart = send_file(&mut far, 17, "elsewhere.txt", &[b'c'; 1_500]).await;
    run.expect(
        "one sender's files in transit stop at one file's size limit; another sender's file goes through",
        shared
            .as_ref()
            .is_some_and(|f| f["id"] == 16 && f["code"] == "rate_limited")
            && apart.as_ref().is_some_and(|f| f["type"] == "ack"),
        format!("same sender {shared:?}; another sender {apart:?}"),
    );
    drop((near, beside, far));
    setting(&setup, db, "visitor.upload_max_bytes", json!(5_242_880)).await?;

    println!("== renewal, expiry, ending");
    let renewed = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": token}),
    )
    .await;
    run.expect(
        "renew from the right origin",
        renewed.status == 200 && renewed.json()["expires_in"].as_u64().is_some_and(|s| s > 0),
        renewed.body.clone(),
    );
    let foreign = post(
        &addr,
        "/visitor/v1/session/renew",
        Some("https://evil.example.test"),
        json!({"token": token}),
    )
    .await;
    run.expect(
        "the same token from another origin is refused",
        foreign.status == 403 && foreign.header("access-control-allow-origin").is_none(),
        foreign.body.clone(),
    );
    let forged = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": format!("vst_{}", "0".repeat(64))}),
    )
    .await;
    run.expect(
        "an unknown token is refused",
        forged.status == 403,
        forged.body.clone(),
    );
    let wrong_shape = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": "abc"}),
    )
    .await;
    run.expect(
        "a malformed token is refused without a lookup",
        wrong_shape.status == 403,
        wrong_shape.body.clone(),
    );
    let socket_before = socket(&addr, Some("https://evil.example.test")).await;
    let mut evil = socket_before.expect("upgrade");
    hello(&mut evil, &token, None).await;
    let evil_closed = until(&mut evil, "closed", 5).await;
    run.expect(
        "a socket from another origin with the right token is closed",
        evil_closed
            .as_ref()
            .is_some_and(|f| f["reason"] == "refused"),
        format!("{evil_closed:?}"),
    );
    let no_origin = socket(&addr, None).await;
    run.expect(
        "a socket with no Origin is refused at the upgrade",
        no_origin.is_err(),
        format!("{:?}", no_origin.as_ref().err()),
    );
    let silent = socket(&addr, Some(PAGE)).await.expect("upgrade");
    drop(silent);
    db.get().await?
        .execute("UPDATE visitor_sessions SET expires_at = now() - interval '1 second' WHERE token_digest = sha256(convert_to($1, 'UTF8'))", &[&token])
        .await?;
    db.release();
    say(
        &mut ws,
        json!({"type": "message", "id": 20, "body": {"text": "still there?"}}),
    )
    .await;
    let expired = until(&mut ws, "closed", 5).await;
    run.expect(
        "an expired session closes its open socket before acting",
        expired.as_ref().is_some_and(|f| f["reason"] == "ended"),
        format!("{expired:?}"),
    );
    let after = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": token}),
    )
    .await;
    run.expect(
        "an expired session cannot be renewed",
        after.status == 403,
        after.body.clone(),
    );

    println!("== revoking a session");
    let second = open(&addr, "front-desk", Some(PAGE)).await.json();
    let token2 = second["token"].as_str().unwrap_or_default().to_owned();
    let subject2 = conversations().last.lock().unwrap().clone();
    let third = open(&addr, "front-desk", Some(PAGE)).await.json();
    let token3 = third["token"].as_str().unwrap_or_default().to_owned();
    let mut live = socket(&addr, Some(PAGE)).await.expect("upgrade");
    hello(&mut live, &token2, None).await;
    run.expect(
        "a second visitor connects",
        until(&mut live, "ready", 5).await.is_some(),
        "ready",
    );
    let ended = visitors
        .revoke_subject(&**db.get().await?, &staff, CHANNEL, &subject2)
        .await?;
    db.release();
    let closed_by_staff = until(&mut live, "closed", 5).await;
    run.expect(
        "staff revoke one conversation: its open socket closes at once",
        ended == 1
            && closed_by_staff
                .as_ref()
                .is_some_and(|f| f["reason"] == "ended"),
        format!("ended {ended}, {closed_by_staff:?}"),
    );
    let renew_revoked = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": token2}),
    )
    .await;
    let mut reconnect = socket(&addr, Some(PAGE)).await.expect("upgrade");
    hello(&mut reconnect, &token2, None).await;
    let reconnect_closed = until(&mut reconnect, "closed", 5).await;
    run.expect(
        "a revoked session is refused on renew and on reconnect",
        renew_revoked.status == 403 && reconnect_closed.is_some_and(|f| f["reason"] == "refused"),
        renew_revoked.body.clone(),
    );
    let neighbour = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": token3}),
    )
    .await;
    run.expect(
        "another visitor's session is untouched",
        neighbour.status == 200,
        neighbour.body.clone(),
    );
    let ended_by_visitor = post(
        &addr,
        "/visitor/v1/session/end",
        Some(PAGE),
        json!({"token": token3}),
    )
    .await;
    let renew_ended = post(
        &addr,
        "/visitor/v1/session/renew",
        Some(PAGE),
        json!({"token": token3}),
    )
    .await;
    run.expect(
        "a visitor ends their own session",
        ended_by_visitor.status == 200 && renew_ended.status == 403,
        ended_by_visitor.body.clone(),
    );
    let origin_removed = {
        let fourth = open(&addr, "front-desk", Some(PAGE)).await.json();
        let token4 = fourth["token"].as_str().unwrap_or_default().to_owned();
        conversations()
            .sites
            .lock()
            .unwrap()
            .get_mut("front-desk")
            .unwrap()
            .1 = vec!["https://other.example.test".into()];
        let reply = post(
            &addr,
            "/visitor/v1/session/renew",
            Some(PAGE),
            json!({"token": token4}),
        )
        .await;
        conversations()
            .sites
            .lock()
            .unwrap()
            .get_mut("front-desk")
            .unwrap()
            .1 = vec![PAGE.into()];
        reply
    };
    run.expect(
        "removing an origin from the site stops its sessions at once",
        origin_removed.status == 403,
        origin_removed.body.clone(),
    );
    run.expect(
        "opening, renewing, ending and revoking are audited; no token or digest is",
        count(db, "SELECT count(*) FROM base_audit_actions WHERE event = 'visitor.session.opened'").await >= 4
            && count(db, "SELECT count(*) FROM base_audit_actions WHERE event = 'visitor.session.renewed'").await >= 1
            && count(db, "SELECT count(*) FROM base_audit_actions WHERE event = 'visitor.session.revoked'").await == 1
            && count(db, "SELECT count(*) FROM base_audit_actions WHERE event LIKE 'visitor.%' AND payload::text LIKE '%vst_%'").await == 0,
        "guest actions for the tenant",
    );

    println!("== another tenant's visitor");
    let refused = open(&addr, "other-desk", Some(PAGE)).await;
    run.expect(
        "tenant 1's public listener refuses tenant 2's site",
        refused.status == 403,
        refused.body,
    );
    let other = open(&other_addr, "other-desk", Some(PAGE)).await.json();
    let other_token = other["token"].as_str().unwrap_or_default().to_owned();
    let mut ows = socket(&other_addr, Some(PAGE)).await.expect("upgrade");
    hello(&mut ows, &other_token, None).await;
    let _ = until(&mut ows, "ready", 5).await;
    let items = until(&mut ows, "items", 5).await;
    let texts: Vec<String> = items
        .as_ref()
        .map(|f| {
            f["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|i| i["text"].to_string())
                .collect()
        })
        .unwrap_or_default();
    run.expect(
        "it sees only its own greeting, none of tenant 1's conversations",
        texts == vec!["\"Hello! How can we help?\"".to_string()],
        format!("{texts:?}"),
    );
    let tenant_one_before = conversations()
        .chats
        .lock()
        .unwrap()
        .get(&(1, subject.clone()))
        .map(|c| c.items.len())
        .unwrap_or(0);
    say(&mut ows, json!({"type": "message", "id": 1, "body": {"text": "hi", "subject": subject, "tenant": 1}})).await;
    let own = until(&mut ows, "ack", 5).await;
    let tenant_one_items = conversations()
        .chats
        .lock()
        .unwrap()
        .get(&(1, subject.clone()))
        .map(|c| c.items.len())
        .unwrap_or(0);
    let tenant_two_items: usize = conversations()
        .chats
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| k.0 == 2)
        .map(|(_, c)| c.items.len())
        .sum();
    run.expect(
        "a subject or tenant named in a frame is ignored: the message landed in its own conversation",
        own.is_some()
            && tenant_one_before > 0
            && tenant_one_items == tenant_one_before
            && tenant_two_items == 2,
        format!("tenant 1 conversation {tenant_one_before} items before and {tenant_one_items} after, tenant 2 {tenant_two_items}"),
    );
    let swapped = post(
        &addr,
        "/visitor/v1/sessions",
        Some(PAGE),
        json!({"channel": CHANNEL, "site": "front-desk"}),
    )
    .await;
    run.expect(
        "a site belongs to its own tenant",
        swapped.json()["session"].is_string(),
        "tenant 1 site opens a tenant 1 session",
    );

    println!("== rate limits");
    setting(&setup, db, "visitor.messages_per_minute", json!(5)).await?;
    // Budgets are counted by the clock's minute; the cases below need twelve
    // quiet seconds inside the one they filled.
    early_in_minute(35).await;
    let mut limited = None;
    let mut rate = socket(&addr, Some(PAGE)).await.expect("upgrade");
    let burst = open(&addr, "front-desk", Some(PAGE)).await.json();
    hello(&mut rate, burst["token"].as_str().unwrap_or_default(), None).await;
    let _ = until(&mut rate, "ready", 5).await;
    for n in 0..8 {
        say(&mut rate, json!({"type": "typing", "body": {"n": n}})).await;
        if let Some(frame) = until(&mut rate, "error", 1).await {
            limited = Some(frame);
            break;
        }
    }
    run.expect(
        "past the per-session budget a frame is refused without acting",
        limited
            .as_ref()
            .is_some_and(|f| f["code"] == "rate_limited"),
        format!("{limited:?}"),
    );
    say(
        &mut rate,
        json!({"type": "message", "id": 77, "body": {"text": "one too many"}}),
    )
    .await;
    let named = until(&mut rate, "error", 2).await;
    run.expect(
        "a message refused by the budget is named by its id, so the browser can give it back",
        named
            .as_ref()
            .is_some_and(|f| f["id"] == 77 && f["code"] == "rate_limited"),
        format!("{named:?}"),
    );
    // The session ends where this server is not told (another server's
    // revocation): the row changes and no revocation is announced here.
    db.get().await?
        .execute(
            "UPDATE visitor_sessions SET revoked_at = now(), revoked_reason = 'staff' WHERE token_digest = sha256(convert_to($1, 'UTF8'))",
            &[&burst["token"].as_str().unwrap_or_default()],
        )
        .await?;
    db.release();
    tokio::time::sleep(Duration::from_secs(12)).await;
    say(&mut rate, json!({"type": "typing", "body": {"n": 99}})).await;
    let unread = next(&mut rate, 3).await;
    run.expect(
        "a frame over the budget is refused before the session is read, and an idle socket is not rechecked every 10 seconds",
        unread
            .as_ref()
            .is_some_and(|f| f["type"] == "error" && f["code"] == "rate_limited"),
        format!("12 s after the session ended elsewhere: {unread:?}"),
    );
    chunk(&mut rate, 1, 0, b"x").await;
    let proved = until(&mut rate, "closed", 5).await;
    run.expect(
        "a frame inside its budget still proves the session before it acts",
        proved.as_ref().is_some_and(|f| f["reason"] == "ended"),
        format!("{proved:?}"),
    );
    setting(&setup, db, "visitor.messages_per_minute", json!(60)).await?;
    setting(
        &setup,
        db,
        "visitor.sessions_per_sender_per_minute",
        json!(2),
    )
    .await?;
    let before = count(db, "SELECT count(*) FROM visitor_sessions").await;
    let mut statuses = Vec::new();
    for _ in 0..4 {
        statuses.push(open(&addr, "front-desk", Some(PAGE)).await.status);
    }
    let after_count = count(db, "SELECT count(*) FROM visitor_sessions").await;
    run.expect(
        "new sessions per sender are limited; the refused ones stored nothing",
        statuses.contains(&429) && after_count - before <= 2,
        format!("{statuses:?}, {} stored", after_count - before),
    );
    setting(
        &setup,
        db,
        "visitor.sessions_per_sender_per_minute",
        json!(10_000),
    )
    .await?;
    setting(&setup, db, "visitor.sockets_per_session", json!(1)).await?;
    let single = open(&addr, "front-desk", Some(PAGE)).await.json();
    let single_token = single["token"].as_str().unwrap_or_default().to_owned();
    let mut first = socket(&addr, Some(PAGE)).await.expect("upgrade");
    hello(&mut first, &single_token, None).await;
    let _ = until(&mut first, "ready", 5).await;
    let mut second_socket = socket(&addr, Some(PAGE)).await.expect("upgrade");
    hello(&mut second_socket, &single_token, None).await;
    let over = until(&mut second_socket, "closed", 5).await;
    run.expect(
        "a session's second socket is refused at the per-session limit",
        over.is_some_and(|f| f["reason"] == "rate_limited"),
        "closed rate_limited",
    );
    setting(&setup, db, "visitor.sockets_per_session", json!(3)).await?;

    println!("== open sockets per sender");
    // Sockets that never say hello hold their place for the hello wait, as a
    // script holding places would.
    setting(&setup, db, "visitor.sockets_per_sender", json!(2)).await?;
    let mut held = Vec::new();
    for sender in ["2001:db8:1::1", "2001:db8:1::2"] {
        held.push(socket_from(&addr, Some(PAGE), Some(sender)).await);
    }
    let third = socket_from(&addr, Some(PAGE), Some("2001:db8:1::ffff")).await;
    run.expect(
        "a sender's open sockets stop at the per-sender limit, counted over its IPv6 /64",
        held.iter().all(std::result::Result::is_ok)
            && third.as_ref().is_err_and(|error| error.contains("429")),
        format!(
            "{} held, third: {}",
            held.iter().filter(|s| s.is_ok()).count(),
            third.as_ref().err().map_or("opened", String::as_str)
        ),
    );
    let elsewhere = socket_from(&addr, Some(PAGE), Some("2001:db8:2::1")).await;
    run.expect(
        "another network still opens a socket",
        elsewhere.is_ok(),
        elsewhere.as_ref().err().map_or("opened", String::as_str),
    );
    if let Some(Ok(mut closing)) = held.pop() {
        let _ = closing.close(None).await;
    }
    let mut again = Err("not tried".to_owned());
    for _ in 0..30 {
        again = socket_from(&addr, Some(PAGE), Some("2001:db8:1::3")).await;
        if again.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    run.expect(
        "a closed socket gives its place back to its sender",
        again.is_ok(),
        again.as_ref().err().map_or("opened", String::as_str),
    );
    drop((held, elsewhere, again));
    setting(&setup, db, "visitor.sockets_per_sender", json!(20)).await?;

    println!("== open sockets per site");
    for site in ["side-desk", "back-desk"] {
        conversations()
            .sites
            .lock()
            .unwrap()
            .insert(site.into(), (1, vec![PAGE.into()]));
    }
    setting(&setup, db, "visitor.sockets_per_site", json!(1)).await?;
    let mut greeted = Vec::new();
    for site in ["side-desk", "side-desk", "back-desk"] {
        let session = open(&addr, site, Some(PAGE)).await.json();
        let mut ws = socket(&addr, Some(PAGE)).await.expect("upgrade");
        hello(&mut ws, session["token"].as_str().unwrap_or_default(), None).await;
        let answer = next(&mut ws, 5).await;
        greeted.push((ws, session, answer));
    }
    let answers: Vec<String> = greeted
        .iter()
        .map(|(_, _, answer)| {
            answer.as_ref().map_or("nothing".into(), |f| {
                format!("{} {}", f["type"], f["reason"])
            })
        })
        .collect();
    run.expect(
        "a site's open sockets stop at the per-site limit; another site still opens one",
        greeted[0].2.as_ref().is_some_and(|f| f["type"] == "ready")
            && greeted[1]
                .2
                .as_ref()
                .is_some_and(|f| f["type"] == "closed" && f["reason"] == "rate_limited")
            && greeted[2].2.as_ref().is_some_and(|f| f["type"] == "ready"),
        format!("side-desk, side-desk, back-desk: {answers:?}"),
    );
    let waiting_token = greeted[1].1["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let (mut leaving, _, _) = greeted.remove(0);
    let _ = leaving.close(None).await;
    let mut place = None;
    for _ in 0..30 {
        let mut ws = socket(&addr, Some(PAGE)).await.expect("upgrade");
        hello(&mut ws, &waiting_token, None).await;
        place = next(&mut ws, 5).await;
        if place.as_ref().is_some_and(|f| f["type"] == "ready") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    run.expect(
        "a closed socket gives its place back to its site",
        place.as_ref().is_some_and(|f| f["type"] == "ready"),
        format!("{place:?}"),
    );
    drop(greeted);
    setting(&setup, db, "visitor.sockets_per_site", json!(500)).await?;

    println!("== senders behind a proxy on another machine");
    setting(
        &setup,
        db,
        "visitor.sessions_per_sender_per_minute",
        json!(2),
    )
    .await?;
    // Every case below reads budgets filled earlier in the same minute.
    early_in_minute(45).await;
    let unlisted = open_through(&addr, "10.9.0.5", "203.0.113.1").await;
    let unlisted_other = open_through(&addr, "10.9.0.5", "203.0.113.2").await;
    run.expect(
        "a proxy the operator has not listed is the sender: everyone behind it shares its budget",
        unlisted == [200, 200, 429] && unlisted_other == [429, 429, 429],
        format!("first client {unlisted:?}, second client {unlisted_other:?}"),
    );
    let everyone = setting(&setup, db, "session.trusted_proxies", json!("0.0.0.0/0")).await;
    let nonsense = setting(
        &setup,
        db,
        "session.trusted_proxies",
        json!("the load balancer"),
    )
    .await;
    run.expect(
        "the setting refuses a list that trusts every address, or is not addresses",
        everyone.is_err() && nonsense.is_err(),
        format!("0.0.0.0/0: {everyone:?}; words: {nonsense:?}"),
    );
    setting(
        &setup,
        db,
        "session.trusted_proxies",
        json!("10.9.0.0/24, fd00:9::1"),
    )
    .await?;
    let listed = open_through(&addr, "10.9.0.5", "203.0.113.11").await;
    let listed_other = open_through(&addr, "10.9.0.5", "203.0.113.12").await;
    let listed_v6 = open_through(&addr, "fd00:9::1", "203.0.113.13").await;
    run.expect(
        "once the proxy is listed, each client behind it has its own budget",
        listed == [200, 200, 429]
            && listed_other == [200, 200, 429]
            && listed_v6 == [200, 200, 429],
        format!("clients {listed:?}, {listed_other:?}, through the IPv6 proxy {listed_v6:?}"),
    );
    let pretender = open_through(&addr, "198.51.100.9", "203.0.113.21").await;
    let pretender_again = open_through(&addr, "198.51.100.9", "203.0.113.22").await;
    run.expect(
        "an address that is not listed is never believed about who the client is",
        pretender == [200, 200, 429] && pretender_again == [429, 429, 429],
        format!("naming one client {pretender:?}, naming another {pretender_again:?}"),
    );
    let appended = open_through(&addr, "10.9.0.5", "203.0.113.31, 203.0.113.30").await;
    let appended_again = open_through(&addr, "10.9.0.5", "203.0.113.32, 203.0.113.30").await;
    run.expect(
        "the client is the address the proxy appended, not one the client wrote before it",
        appended == [200, 200, 429] && appended_again == [429, 429, 429],
        format!("{appended:?}, then with another made-up first hop {appended_again:?}"),
    );
    setting(&setup, db, "session.trusted_proxies", json!("")).await?;
    let unlisted_again = open_through(&addr, "10.9.0.5", "203.0.113.41").await;
    run.expect(
        "emptying the list applies at once: the proxy is the sender again",
        unlisted_again == [429, 429, 429],
        format!("{unlisted_again:?}"),
    );
    setting(
        &setup,
        db,
        "visitor.sessions_per_sender_per_minute",
        json!(10_000),
    )
    .await?;

    println!("== a visitor token against every staff route");
    let t = token.as_str();
    let bearer = format!("Bearer {t}");
    let cookie_staff = format!("__Host-bilibi_session={t}");
    let thirty_two = format!("__Host-bilibi_session={}", &t[4..36]);
    let cookie_portal = format!("__Host-bilibi_customer={t}");
    let cases: Vec<StaffCase> = vec![
        (
            "staff page, token as the session cookie",
            "/companies",
            vec![("Cookie", cookie_staff.as_str()), ("Accept", "text/html")],
        ),
        (
            "staff page, first 32 characters as the cookie",
            "/companies",
            vec![("Cookie", thirty_two.as_str()), ("Accept", "text/html")],
        ),
        (
            "staff settings, bearer",
            "/settings/sessions",
            vec![("Authorization", bearer.as_str()), ("Accept", "text/html")],
        ),
        (
            "operator page, token as cookie",
            "/system/sessions",
            vec![("Cookie", cookie_staff.as_str()), ("Accept", "text/html")],
        ),
        (
            "portal page, token as the portal cookie",
            "/portal",
            vec![("Cookie", cookie_portal.as_str()), ("Accept", "text/html")],
        ),
        (
            "agent API, bearer",
            "/api/v1/search?q=company",
            vec![("Authorization", bearer.as_str())],
        ),
    ];
    for (label, path, headers) in cases {
        let target = if path == "/portal" {
            &addr
        } else {
            &staff_addr
        };
        let reply = http(target, "GET", path, &headers, "").await;
        let location = reply.header("location").unwrap_or("").to_owned();
        run.expect(
            label,
            matches!(reply.status, 301..=303 | 401 | 403) && !reply.body.contains("Companies"),
            format!("GET {path} -> {} {location}", reply.status),
        );
    }
    let mcp = http(
        &staff_addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search","arguments":{"q":"company"}}}"#,
    )
    .await;
    run.expect(
        "MCP, bearer",
        mcp.status == 401,
        format!("POST /mcp -> {}", mcp.status),
    );
    let sign_out = http(
        &staff_addr,
        "POST",
        "/logout",
        &[
            ("Cookie", cookie_staff.as_str()),
            ("Origin", staff_host.as_str()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "csrf=x",
    )
    .await;
    run.expect(
        "sign-out, token as cookie",
        matches!(sign_out.status, 401 | 403),
        format!("POST /logout -> {}", sign_out.status),
    );
    for path in ["/live", "/portal/live"] {
        let (target, origin) = if path == "/live" {
            (&staff_addr, &staff_host)
        } else {
            (&addr, &host)
        };
        let mut request = format!("ws://{target}{path}")
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert("Host", host_of(target).parse().expect("host"));
        request
            .headers_mut()
            .insert("Origin", origin.parse().expect("origin"));
        request.headers_mut().insert(
            "Cookie",
            format!("__Host-bilibi_session={t}; __Host-bilibi_customer={t}")
                .parse()
                .expect("cookie"),
        );
        let upgraded = tokio_tungstenite::connect_async(request).await;
        run.expect(
            &format!("live socket {path}, token as both cookies"),
            upgraded.is_err(),
            format!("{:?}", upgraded.as_ref().err().map(|e| e.to_string())),
        );
    }
    let visitor_route_with_cookie = http(
        &addr,
        "GET",
        "/visitor/v1/live",
        &[(
            "Cookie",
            "__Host-bilibi_session=00000000000000000000000000000000",
        )],
        "",
    )
    .await;
    run.expect(
        "the visitor socket takes no cookie: a staff cookie opens nothing there",
        visitor_route_with_cookie.status == 403 || visitor_route_with_cookie.status == 400,
        format!("{}", visitor_route_with_cookie.status),
    );
    run.expect(
        "no staff session row was created or touched by any of it",
        count(db, "SELECT count(*) FROM sessions WHERE user_id IS NOT NULL AND last_activity > now() - interval '5 minutes'").await == 0,
        "sessions untouched",
    );

    let _ = stop.send(true);
    let _ = running.await;
    println!();
    if run.failures == 0 {
        println!("every case behaved as documented");
        Ok(())
    } else {
        println!("{} case(s) failed", run.failures);
        Err(Error::Internal)
    }
}
fn opened_refusal() -> String {
    json!({"error": "refused"}).to_string()
}
/// One file over the socket: the announcement, the chunks, the answer.
async fn send_file(ws: &mut Socket, id: u32, name: &str, bytes: &[u8]) -> Option<Value> {
    say(
        ws,
        json!({"type": "upload", "id": id, "name": name, "size": bytes.len()}),
    )
    .await;
    loop {
        let frame = next(ws, 30).await;
        match frame {
            Some(frame) if frame["type"] == "upload_ready" => break,
            Some(frame) => eprintln!("  (while waiting for upload_ready: {frame})"),
            None => {
                eprintln!("  (no upload_ready for {name})");
                return None;
            }
        }
    }
    let mut offset = 0usize;
    for chunk in bytes.chunks(64 * 1024) {
        let mut frame = id.to_be_bytes().to_vec();
        frame.extend_from_slice(&(offset as u32).to_be_bytes());
        frame.extend_from_slice(chunk);
        ws.send(Message::Binary(frame.into())).await.ok()?;
        offset += chunk.len();
    }
    loop {
        let frame = next(ws, 30).await?;
        if frame["type"] == "ack" || frame["type"] == "error" {
            return Some(frame);
        }
    }
}
