//! Contributed recurrence defaults, operator clock settings, enablement and suppression, and
//! the durable occurrence claim that hands exactly one job per occurrence to
//! the Queue, the operator board at `/system/schedule` and history retention.
//! Work itself runs on the Queue.
mod board;
mod commands;
pub mod cron;
mod decisions;
pub mod definition;
mod fan_out;
mod local;
pub use local::{next_run, subscription_owner, Frequency, LocalPlan};
mod occurrence;
mod phrase;
mod principals;
mod queue_retention;
pub mod recurrence;
mod retention;
pub mod scheduler;
mod tenant;
mod timing;
mod web;
pub mod worker;
pub use board::{
    filter_tasks, keep_days, set_keep_days_in, task_status, Availability, Diagnostics, DueWork,
    Pruned, RunPage, RunQuery, RunSort, TaskSort, KEEP_DAYS, KEEP_DAYS_DEFAULT, KEEP_DAYS_MAX,
    KEEP_DAYS_MIN, RUN_STATUSES, TASK_STATUSES,
};
pub use decisions::{Decision, DECISIONS};
pub use definition::{Definition, Misfire, Overlap, Reach, DEFINITIONS, RESERVED_ARGUMENT};
pub use occurrence::{Refusal, Run, Trigger, TriggeredBy};
pub use principals::{ExecutionPrincipal, EXECUTION_PRINCIPALS};
pub use scheduler::Scheduler;
pub use tenant::{Audience, OwnTenant, TenantCounts, TenantFacts};
pub use timing::{TimeChangePreview, TimeResetPreview};
pub use web::SchedulePage;

pub type ScheduleWrite<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>>;

pub trait ScheduleWriter: Send + Sync {
    fn submit<'a>(
        &'a self,
        request: &'a mut bilibi_ui::page::LiveRequest<'_, Scope>,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> ScheduleWrite<'a>;
}

use bilibi_authz::{
    authorize_key, CapabilityDefinition, RoleDefinition, SystemPrincipalDefinition, SystemScope,
    VocabularyContribution, VOCABULARY,
};
use bilibi_database::{Error, MutationBoundary, Result};
use bilibi_module_registry::{Catalog, Contribution, Module, Provenance, RegistryError, Service};
use bilibi_queue::{JobRef, Queue};
use bilibi_tenancy::{Scope, Tenants};
use jiff::{tz::TimeZone, Timestamp};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use tokio_postgres::{GenericClient, Transaction};

pub const VIEW: &str = "admin.system.schedule.view";
pub const EXECUTE: &str = "admin.system.schedule.execute";
pub const MANAGE: &str = "admin.system.schedule.manage";
/// What a definition's execution principal needs outside the operator tenant to
/// run a [`Reach::EachTenant`] definition there. The principal holds it as
/// installed until that tenant's administrator denies it
/// (`Grants::set_system`). In the operator tenant the principal uses
/// [`EXECUTE`].
pub const TENANT_WORK: &str = "admin.schedule.tenant-work.execute";
/// A tenant administrator runs one definition now, for their own tenant only.
pub const TENANT_RUN: &str = "admin.schedule.tenant.execute";
/// A tenant administrator reads their own tenant's definitions and runs.
pub const TENANT_VIEW: &str = "admin.schedule.tenant.view";
/// Every worker of an [`Reach::EachTenant`] definition contributes this to
/// `bilibi_queue::CAPABILITY_POLICIES` under its worker id, so Queue decides
/// the tenant attempt on [`TENANT_WORK`] for the principal and [`TENANT_RUN`] for
/// a person, and on its binding's [`EXECUTE`] in the operator tenant. Boot
/// refuses an each-tenant definition whose worker has any other policy.
pub const TENANT_POLICY: bilibi_queue::CapabilityPolicy = bilibi_queue::CapabilityPolicy {
    tenant_system: TENANT_WORK,
    tenant_user: TENANT_RUN,
};
/// The default execution principal, and the principal of every fan-out. It holds
/// [`EXECUTE`] in the operator tenant as installed; a deny
/// (`Grants::set_system`) stops its jobs.
pub const PRINCIPAL: &str = "scheduler";

/// A validated definition with its owner, parsed recurrence and fingerprint.
pub struct Registered {
    key: &'static str,
    owner: &'static str,
    definition: &'static Definition,
    cron: cron::Cron,
    zone: TimeZone,
    args: Value,
    fingerprint: String,
    execution_principal: Option<SystemPrincipalDefinition>,
    decision: Option<Decision>,
}
impl Registered {
    pub fn key(&self) -> &'static str {
        self.key
    }
    /// The contributing module.
    pub fn owner(&self) -> &'static str {
        self.owner
    }
    pub fn definition(&self) -> &'static Definition {
        self.definition
    }
    /// Principal of automatic tenant jobs. Fan-out always runs as PRINCIPAL;
    /// a person's tenant Run now keeps that person's own authority.
    pub fn execution_principal(&self) -> &'static str {
        self.execution_principal
            .map_or(PRINCIPAL, |principal| principal.name)
    }
    pub fn zone(&self) -> &TimeZone {
        &self.zone
    }
    /// Worker-validated arguments exactly as Q4 will enqueue them.
    pub fn args(&self) -> &Value {
        &self.args
    }
    /// Hex SHA-256 of every material field; a queued job binds to this value.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    /// Earliest occurrence at or after `now` (`now` is the caller's clock).
    pub fn next(&self, now: Timestamp) -> std::result::Result<Timestamp, recurrence::Error> {
        recurrence::next(&self.cron, &self.zone, now)
    }
    /// Latest occurrence at or before `now`.
    pub fn previous(&self, now: Timestamp) -> std::result::Result<Timestamp, recurrence::Error> {
        recurrence::previous(&self.cron, &self.zone, now)
    }
}

/// Whether work may be claimed now. An installed job is eligible until a person
/// disables or pauses it (ADR 47); anything but `Eligible` must not run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Eligibility {
    Eligible,
    /// It deletes for good and no person has decided it may (see [`Decision`]).
    Waiting,
    Disabled,
    Suppressed,
}

/// Operator-facing facts; no worker arguments.
#[derive(Clone, Debug)]
pub struct Task {
    pub key: &'static str,
    pub name: &'static str,
    pub owner: &'static str,
    pub owner_route: Option<&'static str>,
    pub task_name: &'static str,
    pub expression: &'static str,
    pub timezone: &'static str,
    pub overlap: Overlap,
    pub misfire: Misfire,
    pub reach: Reach,
    pub execution_principal: &'static str,
    pub execution_capabilities: Vec<&'static str>,
    pub fingerprint: String,
    /// A person disabled it; updates keep that choice.
    pub disabled: bool,
    /// What it would delete for good, while it waits for a person to decide.
    pub waits_to_delete: Option<&'static str>,
    /// A person paused it.
    pub suppressed: bool,
    /// Permissions this job needs in the viewing tenant that a person denied
    /// or withdrew. Empty means no permission stops it.
    pub denied: Vec<&'static str>,
    /// A custom time was set for an earlier version of the definition, so the
    /// job runs at its default time until someone sets the time again.
    pub time_dropped: bool,
    pub next_due_at: Option<Timestamp>,
    /// The operator setting, or the contribution defaults when none applies.
    pub clock_expression: String,
    pub clock_timezone: String,
    pub timing_version: String,
    pub time_overridden: bool,
    /// Per-tenant outcomes (operator) or this tenant's standing (tenant
    /// administrator); `None` for an installation definition.
    pub tenants: Option<TenantFacts>,
    /// The latest recorded run's status; `None` when it never ran.
    pub last_status: Option<String>,
    pub last_started_at: Option<Timestamp>,
    pub last_runtime_ms: Option<i32>,
}

/// A committed claim: the occurrence row and its provisional-until-commit job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Claimed {
    pub occurrence_id: i64,
    pub job: JobRef,
    pub intended_at: Timestamp,
    pub trigger: Trigger,
}
enum Enqueuer<'a> {
    Scheduler(&'a SystemScope),
    Operator(&'a bilibi_tenancy::Scope),
}

pub struct Schedule {
    definitions: BTreeMap<&'static str, Registered>,
    boundary: Arc<MutationBoundary>,
    queue: Arc<Queue>,
    tenants: Arc<Tenants>,
    heartbeat: board::Heartbeat,
}
impl Schedule {
    /// Validates every contribution against the Queue's worker catalog: the
    /// worker must exist, belong to the contributing module, accept the args,
    /// and keep the schedule metadata the claim attaches (`worker::validate`).
    pub fn from_catalog(
        catalog: &Catalog,
        queue: Arc<Queue>,
        tenants: Arc<Tenants>,
        boundary: Arc<MutationBoundary>,
    ) -> bilibi_module_registry::Result<Self> {
        let mut definitions = BTreeMap::new();
        let principals = principals::from_catalog(catalog)?;
        let decisions = decisions::from_catalog(catalog)?;
        for entry in catalog.entries::<Definition>(DEFINITIONS)? {
            let fail = |reason: &str| {
                RegistryError::Contribution(format!(
                    "schedule definition {} from {} at {}:{}: {reason}",
                    entry.id,
                    entry.provenance.module,
                    entry.provenance.source,
                    entry.provenance.line
                ))
            };
            let definition = entry.get::<Definition>()?;
            let cron = definition::check(entry.id, definition).map_err(|reason| fail(&reason))?;
            let zone = TimeZone::get(definition.timezone).map_err(|_| fail("unknown timezone"))?;
            let worker = queue
                .workers()
                .get(definition.worker)
                .map_err(|_| fail("worker is not a registered Queue worker"))?;
            if worker.module != entry.provenance.module {
                return Err(fail("worker belongs to another module"));
            }
            let args = (definition.args)();
            let normalized = (worker.definition.validate)(args.clone())
                .map_err(|_| fail("worker refuses the arguments"))?;
            bilibi_queue::validate_arguments(&normalized)
                .map_err(|_| fail("normalized arguments exceed the transport bounds"))?;
            if definition.reach == Reach::EachTenant {
                let policy = catalog
                    .entries::<bilibi_queue::CapabilityPolicy>(bilibi_queue::CAPABILITY_POLICIES)?
                    .iter()
                    .find(|policy| policy.id == definition.worker)
                    .map(|policy| policy.get::<bilibi_queue::CapabilityPolicy>().copied())
                    .transpose()?;
                if policy != Some(TENANT_POLICY) {
                    return Err(fail(
                        "an each-tenant worker must contribute bilibi_schedule::TENANT_POLICY to bilibi_queue::CAPABILITY_POLICIES under its worker id",
                    ));
                }
            }
            let fingerprint =
                definition::fingerprint(entry.id, entry.provenance.module, definition, &args);
            let execution_principal = principals.get(entry.id).copied();
            let fingerprint = execution_principal
                .as_ref()
                .map_or(fingerprint.clone(), |principal| {
                    principals::fingerprint(&fingerprint, principal)
                });
            // The claim enqueues these arguments plus the reserved metadata; a
            // validator that strips or rejects it would refuse every claim.
            let mut probe = normalized.clone();
            probe[RESERVED_ARGUMENT] = worker::probe(entry.id, definition.task_name, &fingerprint);
            let expected = probe[RESERVED_ARGUMENT].clone();
            match (worker.definition.validate)(probe) {
                Ok(kept) if kept.get(RESERVED_ARGUMENT) == Some(&expected) => {}
                _ => {
                    return Err(fail(
                        "worker does not keep schedule metadata; validate through bilibi_schedule::worker::validate",
                    ))
                }
            }
            definitions.insert(
                entry.id,
                Registered {
                    key: entry.id,
                    owner: entry.provenance.module,
                    definition,
                    cron,
                    zone,
                    fingerprint,
                    execution_principal,
                    decision: decisions.get(entry.id).copied(),
                    args: normalized,
                },
            );
        }
        Ok(Self {
            definitions,
            boundary,
            queue,
            tenants,
            heartbeat: board::Heartbeat::default(),
        })
    }
    pub fn definitions(&self) -> impl Iterator<Item = &Registered> {
        self.definitions.values()
    }
    pub fn definition(&self, key: &str) -> Option<&Registered> {
        self.definitions.get(key)
    }

    /// Operator or tenant-admin view, narrowed to the caller's audience.
    /// `now` is the caller's clock, so a replayed instant yields the same `next_due_at`.
    pub async fn tasks(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        now: Timestamp,
    ) -> Result<Vec<Task>> {
        let audience = self.audience(client, scope).await?;
        self.tasks_for(client, scope, audience, now).await
    }

    /// Tenant administrator view: only each-tenant definitions and this tenant's standing.
    pub async fn tenant_tasks(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        now: Timestamp,
    ) -> Result<Vec<Task>> {
        authorize_key(client, scope, TENANT_VIEW).await?;
        self.tasks_for(client, scope, Audience::Tenant, now).await
    }

    async fn tasks_for(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        audience: Audience,
        now: Timestamp,
    ) -> Result<Vec<Task>> {
        // A tenant administrator reads only each-tenant definitions.
        let keys: Vec<&str> = self
            .definitions
            .values()
            .filter(|item| {
                audience == Audience::Operator || item.definition.reach == Reach::EachTenant
            })
            .map(|item| item.key)
            .collect();
        let tenant_filter = (audience == Audience::Tenant).then(|| scope.tenant());
        let decision_tenant = Some(scope.tenant());
        let facts = self.tenant_facts(client, scope, audience, &keys).await?;
        let choices: BTreeMap<String, bool> = client
            .query(
                "SELECT key,enabled FROM base_schedule_choices WHERE key=ANY($1)",
                &[&keys],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let suppressed: Vec<String> = client
            .query(
                "SELECT key FROM base_schedule_suppressions WHERE key=ANY($1)",
                &[&keys],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let latest: BTreeMap<String, (String, Timestamp, Option<i32>)> = client
            .query(
                "SELECT DISTINCT ON (key) key,status,started_at,runtime_ms FROM base_schedule_runs WHERE key=ANY($1) AND ($2::bigint IS NULL OR tenant_id=$2) ORDER BY key,started_at DESC,id DESC",
                &[&keys, &tenant_filter],
            )
            .await?
            .into_iter()
            .map(|row| {
                (
                    row.get(0),
                    (row.get(1), occurrence::from_pg(row.get(2)), row.get(3)),
                )
            })
            .collect();
        let timings: BTreeMap<String, tokio_postgres::Row> = client
            .query(
                "SELECT * FROM base_schedule_timings WHERE key=ANY($1)",
                &[&keys],
            )
            .await?
            .into_iter()
            .map(|row| (row.get("key"), row))
            .collect();
        let denied = self.denied(client, scope.tenant(), &keys).await?;
        // A task needs a decision only while its switch is off or absent, and
        // that decision asks whether every keep period it deletes by is saved.
        // Read the choices and saved periods once for all the tasks.
        let mut undecided = Vec::new();
        let mut periods: Vec<&str> = Vec::new();
        for item in self.definitions.values() {
            let Some(decision) = item.decision.filter(|_| keys.contains(&item.key)) else {
                continue;
            };
            if choices.get(item.key) == Some(&true) {
                continue;
            }
            for &period in decision.periods {
                if !periods.contains(&period) {
                    periods.push(period);
                }
            }
            undecided.push((item.key, decision.deletes, decision.periods));
        }
        let saved: BTreeMap<&str, bool> = periods
            .iter()
            .copied()
            .zip(bilibi_settings::saved_many(client, &periods, decision_tenant).await?)
            .collect();
        let mut waiting = BTreeMap::new();
        for (key, deletes, needed) in undecided {
            if !needed
                .iter()
                .all(|period| saved.get(period).copied().unwrap_or(false))
            {
                waiting.insert(key, deletes);
            }
        }
        self.definitions
            .values()
            .filter(|item| keys.contains(&item.key))
            .map(|item| {
                let timing = timing::Timing::from_row(item, timings.get(item.key))?;
                Ok(Task {
                    key: item.key,
                    name: item.definition.name,
                    owner: item.owner,
                    owner_route: item.definition.owner_route,
                    task_name: item.definition.task_name,
                    expression: item.definition.expression,
                    timezone: item.definition.timezone,
                    overlap: item.definition.overlap,
                    misfire: item.definition.misfire,
                    reach: item.definition.reach,
                    execution_principal: item.execution_principal(),
                    execution_capabilities: item.execution_principal.map_or_else(
                        Vec::new,
                        |principal| {
                            let mut capabilities = principal.capabilities.to_vec();
                            capabilities.sort_unstable();
                            capabilities.dedup();
                            capabilities
                        },
                    ),
                    tenants: facts.get(item.key).cloned(),
                    fingerprint: item.fingerprint.clone(),
                    disabled: choices.get(item.key) == Some(&false),
                    waits_to_delete: waiting.get(item.key).copied(),
                    suppressed: suppressed.iter().any(|key| key == item.key),
                    denied: denied.get(item.key).cloned().unwrap_or_default(),
                    time_dropped: !timing.overridden
                        && timings.get(item.key).is_some_and(|row| {
                            row.get::<_, Option<String>>("expression").is_some()
                        }),
                    next_due_at: timing.next(now),
                    clock_expression: timing.expression,
                    clock_timezone: timing.timezone,
                    timing_version: timing.version,
                    time_overridden: timing.overridden,
                    last_status: latest.get(item.key).map(|run| run.0.clone()),
                    last_started_at: latest.get(item.key).map(|run| run.1),
                    last_runtime_ms: latest.get(item.key).and_then(|run| run.2),
                })
            })
            .collect()
    }

    /// The denied permissions that stop each of `keys` in `tenant`: those of
    /// its execution principal and, for an each-tenant job viewed from the
    /// operator tenant, those of the scheduler that fans it out.
    async fn denied(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        keys: &[&str],
    ) -> Result<BTreeMap<&'static str, Vec<&'static str>>> {
        let operator = bilibi_authz::in_operator_tenant(client, tenant).await?;
        let mut rules = BTreeMap::new();
        let mut denied = BTreeMap::new();
        for item in self.definitions.values() {
            if !keys.contains(&item.key) {
                continue;
            }
            let principal = item.execution_principal();
            let mut needed: Vec<(&'static str, &'static str)> = match item.execution_principal {
                Some(declared) => declared
                    .capabilities
                    .iter()
                    .map(|key| (principal, *key))
                    .collect(),
                None => vec![(PRINCIPAL, EXECUTE), (PRINCIPAL, TENANT_WORK)],
            };
            // The operator tenant runs on EXECUTE, every other on TENANT_WORK.
            needed.retain(|(_, key)| *key != if operator { TENANT_WORK } else { EXECUTE });
            if operator && item.definition.reach == Reach::EachTenant {
                needed.extend([(PRINCIPAL, EXECUTE), (PRINCIPAL, bilibi_tenancy::LIST)]);
            }
            let mut found = Vec::new();
            for (principal, key) in needed {
                if !rules.contains_key(principal) {
                    let held = bilibi_authz::effective_system(client, tenant, principal).await?;
                    rules.insert(principal, held.direct_denied);
                }
                if rules[principal].contains(key) && !found.contains(&key) {
                    found.push(key);
                }
            }
            denied.insert(item.key, found);
        }
        Ok(denied)
    }

    /// Trusted claim-time check for Q4 and queued-job start. Call it inside the
    /// transaction that holds [`lock`] so a concurrent disable or pause cannot
    /// slip between the read and the claim. `tenant` is the run's own tenant
    /// for tenant-scoped work and `None` for installation-wide work. A database
    /// error is an `Err`, never `Eligible`: uncertainty fails closed.
    pub async fn eligibility(
        &self,
        client: &impl GenericClient,
        key: &str,
        tenant: Option<i64>,
    ) -> Result<Eligibility> {
        if !self.definitions.contains_key(key) {
            return Err(Error::NotFound);
        }
        let row = client
            .query_one(
                "SELECT (SELECT enabled FROM base_schedule_choices WHERE key=$1), \
                        EXISTS(SELECT 1 FROM base_schedule_suppressions WHERE key=$1)",
                &[&key],
            )
            .await?;
        if row.get::<_, Option<bool>>(0) == Some(false) {
            return Ok(Eligibility::Disabled);
        }
        if !self.decided(client, key, tenant).await? {
            return Ok(Eligibility::Waiting);
        }
        Ok(if row.get::<_, bool>(1) {
            Eligibility::Suppressed
        } else {
            Eligibility::Eligible
        })
    }

    /// Whether `key` may run without waiting for anyone: it has no
    /// [`Decision`], a person enabled it, or every keep period it deletes by is
    /// saved, for `tenant` or the installation (`None` is installation-wide:
    /// a global value or any tenant's). A job that visits tenants itself asks
    /// this for each one.
    pub async fn decided(
        &self,
        client: &impl GenericClient,
        key: &str,
        tenant: Option<i64>,
    ) -> Result<bool> {
        let item = self.definitions.get(key).ok_or(Error::NotFound)?;
        let Some(decision) = item.decision else {
            return Ok(true);
        };
        let enabled: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM base_schedule_choices WHERE key=$1 AND enabled)",
                &[&key],
            )
            .await?
            .get(0);
        if enabled {
            return Ok(true);
        }
        for period in decision.periods {
            if !bilibi_settings::saved(client, period, tenant).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Schedule {
    /// Redacted run history, newest first, bounded to 500 rows. Needs `VIEW`.
    pub async fn runs(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Run>> {
        authorize_key(client, scope, VIEW).await?;
        if !(1..=500).contains(&limit) {
            return Err(Error::Invalid);
        }
        occurrence::runs(client, key, limit).await
    }
}

/// Serialises disable, suppression and claims for one key until the
/// surrounding transaction ends.
pub async fn lock(tx: &Transaction<'_>, key: &str) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
        &[&format!("scheduler:{key}")],
    )
    .await?;
    Ok(())
}

inventory::submit! { Contribution::new(VOCABULARY, "base/schedule", Provenance { module: "base/schedule", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[],
    verbs: &["execute"],
    // Installation-global: the persistent operator identity is required too.
    capabilities: &[CapabilityDefinition::platform(VIEW), CapabilityDefinition::platform(EXECUTE).describe("Run installation-wide scheduled work"), CapabilityDefinition::platform(MANAGE), CapabilityDefinition::tenant(TENANT_WORK).describe("Run scheduled work for this tenant"), CapabilityDefinition::tenant(TENANT_RUN), CapabilityDefinition::tenant(TENANT_VIEW)],
    roles: &[RoleDefinition { code: "system_viewer", name: "System Viewer", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[VIEW] }],
    system_principals: &[SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &[EXECUTE, TENANT_WORK, bilibi_tenancy::LIST] }],
}) }
inventory::submit! {
    Module { id: "base/schedule", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/table_columns", "base/module_registry", "base/database", "base/audit", "base/tenancy", "base/authz", "base/queue", "base/settings", "base/locale", "base/datetime", "base/ui", "base/menu"],
        migrations: &[("base-schedule-001", include_str!("../migrations/001-schedule.sql")), ("base-schedule-002", include_str!("../migrations/002-schedule-occurrences.sql")), ("base-schedule-003-schedule-timing", include_str!("../migrations/003-schedule-timing.sql")), ("base-schedule-004-tenant-runs", include_str!("../migrations/004-tenant-runs.sql")), ("base-schedule-005-reconcile-indexes", include_str!("../migrations/005-reconcile-indexes.sql")), ("base-schedule-006-runs-as-installed", include_str!("../migrations/006-runs-as-installed.sql"))],
        services: &[Service { id: "base/schedule.store", factory: |services| {
            let catalog = Catalog::discover(&bilibi_module_registry::discover()?)?;
            let queue = services.get::<Queue>("base/queue.store")?;
            let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
            let tenants = services.get::<Tenants>("base/tenancy.tenants")?;
            Ok(Arc::new(Schedule::from_catalog(&catalog, queue, tenants, boundary)?))
        } }, Service { id: "base/schedule.fan-out", factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(fan_out::FanOut {
                schedule: services.get("base/schedule.store")?,
            }))))
        } }, Service { id: "base/schedule.retention", factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(retention::Retention {
                schedule: services.get("base/schedule.store")?,
                settings: services.get("base/settings.store")?,
            }))))
        } }, Service { id: "base/schedule.queue-retention", factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(queue_retention::QueueRetention {
                schedule: services.get("base/schedule.store")?,
                queue: services.get("base/queue.store")?,
                settings: services.get("base/settings.store")?,
            }))))
        } }],
    }
}
inventory::submit! { Contribution::new(bilibi_settings::DEFINITIONS, board::KEEP_DAYS,
Provenance { module: "base/schedule", source: file!(), line: line!() },
&bilibi_settings::Setting::Definition(bilibi_settings::Definition {
    value_type: bilibi_settings::ValueType::Integer, scopes: &[bilibi_settings::ScopeKind::Global],
    default: || serde_json::json!(board::KEEP_DAYS_DEFAULT), nullable: false, encrypted: false,
    minimum: Some(board::KEEP_DAYS_MIN as f64), maximum: Some(board::KEEP_DAYS_MAX as f64), validator: None,
    editor: Some(bilibi_settings::Editor { group: "Schedule", label: "Schedule history retention",
        help: "Days to keep finished schedule runs (0 keeps all).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
bilibi_menu::contribute!(
    "base/schedule",
    bilibi_menu::MenuItem::page("admin.system.schedule", "Schedule", "/system/schedule")
        .under("admin.system")
        .icon("clipboard-document-list")
        .requires(bilibi_menu::Requirement::AnyOf(&[VIEW, TENANT_VIEW]))
        .order(15)
);
