//! Per-tenant scheduled sweep (ADR 17) that marks active documents past their
//! expiry date as `expired`. Each filing company's current date is resolved
//! from `localization.timezone` (falling back to the tenant default, then UTC);
//! every updated document gets one audited `core.document.document` change.
use crate::{
    contributions::{ACTIVE, EXPIRED},
    store, MODULE, RECORD,
};
use bilibi_database::{Change, Db, Error, Result};
use bilibi_datetime::{DEFAULT_TIMEZONE, TIMEZONE_KEY};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{
    Execution, Handler, HandlerBinding, HandlerFuture, Outcome, Worker, CAPABILITY_POLICIES,
    HANDLERS, WORKERS,
};
use bilibi_schedule::{
    worker, Definition, Misfire, Overlap, Reach, Schedule, DEFINITIONS, EXECUTE, TENANT_POLICY,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use jiff::{civil::Date, Timestamp};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

pub(crate) const HANDLER: &str = "core/document.expiry";
/// The schedule definition key for the hourly per-tenant expiry sweep.
pub const SCHEDULE: &str = "core/document.expiry";
const WORKER: &str = "core/document-expiry";
const BATCH: i64 = 200;
const BATCHES: usize = 25;

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

fn no_arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Error::Invalid),
    }
}

inventory::submit! { Contribution::new(WORKERS, WORKER, provenance!(), &Worker { max_attempts: 3, validate: |args| worker::validate(args, no_arguments), on_ai_tenant_off: bilibi_queue::OnAiTenantOff::Finish }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, provenance!(), &HandlerBinding { service: HANDLER, capability: EXECUTE }) }
inventory::submit! { Contribution::new(CAPABILITY_POLICIES, WORKER, provenance!(), &TENANT_POLICY) }
inventory::submit! { Contribution::new(DEFINITIONS, SCHEDULE, provenance!(), &Definition {
    name: "Mark expired documents",
    expression: "0 * * * *",
    timezone: "Etc/UTC",
    task_name: "Document expiry",
    worker: WORKER,
    args: || json!({}),
    overlap: Overlap::Forbid,
    misfire: Misfire::Coalesce,
    reach: Reach::EachTenant,
    owner_route: Some("/documents"),
}) }

pub(crate) struct Sweep {
    pub schedule: Arc<Schedule>,
    pub settings: Arc<Settings>,
}

impl Handler for Sweep {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            match self.sweep(db, execution).await {
                Ok(()) => Outcome::Completed,
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: document expiry sweep: {error}"
                    );
                    Outcome::Retry("document_expiry_unavailable")
                }
            }
        }))
    }
}

impl Sweep {
    /// Resolves `today` in the filing company's timezone, falling back to the
    /// tenant timezone and then `Etc/UTC` when the company is unreadable or
    /// its stored zone is invalid. Never uses `Target::User` because system
    /// principals hold no user scope.
    async fn company_today(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        now: Timestamp,
        company_id: i64,
        cache: &mut HashMap<i64, Date>,
    ) -> Result<Date> {
        if let Some(today) = cache.get(&company_id) {
            return Ok(*today);
        }
        let org_id = OrganisationId::new(company_id).map_err(|_| Error::Internal)?;
        let zone = match self
            .settings
            .get(client, scope, Target::Company(org_id), TIMEZONE_KEY)
            .await
        {
            Ok(found) => found
                .value
                .as_str()
                .filter(|z| bilibi_datetime::valid_timezone(z))
                .map(str::to_owned),
            Err(Error::Forbidden | Error::NotFound | Error::Invalid) => None,
            Err(error) => return Err(error),
        };
        let zone = match zone {
            Some(zone) => zone,
            None => match self
                .settings
                .get(client, scope, Target::Tenant, TIMEZONE_KEY)
                .await
            {
                Ok(found) => found
                    .value
                    .as_str()
                    .filter(|z| bilibi_datetime::valid_timezone(z))
                    .unwrap_or(DEFAULT_TIMEZONE)
                    .to_owned(),
                Err(Error::Forbidden | Error::NotFound | Error::Invalid) => {
                    DEFAULT_TIMEZONE.to_owned()
                }
                Err(error) => return Err(error),
            },
        };
        let today = now.in_tz(&zone).map_err(|_| Error::Internal)?.date();
        cache.insert(company_id, today);
        Ok(today)
    }

    async fn sweep(&self, db: &mut Db, execution: &Execution) -> Result<()> {
        let scope = execution.scope().ok_or(Error::Internal)?.clone();
        let tenant = execution.tenant();
        let now = Timestamp::now();
        // Bound the scan to UTC tomorrow so every IANA zone (up to UTC+14) is
        // included while skipping documents far in the future.
        let max_candidate_date = now
            .in_tz(DEFAULT_TIMEZONE)
            .map_err(|_| Error::Internal)?
            .date()
            .tomorrow()
            .map_err(|_| Error::Internal)?
            .to_string();
        let mut cursor: Option<(String, i64)> = None;
        let mut company_today = HashMap::new();

        let mut processed = 0;
        loop {
            let batch_limit = BATCH.min(BATCH * BATCHES as i64 - processed);
            let (due_ids, full) = {
                let client = db.get().await?;
                let (cursor_date, cursor_id) = match &cursor {
                    Some((date, id)) => (Some(date.as_str()), Some(*id)),
                    None => (None, None),
                };
                let rows = client
                    .query(
                        "SELECT d.id, d.company_id, d.expires_on::text
                         FROM core_documents d
                         WHERE d.tenant_id = $1
                           AND d.deleting_at IS NULL
                           AND d.status = $2
                           AND d.expires_on IS NOT NULL
                           AND d.expires_on <= $3::text::date
                           AND ($4::text IS NULL OR (d.expires_on, d.id) > ($4::text::date, $5))
                         ORDER BY d.expires_on, d.id
                         LIMIT $6",
                        &[
                            &tenant,
                            &ACTIVE,
                            &max_candidate_date,
                            &cursor_date,
                            &cursor_id,
                            &batch_limit,
                        ],
                    )
                    .await?;
                let full = rows.len() as i64 == batch_limit;
                let mut due_ids = Vec::new();
                for row in &rows {
                    let id: i64 = row.get(0);
                    let company_id: i64 = row.get(1);
                    let expires_str: String = row.get(2);
                    cursor = Some((expires_str.clone(), id));
                    let expires_on: Date = expires_str.parse().map_err(|_| Error::Internal)?;
                    let today = self
                        .company_today(&**client, &scope, now, company_id, &mut company_today)
                        .await?;
                    if expires_on < today {
                        due_ids.push(id);
                    }
                }
                (due_ids, full)
            };
            db.release();
            if due_ids.is_empty() && !full {
                break;
            }

            if !due_ids.is_empty() {
                let client = db.get_mut().await?;
                let mut tx = execution
                    .begin(&mut *client, "core.document.expiry")
                    .await?;
                let locked = tx
                    .sql()
                    .query(
                        &format!(
                            "SELECT {} FROM core_documents d
                             WHERE d.tenant_id = $1
                               AND d.id = ANY($2)
                               AND d.deleting_at IS NULL
                               AND d.status = $3
                               AND d.expires_on IS NOT NULL
                             ORDER BY d.id
                             FOR UPDATE SKIP LOCKED",
                            store::COLUMNS
                        ),
                        &[&tenant, &due_ids, &ACTIVE],
                    )
                    .await?;
                let mut to_expire = Vec::new();
                for row in &locked {
                    let doc = store::from_row(row)?;
                    if doc.expires_on.is_some_and(|on| {
                        company_today.get(&doc.company_id).is_some_and(|t| on < *t)
                    }) {
                        to_expire.push(doc);
                    }
                }
                if to_expire.is_empty() {
                    tx.rollback().await?;
                } else {
                    let count = to_expire.len() as i64;
                    tx.mutate(move |sql| {
                        Box::pin(async move {
                            let mut changes = Vec::with_capacity(to_expire.len());
                            for before in to_expire {
                                let row = sql
                                    .query_one(
                                        &format!(
                                            "UPDATE core_documents d
                                             SET status = $3, version = d.version + 1, updated_at = now()
                                             WHERE d.tenant_id = $1 AND d.id = $2
                                             RETURNING {}",
                                            store::COLUMNS
                                        ),
                                        &[&tenant, &before.id, &EXPIRED],
                                    )
                                    .await?;
                                let after = store::from_row(&row)?;
                                changes.push(Change {
                                    kind: RECORD.into(),
                                    id: after.id,
                                    old: store::audit_values(&before),
                                    new: store::audit_values(&after),
                                });
                            }
                            Ok(((), changes))
                        })
                    })
                    .await?;
                    tx.commit().await?;
                    processed += count;
                }
                db.release();
            }

            if !full || processed == BATCH * BATCHES as i64 {
                break;
            }
        }
        Ok(())
    }
}
