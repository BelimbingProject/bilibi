//! Watches for what stops people working while nobody is looking, and tells the
//! installation owner by email and in the bell. The contract is `README.md`.
//!
//! The server runs this loop itself, not a Schedule job: a job cannot report
//! that jobs are stuck, and a queued email cannot report it either.
mod checks;
mod problems;
mod watch;

pub use checks::{disk_space, DiskSpace};
pub use problems::open_problems;
pub use watch::{Answer, Memory};

use bilibi_database::{Context, Db, Error, MutationBoundary, Result};
use bilibi_mail::{Address, Mailer, Message};
use bilibi_module_registry::{Consumer, Contribution, Module, Provenance, Service, Services};
use bilibi_notifications::{EmailWriter, LetterFuture, Notice, NotificationBoundary, Recipient};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Settings, ValueType, DEFINITIONS};
use bilibi_tenancy::Authentication;
use serde_json::json;
use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc, time::Duration};
use tokio::{sync::watch::Receiver, time};

/// Where a module adds a problem of its own, as a [`ServerCheck`].
pub const CHECKS: &str = "base/monitor.checks";
pub const EMAIL_OWNER: &str = "monitor.email_owner";
pub const DISK_FREE_PERCENT: &str = "monitor.disk_free_percent";
pub const JOB_WAIT_MINUTES: &str = "monitor.job_wait_minutes";

/// How often the checks run.
const EVERY: Duration = Duration::from_secs(5 * 60);
const EMAIL_KIND: &str = "server-problem";

/// What the owner reads: a title, then one sentence on what to do.
pub struct Problem {
    pub title: String,
    pub body: String,
}

pub type CheckFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<Problem>>> + Send + 'a>>;

pub trait Check: Send + Sync {
    /// The problem to report, or `None` when all is well. `open` says it is
    /// already reported. An error leaves the report as it was.
    fn check<'a>(&'a self, db: &'a mut Db, open: bool) -> CheckFuture<'a>;
}

/// The service a [`ServerCheck`] names.
pub struct CheckService(pub Arc<dyn Check>);

/// Contributed under [`CHECKS`]; the entry id names the problem and stays the
/// same across releases.
pub struct ServerCheck {
    pub service: &'static str,
}

pub struct Monitor {
    checks: Vec<(&'static str, Arc<CheckService>)>,
    /// Checks that failed once. A problem is reported the second time running,
    /// so a restart's backlog or one dropped connection says nothing.
    suspects: BTreeSet<&'static str>,
    mutations: Arc<MutationBoundary>,
    notifications: Arc<NotificationBoundary>,
    authentication: Arc<Authentication>,
    settings: Arc<Settings>,
    mailer: Arc<Mailer>,
    origin: String,
}

impl Monitor {
    /// Takes every contributed check. `origin` is the staff site's address.
    pub fn from_services(
        services: &Services,
        origin: &str,
    ) -> bilibi_module_registry::Result<Self> {
        let checks = services
            .catalog()?
            .entries::<ServerCheck>(CHECKS)?
            .iter()
            .map(|entry| {
                Ok((
                    entry.id,
                    services.get::<CheckService>(entry.get::<ServerCheck>()?.service)?,
                ))
            })
            .collect::<bilibi_module_registry::Result<_>>()?;
        Ok(Self {
            checks,
            suspects: BTreeSet::new(),
            mutations: services.get("base/database.mutations")?,
            notifications: services.get("base/notifications.sink")?,
            authentication: services.get("base/tenancy.authentication")?,
            settings: services.get("base/settings.store")?,
            mailer: services.get(bilibi_mail::SERVICE)?,
            origin: origin.trim_end_matches('/').to_owned(),
        })
    }

    /// `db` is the loop's unit of work (ADR 38), released between rounds.
    pub async fn run(mut self, mut db: Db, mut stop: Receiver<bool>) {
        let mut ticks = time::interval_at(time::Instant::now() + EVERY, EVERY);
        ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        while !*stop.borrow() {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                () = async {
                    ticks.tick().await;
                    if let Err(error) = self.round(&mut db).await {
                        log("the server checks failed", &error.to_string());
                    }
                    db.release();
                } => {}
            }
        }
    }

    /// Runs every check once, then sends the emails that are owed.
    pub async fn round(&mut self, db: &mut Db) -> Result<()> {
        let open: BTreeSet<String> = {
            let client = db.get().await?;
            problems::open_keys(&**client).await?.into_iter().collect()
        };
        for (key, check) in self.checks.clone() {
            db.release();
            let was_open = open.contains(key);
            match check.0.check(db, was_open).await {
                Err(error) => log(&format!("the {key} check failed"), &error.to_string()),
                Ok(Some(problem)) => {
                    if !was_open && !self.suspects.insert(key) {
                        self.report(db, key, &problem).await?;
                        self.suspects.remove(key);
                    }
                }
                Ok(None) => {
                    self.suspects.remove(key);
                    if was_open {
                        self.fixed(db, key).await?;
                    }
                }
            }
        }
        self.send(db).await
    }

    async fn operator(db: &Db) -> Result<Option<i64>> {
        let client = db.get().await?;
        bilibi_schedule::scheduler::operator_tenant(&**client).await
    }

    async fn email_on(&self, db: &Db) -> Result<bool> {
        let client = db.get().await?;
        Ok(self
            .settings
            .get_global(&**client, EMAIL_OWNER)
            .await
            .map_err(|_| Error::Internal)?
            .as_bool()
            .unwrap_or(true))
    }

    /// Records the problem and puts it in the owner's bell.
    async fn report(&self, db: &mut Db, key: &str, problem: &Problem) -> Result<()> {
        let Some(tenant) = Self::operator(db).await? else {
            return Ok(());
        };
        let email = self.email_on(db).await?;
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, "monitor", "base.monitor.problem.open"),
            )
            .await?;
        let Some(id) = problems::open(&mut tx, key, problem).await? else {
            return Ok(());
        };
        if let Some(owner) = self.notifications.installation_owner(&tx).await? {
            let recipient = self
                .authentication
                .authenticate(tx.sql(), tenant, owner, format!("server-problem-{id}"))
                .await?;
            let mut notice = Notice::new(problem.title.clone())
                .kind("server.problem")
                .body(problem.body.clone())
                .url("/system/info")
                .icon("exclamation-triangle");
            // The monitor's own email replaces the email channel's, which
            // would wait in the queue and send a second copy.
            if email {
                notice = notice.email(EMAIL_KIND, id);
            }
            self.notifications
                .notify(&mut tx, &recipient, &[owner], &notice)
                .await?;
        }
        tx.commit().await
    }

    async fn fixed(&self, db: &mut Db, key: &str) -> Result<()> {
        let Some(tenant) = Self::operator(db).await? else {
            return Ok(());
        };
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, "monitor", "base.monitor.problem.fix"),
            )
            .await?;
        problems::fix(&mut tx, key).await?;
        tx.commit().await
    }

    /// Sends each owed email now, not through the queue. One that fails stays
    /// owed, so a mail outage is reported once mail works again.
    async fn send(&self, db: &mut Db) -> Result<()> {
        let Some(tenant) = Self::operator(db).await? else {
            return Ok(());
        };
        let email = self.email_on(db).await?;
        if email {
            let owed = {
                let client = db.get().await?;
                problems::unmailed(&**client).await?
            };
            if !owed.is_empty() {
                let Some(address) = self.owner_address(db, tenant).await? else {
                    return Ok(());
                };
                let url = format!("{}/system/info", self.origin);
                for problem in owed {
                    let subject = if problem.fixed {
                        format!("Fixed: {}", problem.title)
                    } else {
                        problem.title.clone()
                    };
                    let text = if problem.fixed {
                        format!("{}\n\nThis is fixed now.\n", problem.body)
                    } else {
                        format!("{}\n\n{url}\n", problem.body)
                    };
                    let message = Message::text(
                        Address::new(None, &address).map_err(|_| Error::Invalid)?,
                        subject,
                        text,
                    );
                    db.release();
                    if let Err(error) = self
                        .mailer
                        .deliver_linked_for(db, tenant, &message, Some(&url))
                        .await
                    {
                        log("a server problem email was not sent", &error.to_string());
                        return Ok(());
                    }
                    self.mark_mailed(db, tenant, problem.id).await?;
                }
            }
        }
        let done = {
            let client = db.get().await?;
            problems::finished(&**client, email).await?
        };
        for id in done {
            self.forget(db, tenant, id).await?;
        }
        Ok(())
    }

    async fn owner_address(&self, db: &mut Db, tenant: i64) -> Result<Option<String>> {
        let client = db.get_mut().await?;
        let tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, "monitor", "base.monitor.problem.mail"),
            )
            .await?;
        let address = self.notifications.installation_owner_address(&tx).await?;
        tx.rollback().await?;
        Ok(address)
    }

    async fn mark_mailed(&self, db: &mut Db, tenant: i64, id: i64) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, "monitor", "base.monitor.problem.mail"),
            )
            .await?;
        problems::mailed(&mut tx, id).await?;
        tx.commit().await
    }

    async fn forget(&self, db: &mut Db, tenant: i64, id: i64) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, "monitor", "base.monitor.problem.forget"),
            )
            .await?;
        problems::forget(&mut tx, id).await?;
        tx.commit().await
    }
}

fn log(what: &str, detail: &str) {
    bilibi_module_registry::server_log!(
        Warning,
        "warning: the server monitor failed" => "warning: {what}: {detail}",
        detail: bilibi_module_registry::log_detail(detail)
    );
}

/// The monitor sends its own email, so the notification's sends none.
struct SentAlready;
impl EmailWriter for SentAlready {
    fn write<'a>(
        &'a self,
        _db: &'a mut Db,
        _recipient: Recipient<'a>,
        _kind: &'a str,
        _record: i64,
    ) -> LetterFuture<'a> {
        Box::pin(async { Ok(None) })
    }
}

fn check(check: impl Check + 'static) -> CheckService {
    CheckService(Arc::new(check))
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/monitor",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Consumer::new::<ServerCheck>(CHECKS, "base/monitor", |_| Ok(())) }
inventory::submit! { Contribution::new(CHECKS, "disk-space", provenance!(), &ServerCheck { service: "base/monitor.disk" }) }
inventory::submit! { Contribution::new(CHECKS, "stuck-jobs", provenance!(), &ServerCheck { service: "base/monitor.jobs" }) }
inventory::submit! { Contribution::new(CHECKS, "email", provenance!(), &ServerCheck { service: "base/monitor.email" }) }

const fn editor(label: &'static str, help: &'static str) -> Option<Editor> {
    Some(Editor {
        group: "Server problems",
        label,
        help,
        capability: None,
        reveal_duration_ms: 5_000,
    })
}
macro_rules! setting {
    ($key:expr, $definition:expr) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, provenance!(), &Setting::Definition($definition)) }
    };
}
setting!(
    EMAIL_OWNER,
    Definition {
        value_type: ValueType::Boolean,
        scopes: &[ScopeKind::Global],
        default: || json!(true),
        nullable: false,
        encrypted: false,
        minimum: None,
        maximum: None,
        validator: None,
        editor: editor(
            "Email the owner about server problems",
            "The owner's bell lists them either way.",
        ),
    }
);
setting!(
    DISK_FREE_PERCENT,
    Definition {
        value_type: ValueType::Integer,
        scopes: &[ScopeKind::Global],
        default: || json!(10),
        nullable: false,
        encrypted: false,
        minimum: Some(1.0),
        maximum: Some(90.0),
        validator: None,
        editor: editor(
            "Disk space warning (% free)",
            "Warns when the disk has less than this free.",
        ),
    }
);
setting!(
    JOB_WAIT_MINUTES,
    Definition {
        value_type: ValueType::Integer,
        scopes: &[ScopeKind::Global],
        default: || json!(30),
        nullable: false,
        encrypted: false,
        minimum: Some(5.0),
        maximum: Some(1440.0),
        validator: None,
        editor: editor(
            "Stuck job warning (minutes)",
            "Warns when a job has waited this long.",
        ),
    }
);

inventory::submit! {
    Module {
        id: "base/monitor",
        layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/database", "base/tenancy", "base/settings", "base/notifications", "base/mail", "base/queue", "base/schedule"],
        migrations: &[("base-monitor-001-problems", include_str!("../migrations/001-problems.sql"))],
        services: &[
            Service { id: "base/monitor.disk", factory: |services| {
                Ok(Arc::new(check(checks::Disk(services.get("base/settings.store")?))))
            } },
            Service { id: "base/monitor.jobs", factory: |services| {
                Ok(Arc::new(check(checks::Jobs(services.get("base/settings.store")?))))
            } },
            Service { id: "base/monitor.email", factory: |services| {
                Ok(Arc::new(check(checks::Email(services.get(bilibi_mail::SERVICE)?))))
            } },
            Service { id: "base/monitor.bell-email", factory: |services| {
                services
                    .get::<NotificationBoundary>("base/notifications.sink")?
                    .register_email(EMAIL_KIND, Arc::new(SentAlready))?;
                Ok(Arc::new(()))
            } },
        ],
    }
}
