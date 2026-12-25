//! Several questions in one call: `describe`, `guide` and `read` each take a
//! list, so an AI that needs ten contracts or ten records asks once.
//!
//! Each entry of `results` is what asking for it alone would answer, plus its
//! `index` and `key`. A refused entry carries its own `error` and `next` and
//! stops no other. Both agent doors answer through this module.
use crate::{mcp, Attempt, DoorError, Error, PlannedOperation, Registry, Result};
use bilibi_database::{Db, Error as Backend};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The most entries one call takes.
pub const BATCH_LIMIT: usize = 20;
/// No further read starts once a list has run this long: a read may itself
/// wait up to 25 seconds, and the caller's own request would time out.
const READ_TIME: Duration = Duration::from_secs(15);

/// Why a list was refused, for the field that carries it.
pub fn batch_size_message() -> String {
    format!("must hold 1 to {BATCH_LIMIT} entries")
}

impl Registry {
    /// [`Registry::describe_for_door`] for each of `keys`.
    pub async fn describe_each(
        &self,
        db: &mut Db,
        scope: &Scope,
        keys: &[String],
    ) -> Result<Value> {
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            let answer = match db.get().await {
                Ok(client) => self.describe_for_door(&**client, scope, key).await,
                Err(error) => Err(unavailable(error.into())),
            };
            let attempt = Attempt { key, input: None };
            results.push(
                self.entry(db, scope, scope, results.len(), attempt, answer)
                    .await?,
            );
        }
        Ok(json!({"results": results}))
    }

    /// [`Registry::guide_for_door`] for each of `keys`.
    pub async fn guide_each(&self, db: &mut Db, scope: &Scope, keys: &[String]) -> Result<Value> {
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            let answer = match db.get().await {
                Ok(client) => self.guide_for_door(&**client, scope, key).await,
                Err(error) => Err(unavailable(error.into())),
            };
            let attempt = Attempt { key, input: None };
            results.push(
                self.entry(db, scope, scope, results.len(), attempt, answer)
                    .await?,
            );
        }
        Ok(json!({"results": results}))
    }

    /// [`Registry::read_for_door`] for each of `reads`, in order.
    pub async fn read_each(
        &self,
        db: &mut Db,
        caller: &Scope,
        scope: &Scope,
        reads: &[PlannedOperation],
    ) -> Result<Value> {
        let started = Instant::now();
        let mut results = Vec::with_capacity(reads.len());
        for PlannedOperation { key, input } in reads {
            if started.elapsed() >= READ_TIME {
                results.push(json!({
                    "index": results.len(), "key": key, "error": "not_run",
                    "message": "The reads before this one took too long, so it was not run.",
                    "next": "Send it again in a new call.",
                }));
                continue;
            }
            let answer = self.read_for_door(db, scope, key, input).await;
            let attempt = Attempt {
                key,
                input: Some(input),
            };
            results.push(
                self.entry(db, caller, scope, results.len(), attempt, answer)
                    .await?,
            );
        }
        Ok(json!({"results": results}))
    }

    /// One entry of `results`. A refusal is recorded and guided as it is when
    /// asked alone; only a lost sign-in ends the whole call.
    async fn entry(
        &self,
        db: &mut Db,
        caller: &Scope,
        scope: &Scope,
        index: usize,
        attempt: Attempt<'_>,
        answer: std::result::Result<Value, DoorError>,
    ) -> Result<Value> {
        let mut entry = match answer {
            Ok(answer) => answer,
            Err(DoorError::Other(error @ Error::Backend(Backend::Unauthorized))) => {
                return Err(error)
            }
            Err(error) => {
                let mut body = match error {
                    DoorError::MissingCapability { details, .. } => details.door_error_json(),
                    DoorError::Other(error) => mcp::failure(error),
                };
                crate::refusal::record_body(db, caller, &[attempt.key], &body).await;
                if let Ok(client) = db.get().await {
                    self.guide_refusal(&**client, scope, attempt, &mut body)
                        .await;
                }
                body
            }
        };
        entry["index"] = json!(index);
        entry["key"] = json!(attempt.key);
        Ok(entry)
    }
}

fn unavailable(error: Backend) -> DoorError {
    DoorError::Other(Error::Backend(error))
}
