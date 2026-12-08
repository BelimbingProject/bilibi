//! Daily deletion of abuse-count hours older than 30 days.
//!
//! A later abuse write already removes a batch of old hours for that tenant.
//! A form that stops drawing abuse would keep those rows until one did. This
//! schedule visits every active tenant and deletes what is past the keep
//! time, audited the same way as that write. Like every contributed schedule
//! it runs nothing until an operator reviews and enables it.
use crate::{Public, actions::PRINCIPAL};
use bilibi_database::{Change, Context, Db, Error, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{Execution, Handler, HandlerFuture, Outcome};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const SERVICE: &str = "base/public.abuse-sweep";
const WORKER: &str = "base/public-abuse-sweep";
/// The same keep time as the prune a later abuse write does.
const COUNT_DAYS: i32 = 30;
const PRUNE_BATCH: i64 = 100;
/// One run stops after this many batches per tenant and continues next day.
const BATCHES: i32 = 200;
const ABUSE_KIND: &str = "public.abuse";

fn no_arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Error::Invalid),
    }
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/public",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(bilibi_queue::WORKERS, WORKER, provenance!(), &bilibi_queue::Worker {
    max_attempts: 5, validate: |args| bilibi_schedule::worker::validate(args, no_arguments),
}) }
inventory::submit! { Contribution::new(bilibi_queue::HANDLERS, WORKER, provenance!(), &bilibi_queue::HandlerBinding {
    service: SERVICE, capability: bilibi_schedule::EXECUTE,
}) }
inventory::submit! { Contribution::new(bilibi_schedule::DEFINITIONS, WORKER, provenance!(), &bilibi_schedule::Definition {
    name: "Delete old public abuse counts", expression: "17 4 * * *", timezone: "Etc/UTC",
    task_name: "Base Public abuse sweep", worker: WORKER, args: || json!({}),
    overlap: bilibi_schedule::Overlap::Forbid, misfire: bilibi_schedule::Misfire::Coalesce,
    reach: bilibi_schedule::Reach::Installation, owner_route: None,
}) }

pub(crate) struct Sweep {
    pub public: Arc<Public>,
    pub schedule: Arc<bilibi_schedule::Schedule>,
}

impl Handler for Sweep {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            match self.public.prune_abuse(db).await {
                Ok(_) => Outcome::Completed,
                Err(_) => Outcome::Retry("abuse_sweep_failed"),
            }
        }))
    }
}

impl Public {
    /// Deletes abuse-count hours older than 30 days in every active tenant
    /// and answers how many rows went. A second call finds nothing left
    /// within this run's batch cap. A tenant that fails does not stop the
    /// others: the call then answers an error after visiting them all.
    pub async fn prune_abuse(&self, db: &mut Db) -> Result<u64> {
        let tenants: Vec<i64> = {
            let client = db.get().await?;
            client
                .query(
                    "SELECT id FROM tenants WHERE status='active' AND deleted_at IS NULL ORDER BY id",
                    &[],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect()
        };
        let (mut pruned, mut failed) = (0, false);
        for tenant in tenants {
            match self.prune_abuse_tenant(db, tenant).await {
                Ok(count) => pruned += count,
                Err(_) => failed = true,
            }
        }
        if failed {
            Err(Error::Internal)
        } else {
            Ok(pruned)
        }
    }

    async fn prune_abuse_tenant(&self, db: &mut Db, tenant: i64) -> Result<u64> {
        let mut pruned = 0_u64;
        for _ in 0..BATCHES {
            let deleted = self.prune_abuse_batch(db, tenant).await?;
            pruned += deleted;
            if deleted == 0 {
                break;
            }
        }
        Ok(pruned)
    }

    async fn prune_abuse_batch(&self, db: &mut Db, tenant: i64) -> Result<u64> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, PRINCIPAL, "base.public.abuse"),
            )
            .await?;
        // An empty change list is refused, so a tenant with nothing old commits nothing.
        let ids: Vec<i64> = tx
            .sql()
            .query(
                "SELECT id FROM public_abuse_counts WHERE tenant_id=$1 AND hour<now()-make_interval(days => $2) ORDER BY hour LIMIT $3 FOR UPDATE",
                &[&tenant, &COUNT_DAYS, &PRUNE_BATCH],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if ids.is_empty() {
            tx.rollback().await?;
            return Ok(0);
        }
        let deleted = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "DELETE FROM public_abuse_counts WHERE id=ANY($1) RETURNING id,action,subject,to_char(hour AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:00Z')",
                            &[&ids],
                        )
                        .await?;
                    let changes = rows
                        .iter()
                        .map(|row| Change {
                            kind: ABUSE_KIND.into(),
                            id: row.get(0),
                            old: json!({
                                "action": row.get::<_, String>(1),
                                "subject": row.get::<_, String>(2),
                                "hour": row.get::<_, String>(3),
                            }),
                            new: json!({}),
                        })
                        .collect();
                    Ok((rows.len() as u64, changes))
                })
            })
            .await?;
        tx.commit().await?;
        Ok(deleted)
    }
}
