//! Walkthrough of notification channels (`base/notifications`, `Channel`)
//! against a migrated and seeded disposable database.
//!
//! A stand-in messaging Extension is linked only into this example. It does
//! what a WhatsApp or Telegram one would: the person connects their account to
//! it first, its access token is an encrypted tenant setting it offers to the
//! delivery principal, and it calls the service over HTTP through Integration.
//! A small local server plays the service.
//!
//! ```sh
//! BILIBI_ENV=development BILIBI_NOTIFICATION_CHANNELS_DEMO=disposable DATABASE_URL=... APP_ORIGIN=... BILIBI_SETTINGS_KEY=... \
//!   BILIBI_MAIL_DIR=/private/folder \
//!   cargo run -p bilibi-user --example notification-channels-walkthrough --locked
//! ```
use axum::{extract::State, http::HeaderMap, http::StatusCode, routing::post, Json, Router};
use bilibi_agent_api::page::{Call as Submission, PageContracts};
use bilibi_authz::{
    CapabilityDefinition, OfferedCapabilities, VocabularyContribution, OFFERED_CAPABILITIES,
    VOCABULARY,
};
use bilibi_base::queue::{Config, Executor};
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_integration::{Call, Integration, Origin, Outgoing};
use bilibi_module_registry::{Contribution, Module, Provenance, Service};
use bilibi_notifications::{
    Alert, Channel, Delivery, DeliveryFuture, EmailWriter, Letter, LetterFuture, Notice,
    NotificationBoundary, Reach, ReachFuture, Recipient, EMAIL,
};
use bilibi_settings::{Definition, ScopeKind, Settings, Target, ValueType, DEFINITIONS};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

// ---- The stand-in Extension --------------------------------------------------

const MODULE: &str = "extensions/messenger_specimen";
const CHANNEL: &str = "messenger";
const SEND: &str = "walkthrough.messenger.deliver";
const TOKEN: &str = "walkthrough.messenger.token";
const ADDRESS: &str = "walkthrough.messenger.address";
const CONNECT: &str = "/settings/messenger";
const PROVENANCE: Provenance = Provenance {
    module: MODULE,
    source: file!(),
    line: line!(),
};

struct Messenger {
    settings: Arc<Settings>,
    integration: Arc<Integration>,
    /// Who connected which account; a real Extension keeps a table.
    accounts: Mutex<HashMap<(i64, i64), String>>,
}
impl Messenger {
    fn account(&self, recipient: Recipient<'_>) -> Option<String> {
        self.accounts
            .lock()
            .ok()?
            .get(&(recipient.tenant(), recipient.user()))
            .cloned()
    }
    async fn try_send(
        &self,
        db: &mut Db,
        recipient: Recipient<'_>,
        alert: &Alert,
    ) -> Result<Delivery, Error> {
        let Some(account) = self.account(recipient) else {
            return Ok(Delivery::Refused("not_connected"));
        };
        let client = db.get().await?;
        // The delivery principal may read this encrypted setting because the
        // Extension offers it the capability the definition names.
        let token = self
            .settings
            .get(&**client, recipient.scope(), Target::Tenant, TOKEN)
            .await?;
        let address = self
            .settings
            .get(&**client, recipient.scope(), Target::Tenant, ADDRESS)
            .await?;
        let (Some(token), Some(address)) = (token.value.as_str(), address.value.as_str()) else {
            return Ok(Delivery::Refused("not_set_up"));
        };
        db.release();
        let request = Outgoing::post(address)
            .header("Authorization", format!("Bearer {token}"))
            .json(json!({"to": account, "text": format!("{}\n{}", alert.title, alert.link), "id": alert.key}))
            .timeout(Duration::from_secs(10));
        let call = Call {
            system: MODULE.into(),
            operation: "message.send".into(),
            correlation_id: Some(alert.key.clone()),
            ..Call::default()
        };
        Ok(
            match self
                .integration
                .send(Origin::User(recipient.scope()), &call, request)
                .await
            {
                Ok(reply) if (200..300).contains(&reply.status) => Delivery::Delivered,
                Ok(reply) if reply.status == 429 || reply.status >= 500 => {
                    Delivery::Retry("service_busy")
                }
                Ok(_) => Delivery::Refused("service_refused"),
                Err(_) => Delivery::Retry("service_unreachable"),
            },
        )
    }
}
impl Channel for Messenger {
    fn key(&self) -> &str {
        CHANNEL
    }
    fn label(&self) -> &str {
        "Messenger"
    }
    fn reach<'a>(
        &'a self,
        _client: &'a tokio_postgres::Client,
        recipient: Recipient<'a>,
    ) -> ReachFuture<'a> {
        Box::pin(async move {
            Ok(match self.account(recipient) {
                Some(address) => Reach::Ready { address },
                None => Reach::SetUp {
                    label: "Connect Messenger".into(),
                    url: CONNECT.into(),
                },
            })
        })
    }
    fn send<'a>(
        &'a self,
        db: &'a mut Db,
        recipient: Recipient<'a>,
        alert: &'a Alert,
    ) -> DeliveryFuture<'a> {
        Box::pin(async move {
            self.try_send(db, recipient, alert)
                .await
                .unwrap_or_else(|error| {
                    println!("   messenger could not read its settings: {error}");
                    Delivery::Retry("settings_not_read")
                })
        })
    }
}

/// The Extension's own email, written when its job runs. Record 1 is still
/// open; any other has been dealt with.
struct OwnMail;
const OWN_MAIL: &str = "specimen_own";
impl EmailWriter for OwnMail {
    fn write<'a>(
        &'a self,
        _db: &'a mut Db,
        _recipient: Recipient<'a>,
        _kind: &'a str,
        record: i64,
    ) -> LetterFuture<'a> {
        Box::pin(async move {
            Ok((record == 1).then(|| Letter {
                subject: "The owner's own email".into(),
                body: "Worded by its owner.\n".into(),
                link: None,
            }))
        })
    }
}

inventory::submit! { Module {
    id: MODULE, layer: bilibi_module_registry::Layer::Extensions,
    dependencies: &["base/authz", "base/database", "base/integration", "base/notifications", "base/settings", "base/tenancy", "core/user"],
    migrations: &[],
    services: &[Service { id: "extensions/messenger_specimen.channel", factory: |services| {
        let channel = Arc::new(Messenger {
            settings: services.get("base/settings.store")?,
            integration: services.get(bilibi_integration::SERVICE)?,
            accounts: Mutex::default(),
        });
        let notices = services.get::<NotificationBoundary>("base/notifications.sink")?;
        notices.register_channel(channel.clone())?;
        notices.register_email(OWN_MAIL, Arc::new(OwnMail))?;
        Ok(channel)
    } }],
} }
inventory::submit! { Contribution::new(VOCABULARY, "messenger-specimen", PROVENANCE, &VocabularyContribution {
    domains: &["walkthrough"], verbs: &["deliver"], capabilities: &[CapabilityDefinition::tenant(SEND)], roles: &[], system_principals: &[],
}) }
inventory::submit! { Contribution::new(OFFERED_CAPABILITIES, "messenger-specimen", PROVENANCE, &OfferedCapabilities {
    principal: bilibi_user::NOTIFICATION_DELIVERY, capabilities: &[SEND],
}) }
const fn setting(encrypted: bool) -> Definition {
    Definition {
        value_type: ValueType::String,
        scopes: &[ScopeKind::Tenant],
        default: || Value::Null,
        nullable: true,
        encrypted,
        minimum: None,
        maximum: None,
        validator: None,
        editor: None,
    }
}
inventory::submit! { Contribution::new(DEFINITIONS, TOKEN, PROVENANCE, &setting(true).principal_read(SEND)) }
inventory::submit! { Contribution::new(DEFINITIONS, ADDRESS, PROVENANCE, &bilibi_settings::Setting::Definition(setting(false))) }

// ---- The stand-in service ----------------------------------------------------

#[derive(Default)]
struct Received {
    /// The statuses the next calls answer with; none left answers 200.
    answers: Vec<StatusCode>,
    calls: Vec<Value>,
}
async fn receive(
    State(received): State<Arc<Mutex<Received>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> StatusCode {
    let mut received = received.lock().expect("received");
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer walkthrough-only")
    {
        return StatusCode::UNAUTHORIZED;
    }
    received.calls.push(body);
    if received.answers.is_empty() {
        StatusCode::OK
    } else {
        received.answers.remove(0)
    }
}

// ---- The walkthrough ---------------------------------------------------------

fn check(what: &str, holds: bool) -> AnyResult<()> {
    println!("{} {what}", if holds { "ok " } else { "NOT" });
    if holds {
        Ok(())
    } else {
        Err(format!("did not hold: {what}").into())
    }
}

struct Walk {
    app: bilibi_web::App,
    boundary: Arc<NotificationBoundary>,
    mutations: Arc<MutationBoundary>,
    contracts: Arc<PageContracts>,
    received: Arc<Mutex<Received>>,
    scope: Scope,
    token: String,
}
impl Walk {
    async fn notify(&self, db: &mut Db, notice: &Notice, commit: bool) -> AnyResult<i64> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(client, self.scope.mutation_context("walkthrough.notify"))
            .await?;
        self.boundary
            .notify(&mut tx, &self.scope, &[self.scope.user()], notice)
            .await?;
        let id = tx
            .sql()
            .query_one("SELECT max(id) FROM notifications", &[])
            .await?
            .get(0);
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(id)
    }
    async fn choose(
        &self,
        db: &mut Db,
        channel: &str,
        on: bool,
    ) -> bilibi_agent_api::Result<Value> {
        let call = Submission {
            scope: &self.scope,
            credential: &self.token,
            service: "core/user.pages",
            event: "keep_channels",
            contract: "core.user.notification.channel.set",
        };
        self.contracts
            .submit(db, &call, json!({"channel": channel, "on": on}))
            .await
    }
    async fn channel(&self, db: &mut Db, channel: &str) -> AnyResult<Value> {
        let reply = self
            .contracts
            .read(
                db,
                &self.scope,
                "core.user.notification.channel.list",
                &json!({}),
            )
            .await?;
        reply["result"]["channels"]
            .as_array()
            .and_then(|all| all.iter().find(|one| one["channel"] == channel))
            .cloned()
            .ok_or_else(|| format!("{channel} is not listed: {reply}").into())
    }
    /// The delivery jobs of one notification: channel, state, attempts.
    async fn jobs(&self, db: &Db, notification: i64) -> AnyResult<Vec<(String, String, i32)>> {
        Ok(db
            .get()
            .await?
            .query(
                "SELECT args->>'channel',state,attempt FROM base_queue_jobs WHERE worker_id='core/user-notification-delivery' AND (args->>'notification_id')::bigint=$1 ORDER BY 1",
                &[&notification],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }
    /// The job of the owner's own email about `record`, once it reaches one of
    /// `states`.
    async fn own_job(&self, db: &Db, record: i64, states: &[&str]) -> AnyResult<(String, i32)> {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let row = db
                .get()
                .await?
                .query_one(
                    "SELECT state,attempt FROM base_queue_jobs WHERE worker_id='core/user-notice-email-delivery' AND args->>'email'=$1 AND (args->>'record')::bigint=$2 ORDER BY id DESC LIMIT 1",
                    &[&OWN_MAIL, &record],
                )
                .await?;
            let job: (String, i32) = (row.get(0), row.get(1));
            if states.contains(&job.0.as_str()) {
                return Ok(job);
            }
            if Instant::now() > until {
                return Err(format!("the owner's email stayed {job:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    /// Waits until the settings page does or does not show a failed delivery.
    async fn shows_failure(&self, db: &mut Db, channel: &str, failed: bool) -> AnyResult<bool> {
        let until = Instant::now() + Duration::from_secs(20);
        while self.channel(db, channel).await?["last_failed"] != failed && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(self.channel(db, channel).await?["last_failed"] == failed)
    }
    /// Waits until every delivery of `notification` ended.
    async fn settled(&self, db: &Db, notification: i64) -> AnyResult<Vec<(String, String, i32)>> {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let jobs = self.jobs(db, notification).await?;
            if jobs.iter().all(|(_, state, _)| {
                matches!(state.as_str(), "completed" | "cancelled" | "discarded")
            }) {
                return Ok(jobs);
            }
            if Instant::now() > until {
                return Err(format!("deliveries did not end: {jobs:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    fn calls(&self) -> Vec<Value> {
        std::mem::take(&mut self.received.lock().expect("received").calls)
    }
    fn answer(&self, answers: &[StatusCode]) {
        self.received.lock().expect("received").answers = answers.to_vec();
    }
}

fn mails() -> AnyResult<Vec<String>> {
    let mut mails = Vec::new();
    for entry in std::fs::read_dir(std::env::var("BILIBI_MAIL_DIR")?)? {
        let path = entry?.path();
        if path.is_file() {
            mails.push(String::from_utf8_lossy(&std::fs::read(path)?).into_owned());
        }
    }
    Ok(mails)
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    if std::env::var("BILIBI_NOTIFICATION_CHANNELS_DEMO").as_deref() != Ok("disposable") {
        return Err("use a disposable migrated and seeded database".into());
    }
    let received = Arc::new(Mutex::new(Received::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let service = format!("http://{}/send", listener.local_addr()?);
    let router = Router::new()
        .route("/send", post(receive))
        .with_state(received.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    let origin = std::env::var("APP_ORIGIN")?;
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &origin)?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let settings: Arc<Settings> = app.services.get("base/settings.store")?;
    let walk = Walk {
        boundary: app.services.get("base/notifications.sink")?,
        mutations: app.services.get("base/database.mutations")?,
        contracts: app.services.get(bilibi_agent_api::page::SERVICE)?,
        received,
        scope,
        token: login.token,
        app,
    };
    {
        let client = db.get_mut().await?;
        let mut tx = walk
            .mutations
            .begin(client, walk.scope.mutation_context("walkthrough.messenger"))
            .await?;
        for (key, value) in [(TOKEN, "walkthrough-only"), (ADDRESS, service.as_str())] {
            settings
                .put(&mut tx, &walk.scope, Target::Tenant, key, json!(value))
                .await?;
        }
        tx.commit().await?;
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &walk.app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(200),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    let notice = |title: &str| {
        Notice::new(title)
            .body("PRIVATE BODY that stays in Bilibi")
            .url("/notifications")
    };

    println!("== Someone who chose nothing");
    let id = walk.notify(db, &notice("Bell only"), true).await?;
    check("queues nothing", walk.jobs(db, id).await?.is_empty())?;

    println!("== Choosing");
    let email = walk.channel(db, EMAIL).await?;
    check(
        "email is ready at the sign-in address and off",
        email["state"] == "ready"
            && email["address"] == "admin@example.test"
            && email["on"] == false,
    )?;
    let refused = walk.choose(db, CHANNEL, true).await;
    println!("   {refused:?}");
    check(
        "a channel not connected yet is refused with where to connect it",
        matches!(&refused, Err(bilibi_agent_api::Error::InvalidInput(fields)) if fields["channel"][0].contains(CONNECT)),
    )?;
    let messenger: Arc<Messenger> = walk
        .app
        .services
        .get("extensions/messenger_specimen.channel")?;
    messenger
        .accounts
        .lock()
        .expect("accounts")
        .insert((walk.scope.tenant(), walk.scope.user()), "@alex".into());
    walk.choose(db, CHANNEL, true).await?;
    walk.choose(db, EMAIL, true).await?;
    check(
        "both are on",
        walk.channel(db, EMAIL).await?["on"] == true
            && walk.channel(db, CHANNEL).await?["on"] == true,
    )?;

    println!("== Delivery");
    let id = walk.notify(db, &notice("Rolled back"), false).await?;
    check(
        "a rolled-back write sends nothing",
        walk.jobs(db, id).await?.is_empty(),
    )?;
    walk.answer(&[StatusCode::SERVICE_UNAVAILABLE]);
    let id = walk.notify(db, &notice("Stock is low"), true).await?;
    let jobs = walk.settled(db, id).await?;
    println!("   {jobs:?}");
    check(
        "email arrived at once, the messenger on its second attempt",
        jobs == [
            (EMAIL.into(), "completed".into(), 1),
            (CHANNEL.into(), "completed".into(), 2),
        ],
    )?;
    let calls = walk.calls();
    println!("   {}", calls[0]);
    check(
        "both attempts carry the same key, the title and the link, and no body",
        calls.len() == 2
            && calls[0] == calls[1]
            && calls[0]["to"] == "@alex"
            && calls[0]["text"] == format!("Stock is low\n{origin}/notifications"),
    )?;
    let mail = mails()?;
    check(
        "one email with the title and no body",
        mail.len() == 1
            && mail[0].contains("Subject: Stock is low")
            && !mail[0].contains("PRIVATE"),
    )?;

    println!("== A notice with its owner's own email");
    let own = |record| notice("Owner emails this").email(OWN_MAIL, record);
    let id = walk.notify(db, &own(1), true).await?;
    let jobs = walk.settled(db, id).await?;
    walk.own_job(db, 1, &["completed"]).await?;
    let mail = mails()?;
    check(
        "goes to the messenger, and by email once, in the owner's words",
        jobs.len() == 1
            && jobs[0].0 == CHANNEL
            && mail.len() == 2
            && mail
                .iter()
                .any(|mail| mail.contains("Subject: The owner's own email")),
    )?;
    walk.notify(db, &own(2), true).await?;
    walk.own_job(db, 2, &["completed"]).await?;
    check(
        "one about something no longer open sends no email",
        mails()?.len() == 2,
    )?;

    // A file where the development mailbox should be: every send fails.
    let mailbox = std::path::PathBuf::from(std::env::var("BILIBI_MAIL_DIR")?);
    let aside = mailbox.with_extension("aside");
    let break_mail = || -> std::io::Result<()> {
        std::fs::rename(&mailbox, &aside)?;
        std::fs::write(&mailbox, b"")
    };
    let mend_mail = || -> std::io::Result<()> {
        std::fs::remove_file(&mailbox)?;
        std::fs::rename(&aside, &mailbox)
    };
    break_mail()?;
    walk.notify(db, &own(1), true).await?;
    walk.own_job(db, 1, &["retryable"]).await?;
    mend_mail()?;
    let job = walk.own_job(db, 1, &["completed"]).await?;
    check(
        "a failed send is tried again and arrives",
        job.1 == 2 && mails()?.len() == 3,
    )?;
    break_mail()?;
    walk.notify(db, &own(1), true).await?;
    walk.own_job(db, 1, &["retryable"]).await?;
    // Its last attempt, without waiting an hour for the others.
    db.get()
        .await?
        .execute(
            "UPDATE base_queue_jobs SET attempt=max_attempts-1,available_at=clock_timestamp() WHERE state='retryable' AND args->>'email'=$1",
            &[&OWN_MAIL],
        )
        .await?;
    walk.own_job(db, 1, &["discarded"]).await?;
    let shown = walk.shows_failure(db, EMAIL, true).await?;
    mend_mail()?;
    check("one given up shows on the person's settings", shown)?;
    walk.notify(db, &own(1), true).await?;
    walk.own_job(db, 1, &["completed"]).await?;
    check(
        "the next one that arrives clears it",
        walk.shows_failure(db, EMAIL, false).await?,
    )?;
    walk.calls();

    println!("== Giving up and recovering");
    walk.choose(db, EMAIL, false).await?;
    walk.answer(&[StatusCode::FORBIDDEN]);
    let id = walk.notify(db, &notice("Blocked"), true).await?;
    let jobs = walk.settled(db, id).await?;
    check(
        "a refusal is not tried again",
        jobs == [(CHANNEL.into(), "cancelled".into(), 1)],
    )?;
    check(
        "the person's settings say so",
        walk.shows_failure(db, CHANNEL, true).await?,
    )?;
    let id = walk.notify(db, &notice("Working again"), true).await?;
    walk.settled(db, id).await?;
    check(
        "the next one that arrives clears it",
        walk.channel(db, CHANNEL).await?["last_failed"] == false,
    )?;
    walk.calls();

    println!("== What stops a delivery");
    walk.answer(&[StatusCode::SERVICE_UNAVAILABLE]);
    let id = walk.notify(db, &notice("Read meanwhile"), true).await?;
    let until = Instant::now() + Duration::from_secs(20);
    while walk.received.lock().expect("received").calls.is_empty() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    db.get()
        .await?
        .execute("UPDATE notifications SET read_at=now() WHERE id=$1", &[&id])
        .await?;
    walk.settled(db, id).await?;
    check(
        "a notification read before the retry is not sent again",
        walk.calls().len() == 1,
    )?;
    walk.choose(db, CHANNEL, false).await?;
    let id = walk.notify(db, &notice("Turned off"), true).await?;
    check(
        "a channel turned off gets nothing",
        walk.jobs(db, id).await?.is_empty(),
    )?;

    println!("== A tenant that denies channel delivery");
    walk.choose(db, CHANNEL, true).await?;
    let grants: Arc<bilibi_authz::grants::Grants> = walk.app.services.get("base/authz.grants")?;
    grants
        .set_system(
            db,
            &walk.scope,
            bilibi_user::NOTIFICATION_DELIVERY,
            "core.user.notification.deliver",
            Some(false),
        )
        .await?;
    walk.calls();
    let before = mails()?.len();
    let id = walk.notify(db, &own(1), true).await?;
    walk.own_job(db, 1, &["completed"]).await?;
    let until = Instant::now() + Duration::from_secs(20);
    while walk
        .jobs(db, id)
        .await?
        .iter()
        .any(|(_, state, _)| matches!(state.as_str(), "available" | "executing"))
        && Instant::now() < until
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let jobs = walk.jobs(db, id).await?;
    println!("   {jobs:?}");
    check(
        "the channel chosen gets nothing and the owner's email still arrives",
        walk.calls().is_empty()
            && jobs.len() == 1
            && jobs[0].2 > 0
            && jobs[0].1 != "completed"
            && mails()?.len() == before + 1,
    )?;

    stop.send(true)?;
    worker.await??;
    println!("== Notification channels walkthrough passed");
    Ok(())
}
