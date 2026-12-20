//! Daily retention: saved previews first, then whole exchanges past their
//! own, longer keep time.
use crate::contributions::{EXCHANGE_RETENTION_DAYS, RETENTION_DAYS, RETENTION_MAX};
use crate::Integration;
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{
    Execution, Handler, HandlerBinding, HandlerFuture, Outcome, Worker, HANDLERS, WORKERS,
};
use bilibi_schedule::{
    worker, Definition, Misfire, Overlap, Reach, Schedule, DEFINITIONS, EXECUTE,
};
use bilibi_settings::Settings;
use serde_json::{json, Value};
use std::{sync::Arc, time::SystemTime};

const WORKER: &str = "base/integration-payload-retention";
macro_rules! provenance {
    () => {
        Provenance {
            module: "base/integration",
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
inventory::submit! { Contribution::new(WORKERS, WORKER, provenance!(), &Worker { max_attempts: 5, validate: |args| worker::validate(args, no_arguments) }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, provenance!(), &HandlerBinding { service: "base/integration.retention", capability: EXECUTE }) }
inventory::submit! { Contribution::new(bilibi_schedule::DECISIONS, "base/integration-payload-retention", provenance!(), &bilibi_schedule::Decision {
    deletes: "integration message history", periods: &[RETENTION_DAYS, EXCHANGE_RETENTION_DAYS],
}) }
inventory::submit! { Contribution::new(DEFINITIONS, "base/integration-payload-retention", provenance!(), &Definition {
    name: "Prune API exchange payloads and old exchanges", expression: "17 3 * * *", timezone: "Etc/UTC",
    task_name: "Base Integration payload retention", worker: WORKER, args: || json!({}),
    overlap: Overlap::Forbid, misfire: Misfire::Coalesce, reach: Reach::Installation, owner_route: None,
}) }

pub(crate) struct Retention {
    pub integration: Arc<Integration>,
    pub schedule: Arc<Schedule>,
    pub settings: Arc<Settings>,
}
impl Handler for Retention {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            let pruned = async {
                let client = db.get_mut().await?;
                let mut days = [0_i64; 2];
                for (days, key) in days
                    .iter_mut()
                    .zip([RETENTION_DAYS, EXCHANGE_RETENTION_DAYS])
                {
                    *days = self
                        .settings
                        .get_global(&**client, key)
                        .await?
                        .as_i64()
                        .filter(|days| (1..=RETENTION_MAX).contains(days))
                        .ok_or(Error::Invalid)?;
                }
                let now = SystemTime::now();
                self.integration
                    .prune_payloads(client, days[0], now)
                    .await?;
                self.integration.prune_rows(client, days[1], now).await
            }
            .await;
            match pruned {
                Ok(_) => Outcome::Completed,
                Err(_) => Outcome::Retry("integration_store_unavailable"),
            }
        }))
    }
}
