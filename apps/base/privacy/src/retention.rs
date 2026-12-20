//! Retention (ADR 05): modules contribute record classes with
//! [`record_class!`](crate::record_class), each company turns a class on and
//! sets its period and legal minimum in System Settings (company scope; no
//! class ships a default period, Bilibi sets no upper limit and no country
//! rules), and one contributed daily schedule definition, which runs as
//! installed unless an operator disables it, sweeps each tenant in batches. Records that belong to
//! no one company follow the tenant's primary company. The same run erases
//! audit evidence whose legal minimum has passed. Each run writes one summary
//! per class.
use crate::{runner, Privacy, RETENTION_VIEW};
use bilibi_audit::Minimum;
use bilibi_authz::{SystemAuthentication, SystemScope};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{Catalog, Entry, Module, RegistryError, Result as RegistryResult};
use bilibi_party_ids::OrganisationId;
use bilibi_personal_data::{Cause, ErasedRecord, Erasure, HandlerFuture, Holds};
use bilibi_queue::{Execution, Handler, HandlerFuture as JobFuture, Outcome};
use bilibi_schedule::Schedule;
use bilibi_settings::Target;
use bilibi_tenancy::{Authentication, Scope};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};
use tokio_postgres::Client;

/// The catalog record classes contribute to, through [`record_class!`](crate::record_class).
pub const RECORD_CLASSES: &str = "base/privacy.record_classes";
/// The summary class of the deferred audit erasure.
pub const AUDIT_EVIDENCE: &str = "base/privacy.audit_evidence";
pub const SWEEP_WORKER: &str = "base/privacy-retention-sweep";
pub const SWEEP_SCHEDULE: &str = "base/privacy.retention-sweep";
const SWEEP_KIND: &str = "base/privacy.sweep";
/// Records one sweep transaction examines.
const BATCH: i64 = 200;
/// The longest period PostgreSQL date arithmetic accepts here, in days.
const MAX_INTERVAL: i64 = 3_650_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionAction {
    /// Delete the records. Only for a class that holds no business value.
    Purge,
    /// Keep the rows, keys and links; replace declared personal fields.
    Anonymise,
}
impl RetentionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Purge => "purge",
            Self::Anonymise => "anonymise",
        }
    }
}

/// Contribution payload: one class of records. Contribute it with
/// [`record_class!`](crate::record_class), which also declares its settings.
pub struct RecordClass {
    /// Shown on the retention page and in System Settings.
    pub label: &'static str,
    /// What starts the clock, as operators read it: "when the account was closed".
    pub clock_start: &'static str,
    pub action: RetentionAction,
    /// Whether the records have business value. `Purge` is refused unless
    /// they have none (temporary logs, abandoned drafts).
    pub business_value: bool,
    /// A minimum the law sets everywhere, in days: no company may set a
    /// shorter period or legal minimum. `None` for most classes.
    pub floor_days: Option<u32>,
    pub sweeper: &'static dyn Sweeper,
}

/// What one sweep batch did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Swept {
    /// Records purged or anonymised.
    pub acted: i64,
    /// Records past their period kept because a legal hold names them or their person.
    pub kept: i64,
    /// Every record acted on: `base/privacy` clears the declared personal
    /// fields of its audit evidence in the same transaction.
    pub records: Vec<ErasedRecord>,
    /// The highest record ID this batch examined when it examined `limit`
    /// candidates (pass it back as `after`); `None` when the class is done.
    pub next: Option<i64>,
}

/// Whose records one run covers. Each company's records follow that
/// company's settings; the primary company's run also covers records of no
/// company, or of a company that no longer exists.
#[derive(Clone, Debug)]
pub struct Companies {
    company: OrganisationId,
    primary: bool,
    /// Shared by every company's run of a sweep, never copied per company.
    listed: Arc<[i64]>,
}
impl Companies {
    /// The company whose settings this run follows.
    pub fn company(&self) -> OrganisationId {
        self.company
    }
    /// The records this run covers, in SQL over `column`, with the parameters
    /// it reads:
    /// `$n` the company, `$n+1` whether this is the primary company's run,
    /// `$n+2` every live company of the tenant.
    pub fn predicate(column: &str, n: usize) -> String {
        format!(
            "({column}=${n} OR (${p} AND ({column} IS NULL OR NOT {column}=ANY(${l}))))",
            p = n + 1,
            l = n + 2
        )
    }
    /// The parameters [`Companies::predicate`] reads, in order.
    pub fn parameters(&self) -> (i64, bool, &[i64]) {
        (self.company.get(), self.primary, &self.listed)
    }
}

/// Implement on the owning module's type.
pub trait Sweeper: Send + Sync {
    /// Examine at most `limit` of the tenant's records that `companies`
    /// covers, with an ID above `after`, in ID order, whose clock started
    /// before `cutoff` (RFC 3339) and that an earlier sweep has not already
    /// acted on. Purge or anonymise those `holds` does not name, writing
    /// through `tx` and returning every change; never open a second
    /// transaction. Count the held ones as kept.
    fn sweep<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        grant: &'a Erasure,
        companies: &'a Companies,
        cutoff: &'a str,
        holds: &'a Holds,
        after: i64,
        limit: i64,
    ) -> HandlerFuture<'a, Swept>;
    /// After each batch commits, with the same grant (README, "Retention"). Default: nothing.
    fn after_sweep<'a>(
        &'a self,
        _client: &'a mut Client,
        _scope: &'a Scope,
        _grant: &'a Erasure,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// The keys of a class's company settings.
pub fn setting_keys(class: &str) -> [String; 3] {
    [
        format!("privacy.retention.{class}.enabled"),
        format!("privacy.retention.{class}.period_days"),
        format!("privacy.retention.{class}.legal_minimum_days"),
    ]
}

/// The settings constraint of every class: a period, when set, is no shorter
/// than the legal minimum or the class floor, and a legal minimum no shorter
/// than the floor. `values` are `[period_days, legal_minimum_days]`.
pub fn period_accepts(values: &[Value], floor: Option<u32>) -> bool {
    let floor = i64::from(floor.unwrap_or(0));
    let (period, minimum) = (
        values.first().and_then(Value::as_i64),
        values.get(1).and_then(Value::as_i64),
    );
    minimum.is_none_or(|m| m >= floor)
        && period.is_none_or(|p| p <= MAX_INTERVAL && p >= floor.max(minimum.unwrap_or(0)))
}

/// Contributes one record class and its three company settings (on/off, the
/// period, the legal minimum) and their constraint. Keys:
/// `privacy.retention.<key>.enabled`, `.period_days`, `.legal_minimum_days`.
///
/// ```rust,ignore
/// bilibi_privacy::record_class! {
///     module: "core/user", key: "core/user.notifications", label: "Notifications",
///     clock_start: "When the notification was sent", action: Purge,
///     business_value: false, floor_days: None, sweeper: &NOTIFICATIONS,
/// }
/// ```
#[macro_export]
macro_rules! record_class {
    (module: $module:literal, key: $key:literal, label: $label:literal, clock_start: $clock:literal,
     action: $action:ident, business_value: $value:expr, floor_days: $floor:expr, sweeper: $sweeper:expr $(,)?) => {
        $crate::__private::inventory::submit! { $crate::__private::Contribution::new($crate::RECORD_CLASSES, $key,
            $crate::__private::Provenance { module: $module, source: file!(), line: line!() },
            &$crate::RecordClass { label: $label, clock_start: $clock, action: $crate::RetentionAction::$action,
                business_value: $value, floor_days: $floor, sweeper: $sweeper }) }
        $crate::__private::inventory::submit! { $crate::__private::Contribution::new($crate::__private::DEFINITIONS,
            concat!("privacy.retention.", $key, ".enabled"),
            $crate::__private::Provenance { module: $module, source: file!(), line: line!() },
            &$crate::__private::Setting::Definition($crate::__private::Definition {
                value_type: $crate::__private::ValueType::Boolean, scopes: &[$crate::__private::ScopeKind::Company],
                default: || $crate::__private::json!(false), nullable: false, encrypted: false, minimum: None, maximum: None, validator: None,
                editor: Some($crate::__private::Editor { group: "Personal data retention", label: concat!($label, ": sweep"),
                    help: concat!("Sweep these records once this company's period has passed, counted from ", $clock, ". Off until turned on."),
                    capability: Some($crate::RETENTION_MANAGE), reveal_duration_ms: 5_000 }),
            })) }
        $crate::__private::inventory::submit! { $crate::__private::Contribution::new($crate::__private::DEFINITIONS,
            concat!("privacy.retention.", $key, ".period_days"),
            $crate::__private::Provenance { module: $module, source: file!(), line: line!() },
            &$crate::__private::Setting::Definition($crate::__private::Definition {
                value_type: $crate::__private::ValueType::Integer, scopes: &[$crate::__private::ScopeKind::Company],
                default: || $crate::__private::Value::Null, nullable: true, encrypted: false, minimum: Some(1.0), maximum: None, validator: None,
                editor: Some($crate::__private::Editor { group: "Personal data retention", label: concat!($label, ": keep for days"),
                    help: "Days to keep these records before the sweep acts. Empty keeps them until you choose otherwise. Never below the legal minimum.",
                    capability: Some($crate::RETENTION_MANAGE), reveal_duration_ms: 5_000 }),
            })) }
        $crate::__private::inventory::submit! { $crate::__private::Contribution::new($crate::__private::DEFINITIONS,
            concat!("privacy.retention.", $key, ".legal_minimum_days"),
            $crate::__private::Provenance { module: $module, source: file!(), line: line!() },
            &$crate::__private::Setting::Definition($crate::__private::Definition {
                value_type: $crate::__private::ValueType::Integer, scopes: &[$crate::__private::ScopeKind::Company],
                default: || $crate::__private::Value::Null, nullable: true, encrypted: false, minimum: Some(1.0), maximum: None, validator: None,
                editor: Some($crate::__private::Editor { group: "Personal data retention", label: concat!($label, ": legal minimum days"),
                    help: "The shortest period the law lets this company keep these records. A shorter period is refused.",
                    capability: Some($crate::RETENTION_MANAGE), reveal_duration_ms: 5_000 }),
            })) }
        $crate::__private::inventory::submit! { $crate::__private::Contribution::new($crate::__private::CONSTRAINTS,
            concat!($key, ".retention_period"),
            $crate::__private::Provenance { module: $module, source: file!(), line: line!() },
            &$crate::__private::Constraint {
                keys: &[concat!("privacy.retention.", $key, ".period_days"), concat!("privacy.retention.", $key, ".legal_minimum_days")],
                accepts: {
                    fn accepts(values: &[$crate::__private::Value]) -> bool {
                        $crate::__private::period_accepts(values, $floor)
                    }
                    accepts
                },
                message: "The period may not be shorter than the legal minimum.",
            }) }
    };
}

/// Boot check of every contribution: named `<module>.<snake_case name>`, a
/// label and clock start, a positive floor, and no purge of records with
/// business value.
pub(crate) fn validate(entries: &[Entry]) -> RegistryResult<()> {
    for entry in entries {
        let class = entry.get::<RecordClass>()?;
        if !bilibi_personal_data::module_key(entry.provenance.module, entry.id)
            || class.label.trim().is_empty()
            || class.clock_start.trim().is_empty()
            || class.floor_days == Some(0)
            || (class.action == RetentionAction::Purge && class.business_value)
        {
            return Err(RegistryError::Contribution(format!(
                "record class {} at {}:{} must be named {}.<snake_case name> with a label and a clock start, and may purge only records with no business value",
                entry.id, entry.provenance.source, entry.provenance.line, entry.provenance.module
            )));
        }
    }
    Ok(())
}

pub(crate) struct Classes {
    by_key: BTreeMap<&'static str, (&'static str, &'static RecordClass)>,
}
impl Classes {
    /// A contributor must depend on `base/privacy` (or be it: the audit
    /// actions class), so the graph shows which modules keep records on a clock.
    pub(crate) fn from_catalog(catalog: &Catalog, modules: &[&Module]) -> RegistryResult<Self> {
        let mut by_key = BTreeMap::new();
        for entry in catalog.entries::<RecordClass>(RECORD_CLASSES)? {
            let module = entry.provenance.module;
            let depends = |m: &&Module| m.id == module && m.dependencies.contains(&"base/privacy");
            if module != "base/privacy" && !modules.iter().any(depends) {
                return Err(RegistryError::Service(format!(
                    "record class {} comes from {module}, which does not depend on base/privacy",
                    entry.id
                )));
            }
            by_key.insert(entry.id, (module, entry.get::<RecordClass>()?));
        }
        Ok(Self { by_key })
    }
}

/// One record class as the retention page and agents read it, with one
/// company's settings.
#[derive(Clone, Debug, Serialize)]
pub struct ClassView {
    pub key: &'static str,
    pub module: &'static str,
    pub label: &'static str,
    pub clock_start: &'static str,
    pub action: RetentionAction,
    pub business_value: bool,
    pub floor_days: Option<u32>,
    /// The company's settings: swept only when on and a period is set.
    pub enabled: bool,
    pub period_days: Option<i64>,
    pub legal_minimum_days: Option<i64>,
    pub last_sweep: Option<SweepView>,
}
#[derive(Clone, Debug, Serialize)]
pub struct SweepView {
    pub id: i64,
    pub company: Option<i64>,
    pub period_days: Option<i32>,
    pub acted: i64,
    pub kept: i64,
    pub started_at: String,
    /// `None` for a run that stopped before it finished.
    pub finished_at: Option<String>,
}

/// One company's settings for one class.
#[derive(Clone, Copy, Debug, Default)]
struct Policy {
    enabled: bool,
    period_days: Option<i64>,
    legal_minimum_days: Option<i64>,
}

const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

impl Privacy {
    async fn policy(
        &self,
        client: &Client,
        scope: &Scope,
        company: OrganisationId,
        class: &str,
    ) -> Result<Policy> {
        let keys = setting_keys(class);
        let names: Vec<&str> = keys.iter().map(String::as_str).collect();
        let mut values = self
            .settings
            .resolve_many(client, scope, Target::Company(company), &names)
            .await?;
        let mut take = |key: &String| values.remove(key).map(|r| r.value).unwrap_or(Value::Null);
        Ok(Policy {
            enabled: take(&keys[0]).as_bool().unwrap_or(false),
            period_days: take(&keys[1]).as_i64(),
            legal_minimum_days: take(&keys[2]).as_i64(),
        })
    }
    /// Every mounted record class with one company's settings (the tenant's
    /// primary company when `company` is `None`) and that company's last sweep. Needs
    /// `privacy.retention.view`. Returns the company shown.
    pub async fn retention_classes(
        &self,
        client: &Client,
        scope: &Scope,
        company: Option<OrganisationId>,
    ) -> Result<(Option<OrganisationId>, Vec<ClassView>)> {
        bilibi_authz::authorize_key(client, scope, RETENTION_VIEW).await?;
        let company = match company {
            Some(company) => Some(company),
            None => self.parties.primary_organisation(client, scope).await?,
        };
        let mut last = BTreeMap::new();
        for row in client
            .query(
                &format!("SELECT DISTINCT ON (class) class,id,company_id,period_days,acted,kept,\
                 to_char(started_at AT TIME ZONE 'UTC',{TIME}),to_char(finished_at AT TIME ZONE 'UTC',{TIME}) \
                 FROM base_privacy_sweeps WHERE tenant_id=$1 AND company_id=$2 ORDER BY class,id DESC"),
                &[&scope.tenant(), &company.map(OrganisationId::get)],
            )
            .await?
        {
            last.insert(
                row.get::<_, String>(0),
                SweepView {
                    id: row.get(1),
                    company: row.get(2),
                    period_days: row.get(3),
                    acted: row.get(4),
                    kept: row.get(5),
                    started_at: row.get(6),
                    finished_at: row.get(7),
                },
            );
        }
        let mut views = Vec::with_capacity(self.classes.by_key.len());
        for (key, (module, class)) in &self.classes.by_key {
            let policy = match company {
                Some(company) => self.policy(client, scope, company, key).await?,
                None => Policy::default(),
            };
            views.push(ClassView {
                key,
                module,
                label: class.label,
                clock_start: class.clock_start,
                action: class.action,
                business_value: class.business_value,
                floor_days: class.floor_days,
                enabled: policy.enabled,
                period_days: policy.period_days,
                legal_minimum_days: policy.legal_minimum_days,
                last_sweep: last.remove(*key),
            });
        }
        Ok((company, views))
    }
    /// The last deferred audit erasure run.
    pub async fn last_evidence_sweep(
        &self,
        client: &Client,
        scope: &Scope,
    ) -> Result<Option<SweepView>> {
        bilibi_authz::authorize_key(client, scope, RETENTION_VIEW).await?;
        Ok(client
            .query_opt(
                &format!("SELECT id,company_id,period_days,acted,kept,to_char(started_at AT TIME ZONE 'UTC',{TIME}),\
                 to_char(finished_at AT TIME ZONE 'UTC',{TIME}) FROM base_privacy_sweeps WHERE tenant_id=$1 AND class=$2 ORDER BY id DESC LIMIT 1"),
                &[&scope.tenant(), &AUDIT_EVIDENCE],
            )
            .await?
            .map(|row| SweepView {
                id: row.get(0),
                company: row.get(1),
                period_days: row.get(2),
                acted: row.get(3),
                kept: row.get(4),
                started_at: row.get(5),
                finished_at: row.get(6),
            }))
    }

    /// Opens a run's summary row in its own transaction.
    async fn open_sweep(
        &self,
        client: &mut Client,
        scope: &Scope,
        class: &'static str,
        company: Option<OrganisationId>,
        period_days: Option<i64>,
    ) -> Result<(i64, Option<String>)> {
        let tenant = scope.tenant();
        let company = company.map(OrganisationId::get);
        let days = period_days.map(|d| d as i32);
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.retention.sweep"))
            .await?;
        let opened = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            &format!("INSERT INTO base_privacy_sweeps(tenant_id,class,company_id,cutoff,period_days) \
                             VALUES($1,$2,$3,clock_timestamp()-make_interval(days => $4::integer),$4) \
                             RETURNING id,to_char(cutoff AT TIME ZONE 'UTC',{TIME})"),
                            &[&tenant, &class, &company, &days],
                        )
                        .await?;
                    let (id, cutoff): (i64, Option<String>) = (row.get(0), row.get(1));
                    Ok((
                        (id, cutoff.clone()),
                        vec![Change {
                            kind: SWEEP_KIND.into(),
                            id,
                            old: json!({}),
                            new: json!({"class": class, "company": company, "cutoff": cutoff, "period_days": days}),
                        }],
                    ))
                })
            })
            .await?;
        tx.commit().await?;
        Ok(opened)
    }
    /// Records a run's totals once, in its own transaction.
    async fn close_sweep(
        &self,
        client: &mut Client,
        scope: &Scope,
        sweep: i64,
        (acted, kept, batches): (i64, i64, i32),
    ) -> Result<()> {
        let tenant = scope.tenant();
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("privacy.retention.sweep"))
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE base_privacy_sweeps SET acted=$3,kept=$4,batches=$5,finished_at=clock_timestamp() WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &sweep, &acted, &kept, &batches],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: SWEEP_KIND.into(),
                        id: sweep,
                        old: json!({"finished": false}),
                        new: json!({"acted": acted, "kept": kept, "batches": batches}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await
    }

    /// One class's run: batches in ID order until the class is done, each
    /// under the hold guard, with one summary for the whole run.
    async fn sweep_class(
        &self,
        db: &mut Db,
        scope: &Scope,
        key: &'static str,
        class: &'static RecordClass,
        companies: &Companies,
        period_days: i64,
        minimum: &Minimum,
    ) -> Result<()> {
        let (sweep, cutoff) = self
            .open_sweep(
                db.get_mut().await?,
                scope,
                key,
                Some(companies.company()),
                Some(period_days),
            )
            .await?;
        let cutoff = cutoff.ok_or(Error::Internal)?;
        let grant = self
            .issuer
            .erasure(scope.tenant(), Cause::Sweep(sweep), None);
        let (mut acted, mut kept, mut batches, mut after, mut cleanup) = (0, 0, 0, 0, Ok(()));
        // A failing batch stops the run, but its summary still closes with
        // what the batches before it did; the run then retries.
        let mut stopped = Ok(());
        loop {
            let batch = async {
                let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
                let result = async {
                    let mut tx = self
                        .boundary
                        .begin(
                            hold_guard.client().await?,
                            scope.mutation_context("privacy.retention.sweep"),
                        )
                        .await?;
                    let mut swept = class
                        .sweeper
                        .sweep(
                            &mut tx, scope, &grant, companies, &cutoff, &holds, after, BATCH,
                        )
                        .await?;
                    let mut step = bilibi_personal_data::Erased {
                        records: std::mem::take(&mut swept.records),
                        ..Default::default()
                    };
                    runner::clear_evidence(&tx, &grant, &mut step, minimum).await?;
                    tx.commit().await?;
                    Ok::<_, Error>(swept)
                }
                .await;
                hold_guard.release().await?;
                result
            }
            .await;
            let swept = match batch {
                Ok(swept) => swept,
                Err(error) => {
                    stopped = Err(error);
                    break;
                }
            };
            cleanup = cleanup.and(
                class
                    .sweeper
                    .after_sweep(db.get_mut().await?, scope, &grant)
                    .await,
            );
            acted += swept.acted;
            kept += swept.kept;
            batches += 1;
            match swept.next {
                Some(next) if next > after => after = next,
                _ => break,
            }
        }
        let closed = self.close_sweep(db.get_mut().await?, scope, sweep, (acted, kept, batches));
        closed.await.and(stopped).and(cleanup)
    }

    /// The deferred audit erasure: evidence kept for its legal minimum whose
    /// minimum has now passed, in batches under the hold guard. A deferral
    /// whose record or person is held stays open and counts as kept.
    async fn sweep_evidence(&self, db: &mut Db, scope: &Scope, minimum: &Minimum) -> Result<()> {
        if bilibi_audit::due_evidence(&**db.get().await?, scope.tenant(), 0, 1)
            .await?
            .is_empty()
        {
            return Ok(());
        }
        let (sweep, _) = self
            .open_sweep(db.get_mut().await?, scope, AUDIT_EVIDENCE, None, None)
            .await?;
        let grant = self
            .issuer
            .erasure(scope.tenant(), Cause::Sweep(sweep), None);
        let (mut acted, mut kept, mut batches, mut after) = (0, 0, 0, 0);
        // As a class run: a failing batch still closes the summary with the
        // counts so far.
        let mut stopped = Ok(());
        loop {
            let batch = async {
                let (holds, mut hold_guard) = Holds::acquire(db, scope, &grant).await?;
                let result = async {
                    let client = hold_guard.client().await?;
                    let due =
                        bilibi_audit::due_evidence(&*client, scope.tenant(), after, BATCH).await?;
                    let Some(last) = due.last().map(|d| d.deferral) else {
                        return Ok::<_, Error>(None);
                    };
                    let persons: Vec<i64> = due.iter().filter_map(|d| d.person).collect();
                    let held_persons = holds.persons(&*client, &grant, &persons).await?;
                    let mut by_kind: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
                    for d in &due {
                        by_kind.entry(d.kind.as_str()).or_default().push(d.id);
                    }
                    let mut held_records = std::collections::BTreeSet::new();
                    for (kind, ids) in &by_kind {
                        for id in holds
                            .records(&*client, &grant, kind, ids)
                            .await?
                            .into_keys()
                        {
                            held_records.insert((*kind, id));
                        }
                    }
                    let free: Vec<i64> = due
                        .iter()
                        .filter(|d| {
                            !d.person.is_some_and(|p| held_persons.contains_key(&p))
                                && !held_records.contains(&(d.kind.as_str(), d.id))
                        })
                        .map(|d| d.deferral)
                        .collect();
                    let held = (due.len() - free.len()) as i64;
                    let mut done = 0;
                    if !free.is_empty() {
                        let tx = self
                            .boundary
                            .begin(
                                client,
                                scope.mutation_context("privacy.retention.audit_evidence"),
                            )
                            .await?;
                        done = bilibi_audit::erase_deferred(&tx, &grant, &free, minimum).await?;
                        tx.commit().await?;
                    }
                    Ok(Some((held, i64::from(done), last, due.len() as i64)))
                }
                .await;
                hold_guard.release().await?;
                result
            }
            .await;
            match batch {
                Ok(Some((held, done, last, seen))) => {
                    kept += held;
                    acted += done;
                    batches += 1;
                    after = last;
                    if seen < BATCH {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    stopped = Err(error);
                    break;
                }
            }
        }
        self.close_sweep(db.get_mut().await?, scope, sweep, (acted, kept, batches))
            .await
            .and(stopped)
    }

    /// Sweeps one tenant as the scheduler: for each company, every class that
    /// company turned on with a period, over that company's records (the
    /// primary company's run also takes records of no company, or of one that
    /// no longer exists); then cleanup that completed erasures still owe, then
    /// due audit evidence.
    async fn sweep_tenant(
        &self,
        db: &mut Db,
        authentication: &Authentication,
        tenant: i64,
    ) -> Result<()> {
        let (scope, minimum, primary, listed, mut failed) = {
            let client = db.get().await?;
            let system =
                SystemScope::rehydrate(&**client, tenant, Some(bilibi_schedule::PRINCIPAL)).await?;
            let scope = authentication.for_system(&**client, &system).await?;
            let minimum = self.evidence_minimum(client, &scope).await?;
            let mut failed = false;
            // A failing read of the companies or of one class's settings skips
            // only that part: owed cleanup and due evidence still run, and the
            // run then fails and retries.
            let primary = match self.parties.primary_organisation(&**client, &scope).await {
                Ok(primary) => primary,
                Err(_) => {
                    failed = true;
                    None
                }
            };
            let mut listed = None;
            if primary.is_some() {
                match self.parties.organisations_in_scope(&**client, &scope).await {
                    Ok(companies) => listed = Some(companies),
                    Err(_) => failed = true,
                }
            }
            (scope, minimum, primary, listed, failed)
        };
        if let (Some(primary), Some(companies)) = (primary, listed) {
            let mut listed: Vec<i64> = companies.iter().map(|company| company.id.get()).collect();
            if !listed.contains(&primary.get()) {
                listed.push(primary.get());
            }
            let live: std::collections::HashSet<i64> = listed.iter().copied().collect();
            let listed: Arc<[i64]> = listed.into();
            for (key, (_, class)) in &self.classes.by_key {
                // The settings exist at company scope only and are off by default,
                // so only a company that turned the class on itself can be due.
                let on = match self
                    .settings
                    .company_values(&**db.get().await?, &scope, &setting_keys(key)[0])
                    .await
                {
                    Ok(on) => on,
                    Err(_) => {
                        failed = true;
                        continue;
                    }
                };
                for (id, _) in on
                    .into_iter()
                    .filter(|(id, value)| *value == Value::Bool(true) && live.contains(id))
                {
                    let company = OrganisationId::new(id).map_err(|_| Error::Internal)?;
                    let companies = Companies {
                        company,
                        primary: company == primary,
                        listed: Arc::clone(&listed),
                    };
                    let policy = match self.policy(&**db.get().await?, &scope, company, key).await {
                        Ok(policy) => policy,
                        Err(_) => {
                            failed = true;
                            continue;
                        }
                    };
                    let Some(days) = policy.period_days.filter(|_| policy.enabled) else {
                        continue;
                    };
                    // A setting saved before its constraint existed still may not shorten the law.
                    if !period_accepts(
                        &[json!(days), json!(policy.legal_minimum_days)],
                        class.floor_days,
                    ) {
                        continue;
                    }
                    failed |= self
                        .sweep_class(db, &scope, key, class, &companies, days, &minimum)
                        .await
                        .is_err();
                }
            }
        }
        // Each part runs although another failed; the run still fails, and retries.
        failed |= self.resume_erasures(db, &scope, &minimum).await.is_err();
        failed |= self.sweep_evidence(db, &scope, &minimum).await.is_err();
        if failed {
            Err(Error::Internal)
        } else {
            Ok(())
        }
    }
}

/// The definition takes no arguments of its own.
pub(crate) fn arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Error::Invalid),
    }
}

/// Active tenants, in ID order.
pub(crate) async fn tenants(client: &Client) -> Result<Vec<i64>> {
    Ok(client
        .query(
            "SELECT id FROM tenants WHERE status='active' AND deleted_at IS NULL ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

pub(crate) struct SweepJob {
    pub(crate) privacy: Arc<Privacy>,
    pub(crate) schedule: Arc<Schedule>,
    pub(crate) authentication: Arc<Authentication>,
}
impl Handler for SweepJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> JobFuture<'a> {
        Box::pin(async move {
            self.schedule
                .run(db, execution, args, async move |db, _| {
                    match self.run(db).await {
                        Ok(()) => Outcome::Completed,
                        Err(_) => Outcome::Retry("retention_sweep_failed"),
                    }
                })
                .await
        })
    }
}
impl SweepJob {
    async fn run(&self, db: &mut Db) -> Result<()> {
        let active = tenants(&**db.get().await?).await?;
        // One tenant's failure does not stop the others; the run retries.
        let mut failed = false;
        for tenant in active {
            failed |= self
                .privacy
                .sweep_tenant(db, &self.authentication, tenant)
                .await
                .is_err();
        }
        if failed {
            Err(Error::Internal)
        } else {
            Ok(())
        }
    }
}

/// Removes expired exports, tenant by tenant, as the scheduler.
pub(crate) struct ExportPurgeJob {
    pub(crate) privacy: Arc<Privacy>,
    pub(crate) schedule: Arc<Schedule>,
    pub(crate) authentication: Arc<Authentication>,
}
impl Handler for ExportPurgeJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> JobFuture<'a> {
        Box::pin(async move {
            self.schedule
                .run(db, execution, args, async move |db, _| {
                    match self.run(db).await {
                        Ok(true) => Outcome::Completed,
                        _ => Outcome::Retry("export_purge_failed"),
                    }
                })
                .await
        })
    }
}
impl ExportPurgeJob {
    async fn run(&self, db: &mut Db) -> Result<bool> {
        let active = tenants(&**db.get().await?).await?;
        let mut whole = true;
        for tenant in active {
            let scope = {
                let client = db.get().await?;
                let system =
                    SystemScope::rehydrate(&**client, tenant, Some(bilibi_schedule::PRINCIPAL))
                        .await?;
                self.authentication.for_system(&**client, &system).await?
            };
            whole &= crate::documents::purge_exports(&self.privacy, db, &scope)
                .await
                .unwrap_or(false);
        }
        Ok(whole)
    }
}
