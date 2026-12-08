//! Durable delivery proof of `core/document.linked` (`base/events`), on a
//! disposable migrated, fixture-holding, seeded database.
//!
//! `BILIBI_DOCUMENT_EVENTS=disposable BILIBI_DOCUMENT_EVENTS_ROOT=/an/empty/folder
//! DATABASE_URL=… cargo run -p bilibi-document --example linked-event-walkthrough --locked`
use bilibi_authz::grants::Grants;
use bilibi_database::Db;
use bilibi_document::{Documents, Draft, MergeSource, Reference, Source, Upload, LINKED, SERVICE};
use bilibi_events::{
    Event, On, Subscribe, Subscriber, SubscriberFuture, DELIVER, PRINCIPAL, SUBSCRIBERS,
};
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SUBSCRIBER: &str = "base/authz_agent.document_linked_walkthrough";
static DELIVERED: std::sync::OnceLock<Mutex<Vec<Event>>> = std::sync::OnceLock::new();

fn delivered() -> &'static Mutex<Vec<Event>> {
    DELIVERED.get_or_init(|| Mutex::new(Vec::new()))
}

struct LinkedCollector;
impl Subscribe for LinkedCollector {
    fn handle<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
        _scope: &'a bilibi_authz::SystemScope,
        event: &'a Event,
    ) -> SubscriberFuture<'a> {
        Box::pin(async move {
            delivered()
                .lock()
                .expect("collector lock")
                .push(event.clone());
            Ok(Vec::new())
        })
    }
}
inventory::submit! { Contribution::new(SUBSCRIBERS, SUBSCRIBER, Provenance { module: "base/authz_agent", source: file!(), line: line!() }, &Subscriber {
    events: &[On { event: LINKED, versions: &[1] }],
    handler: &LinkedCollector,
}) }

struct Clean;
impl Scanner for Clean {
    fn name(&self) -> &str {
        "linked-event-walkthrough"
    }
    fn version(&self) -> String {
        "1.0 (example)".into()
    }
    fn scan<'a>(
        &'a self,
        _file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async { Verdict::Clean })
    }
}

macro_rules! write {
    ($db:expr, $app:expr, $scope:expr, $event:expr, |$tx:ident| $body:expr) => {{
        let client = $db.get_mut().await?;
        let mut $tx = $app
            .mutations
            .begin(client, $scope.mutation_context($event))
            .await?;
        let out = $body;
        $tx.commit().await?;
        out
    }};
}

async fn wait_for_delivered(db: &Db, tenant: i64, expected: usize) -> Result<Vec<Event>> {
    for _ in 0..150 {
        let pending: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM base_events_deliveries d JOIN base_events e ON e.id = d.event_id WHERE e.tenant_id = $1 AND d.subscriber = $2 AND d.delivered_at IS NULL",
                &[&tenant, &SUBSCRIBER],
            )
            .await?
            .get(0);
        let items = delivered().lock().expect("collector lock").clone();
        if pending == 0 && items.len() >= expected {
            return Ok(items);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let items = delivered().lock().expect("collector lock").clone();
    Err(format!(
        "timed out waiting for {expected} delivered event(s); received {}",
        items.len()
    )
    .into())
}

async fn event_count(db: &Db, tenant: i64) -> Result<i64> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_events WHERE tenant_id = $1 AND name = $2",
            &[&tenant, &LINKED],
        )
        .await?
        .get(0))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DOCUMENT_EVENTS").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_DOCUMENT_EVENTS=disposable and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let root = std::path::PathBuf::from(std::env::var("BILIBI_DOCUMENT_EVENTS_ROOT")?);
    bilibi_walkthrough_fixture::install(db).await?;
    db.get().await?.batch_execute(
        "WITH p AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 1,'linked_events_admin','Linked Events Admin','human' WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='admin@example.test' AND u.person_id IS NOT NULL) RETURNING id),
              u AS (UPDATE users SET person_id=p.id FROM p, user_identities i WHERE users.identity_id=i.id AND users.tenant_id=1 AND i.email='admin@example.test' RETURNING users.person_id)
         INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM u ON CONFLICT DO NOTHING",
    ).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35564")?;
    for (key, folder) in [
        ("artifacts.storage_root", "artifacts"),
        ("media.disks", "media"),
    ] {
        let path = root.join(folder);
        std::fs::DirBuilder::new().recursive(true).create(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let value = if key == "media.disks" {
            json!({"local": path})
        } else {
            json!(path)
        };
        db.get().await?.execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,0,'global',0,$2,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value = excluded.value",
            &[&key, &value],
        ).await?;
    }
    app.services
        .get::<Media>("base/media.store")?
        .bind_scanner(Arc::new(Clean))?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope: Scope = app.security.guard(db, &login.token).await?;
    grants
        .set_system(db, &scope, PRINCIPAL, DELIVER, Some(true))
        .await?;

    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(100),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    let documents = app.services.get::<Documents>(SERVICE)?;
    let person_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM persons WHERE tenant_id = $1 ORDER BY id LIMIT 1",
            &[&scope.tenant()],
        )
        .await?
        .get(0);
    let person = Reference::new("person", person_id.to_string());
    let company_1 = Reference::new("company", "1");
    let company_2 = Reference::new("company", "2");

    // 1. Attach a private file to a person: publishes one core/document.linked
    // event with opaque references only.
    let stored = documents
        .store_file(
            db,
            &scope,
            Upload {
                bytes: b"%PDF-1.4\nsensitive\n",
                file_name: "Sensitive Payroll 2026.pdf",
            },
        )
        .await?;
    let attached_id = write!(db, app, scope, "core.document.attach", |tx| documents
        .attach(
            &mut tx,
            &scope,
            &person,
            &stored.artifact_id,
            Some("Ada Private Passport"),
            None,
        )
        .await?);
    let events = wait_for_delivered(db, scope.tenant(), 1).await?;
    let link_id = documents.links(db, &scope, attached_id).await?[0].id;
    let ev1 = &events[0];
    let payload_text = ev1.payload.to_string();
    if ev1.name != LINKED
        || ev1.version != 1
        || ev1.subject != format!("core.document.document:{attached_id}")
        || ev1.key != format!("link:{link_id}")
        || ev1.payload["tenant_id"] != json!(scope.tenant())
        || ev1.payload["document_id"] != json!(attached_id)
        || ev1.payload["link_id"] != json!(link_id)
        || ev1.payload["related"] != json!({"kind": "person", "id": person.id})
        || ev1.payload["actor_id"] != json!(scope.user())
        || ev1.payload["reason"] != json!("attached")
        || ev1.payload["occurred_at"]
            .as_str()
            .is_none_or(str::is_empty)
    {
        return Err(format!("unexpected attach event: {ev1:?}").into());
    }
    for forbidden in ["Sensitive", "Payroll", "Ada", "Passport", ".pdf"] {
        if payload_text.contains(forbidden) {
            return Err(format!("event payload leaked '{forbidden}': {payload_text}").into());
        }
    }
    println!("ok   attach->person delivered {ev1:?}");

    // 2. Re-attaching the same artifact + same person is idempotent (no duplicate event).
    let attached_again = write!(db, app, scope, "core.document.attach", |tx| documents
        .attach(&mut tx, &scope, &person, &stored.artifact_id, None, None)
        .await?);
    if attached_again != attached_id || event_count(db, scope.tenant()).await? != 1 {
        return Err("idempotent attach recorded duplicate event".into());
    }
    println!("ok   idempotent attach recorded no duplicate");

    // 3. Attaching the same artifact to a company records one new link event.
    let attached_company = write!(db, app, scope, "core.document.attach", |tx| documents
        .attach(&mut tx, &scope, &company_1, &stored.artifact_id, None, None,)
        .await?);
    if attached_company != attached_id {
        return Err("re-attach created a second document".into());
    }
    let events = wait_for_delivered(db, scope.tenant(), 2).await?;
    if events.len() != 2
        || events[1].payload["related"] != json!({"kind": "company", "id": "1"})
        || events[1].payload["reason"] != json!("attached")
    {
        return Err(format!("unexpected attach->company event: {:?}", events.last()).into());
    }
    println!("ok   attach->company delivered {:?}", events[1].payload);

    // 4. Create with related records (person + company) delivers 2 created events without text.
    let created = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                name: Some("Confidential NDA".into()),
                source: Source::External,
                external_url: Some("https://example.test/secret-contract.pdf".into()),
                related: vec![person.clone(), company_2.clone()],
                ..Draft::default()
            },
        )
        .await?);
    let events = wait_for_delivered(db, scope.tenant(), 4).await?;
    if events.len() != 4
        || events[2].payload["document_id"] != json!(created.id)
        || events[2].payload["reason"] != json!("created")
        || events[3].payload["document_id"] != json!(created.id)
        || events[3].payload["reason"] != json!("created")
    {
        return Err(format!("unexpected create events: {events:?}").into());
    }
    for ev in &events[2..4] {
        let text = ev.payload.to_string();
        for forbidden in ["Confidential", "NDA", "secret-contract"] {
            if text.contains(forbidden) {
                return Err(format!("create event leaked '{forbidden}': {text}").into());
            }
        }
    }
    println!("ok   create delivered 2 events without document name or URL");

    // 5. Documents::link delivers on new link and is idempotent on existing link.
    write!(db, app, scope, "core.document.link", |tx| documents
        .link(&mut tx, &scope, created.id, &company_1)
        .await?);
    let events = wait_for_delivered(db, scope.tenant(), 5).await?;
    if events.len() != 5
        || events[4].payload["document_id"] != json!(created.id)
        || events[4].payload["related"] != json!({"kind": "company", "id": "1"})
        || events[4].payload["reason"] != json!("linked")
    {
        return Err(format!("unexpected link event: {:?}", events.last()).into());
    }
    write!(db, app, scope, "core.document.link", |tx| documents
        .link(&mut tx, &scope, created.id, &company_1)
        .await?);
    if event_count(db, scope.tenant()).await? != 5 {
        return Err("idempotent link recorded duplicate event".into());
    }
    println!("ok   link delivered 1 event and repeated link recorded none");

    // 6. Merge moves missing link from source to survivor and records merged event.
    let survivor = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                name: Some("Merge survivor".into()),
                source: Source::External,
                external_url: Some("https://example.test/survivor".into()),
                related: vec![company_1.clone()],
                ..Draft::default()
            },
        )
        .await?);
    let source = write!(db, app, scope, "core.document.create", |tx| documents
        .create(
            &mut tx,
            &scope,
            &Draft {
                name: Some("Merge source".into()),
                source: Source::External,
                external_url: Some("https://example.test/source".into()),
                related: vec![company_1.clone(), person.clone()],
                ..Draft::default()
            },
        )
        .await?);
    let _ = wait_for_delivered(db, scope.tenant(), 8).await?;
    write!(db, app, scope, "core.document.merge", |tx| documents
        .merge(
            &mut tx,
            &scope,
            MergeSource {
                id: survivor.id,
                version: survivor.version,
            },
            &[MergeSource {
                id: source.id,
                version: source.version,
            }],
        )
        .await?);
    let events = wait_for_delivered(db, scope.tenant(), 9).await?;
    let merged_ev = &events[8];
    if events.len() != 9
        || merged_ev.payload["document_id"] != json!(survivor.id)
        || merged_ev.payload["related"] != json!({"kind": "person", "id": person.id})
        || merged_ev.payload["reason"] != json!("merged")
    {
        return Err(format!("unexpected merge event: {merged_ev:?}").into());
    }
    for event in &events {
        match event.payload["related"]["kind"].as_str() {
            Some("person") if event.payload.get("person_id") == Some(&json!(person.id)) => {}
            Some("company") if event.payload.get("person_id").is_none() => {}
            _ => return Err(format!("unexpected person association: {:?}", event.payload).into()),
        }
    }
    println!("ok   merge moved missing link and delivered merged event");

    // 7. Rolled-back transaction commits neither the link nor the event.
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, scope.mutation_context("core.document.link"))
            .await?;
        documents
            .link(&mut tx, &scope, survivor.id, &company_2)
            .await?;
        drop(tx);
    }
    db.release();
    tokio::time::sleep(Duration::from_millis(300)).await;
    if event_count(db, scope.tenant()).await? != 9
        || delivered().lock().expect("collector lock").len() != 9
    {
        return Err("rolled-back transaction leaked an event".into());
    }
    println!("ok   rolled-back link emitted no event");

    let _ = stop.send(true);
    let _ = worker.await;
    println!("\ncore/document.linked walkthrough passed (9 events delivered, 0 leaks)");
    Ok(())
}
