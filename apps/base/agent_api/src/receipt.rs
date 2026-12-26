//! One receipt per plan, or per batch of a review. The plan holds no input
//! values. The commit locks the receipt before running owners and fills it
//! before the same transaction commits, including after a simulation rollback.
//! A daily task deletes unused receipts after one day and saved answers after
//! 30 days.
use crate::{
    plan_work_company::Workplace,
    plans::{PlanIdentity, Plans},
    review_batches::ReviewCommit,
    Error, Result,
};
use bilibi_database::{Db, Error as Database};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_queue::{
    Execution, Handler, HandlerBinding, HandlerFuture, Outcome, Worker, HANDLERS, WORKERS,
};
use bilibi_schedule::{
    worker, Definition, Misfire, Overlap, Reach, Schedule, DEFINITIONS, EXECUTE,
};
use bilibi_settings::Encryption;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio_postgres::Transaction;

pub(crate) struct Receipt {
    hash: Vec<u8>,
    binding: Vec<u8>,
    cipher: Encryption,
    pub(crate) workplace: Option<Workplace>,
}

pub(crate) struct Saved {
    pub(crate) workplace: Option<Workplace>,
    pub(crate) refs: Value,
}

pub(crate) fn record_reference(step: usize, entry: &Value) -> Option<Value> {
    if let (Some(kind), Some(pointer)) = (
        entry["created"]["kind"].as_str(),
        entry["created"]["id_pointer"].as_str(),
    ) {
        let id = entry["result"]["result"].pointer(pointer)?;
        let id = match id {
            Value::Number(number) => number.to_string(),
            Value::String(id) => id.clone(),
            _ => return None,
        };
        Some(json!({"step":step,"kind":kind,"id":id}))
    } else {
        let path = entry["path"]
            .as_str()
            .filter(|path| path.len() <= 512 && !path.contains(['?', '#']))?;
        Some(json!({"step":step,"path":path}))
    }
}

fn mismatch() -> Error {
    crate::invalid(
        "request_key",
        "Check the tenant and whether the write was already saved. If it was not, plan again.",
    )
}

impl Receipt {
    fn new(key: &str, identity: &PlanIdentity, encoded: &str) -> Result<Self> {
        let cipher = Encryption::from_hex(Some(key));
        if !cipher.available() {
            return Err(mismatch());
        }
        let binding = Sha256::new()
            .chain_update(key)
            .chain_update(json!([identity.credential_binding, encoded]).to_string())
            .finalize()
            .to_vec();
        Ok(Self {
            hash: Sha256::digest(key).to_vec(),
            binding,
            cipher,
            workplace: None,
        })
    }

    pub(crate) async fn issue(
        tx: &Transaction<'_>,
        identity: &PlanIdentity,
        encoded: &str,
        scope: &Scope,
    ) -> Result<String> {
        let key = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let receipt = Self::new(&key, identity, encoded)?;
        tx.execute(
            "INSERT INTO base_agent_api_commits(tenant_id,request_hash,binding,workplace) VALUES($1,$2,$3,$4)",
            &[&identity.scope.tenant(), &receipt.hash, &receipt.binding, &json!(Workplace::capture(scope))],
        )
        .await
        .map_err(Database::from)?;
        Ok(key)
    }

    pub(crate) async fn save(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        refs: &[Value],
    ) -> Result<()> {
        let saved = json!({"work_company_id": scope.current_company(), "refs": refs});
        let sealed = self.cipher.encrypt(&saved, &self.binding)?;
        let rows = tx.execute("UPDATE base_agent_api_commits SET answer=$4,answered_at=clock_timestamp() WHERE tenant_id=$1 AND request_hash=$2 AND binding=$3 AND answer IS NULL",
            &[&scope.tenant(), &self.hash, &self.binding, &sealed]).await.map_err(Database::from)?;
        if rows != 1 {
            return Err(Database::Conflict.into());
        }
        Ok(())
    }
}

impl Plans {
    pub(crate) async fn receipt(
        &self,
        tx: &Transaction<'_>,
        identity: &PlanIdentity,
        scope: &Scope,
        encoded: &str,
        key: Option<&str>,
        review: Option<&ReviewCommit<'_>>,
        lock: bool,
    ) -> Result<(Option<Receipt>, Option<Saved>)> {
        let batch;
        let key = if let Some(review) = review {
            // A review can contain several independent, even identical, rows.
            // Clients without row indices identify a batch by its exact input.
            let agent = scope.agent().ok_or(Error::Forbidden)?;
            let session = agent
                .browser_session_fingerprint()
                .ok_or(Error::Forbidden)?;
            let context = json!([
                "review",
                review.id,
                session,
                review.rows,
                review.trusted_card
            ]);
            batch = Sha256::new()
                .chain_update(context.to_string())
                .chain_update(if review.rows.is_none() { encoded } else { "" })
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            &batch
        } else if let Some(key) = key {
            key
        } else {
            return Ok((None, None));
        };
        let mut receipt = Receipt::new(key, identity, encoded)?;
        if review.is_some() {
            receipt.hash = Sha256::new()
                .chain_update(b"review:")
                .chain_update(key)
                .finalize()
                .to_vec();
        }
        let tenant = identity.scope.tenant();
        if review.is_some() && lock {
            tx.execute("INSERT INTO base_agent_api_commits(tenant_id,request_hash,binding) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                &[&tenant,&receipt.hash,&receipt.binding]).await.map_err(Database::from)?;
        }
        // The key finds the tenant it was planned in: the write may since have
        // moved the connection to another one.
        let sql = if lock {
            "SELECT tenant_id,binding,answer,workplace FROM base_agent_api_commits WHERE request_hash=$1 FOR UPDATE"
        } else {
            "SELECT tenant_id,binding,answer,workplace FROM base_agent_api_commits WHERE request_hash=$1"
        };
        let row = tx
            .query_opt(sql, &[&receipt.hash])
            .await
            .map_err(Database::from)?;
        let Some(row) = row else {
            if review.is_some() && !lock {
                return Ok((None, None));
            }
            return Err(mismatch());
        };
        if row.get::<_, Vec<u8>>(1) != receipt.binding {
            return Err(if review.is_some() {
                Error::Forbidden
            } else {
                mismatch()
            });
        }
        let Some(sealed) = row.get::<_, Option<Value>>(2) else {
            if row.get::<_, i64>(0) != tenant {
                return Err(mismatch());
            }
            if review.is_none() {
                receipt.workplace = Some(Workplace::load(row.get(3))?);
            }
            return Ok((Some(receipt), None));
        };
        if let Some(review) = review {
            let agent = scope.agent().ok_or(Error::Forbidden)?;
            if tx.query_opt("SELECT 1 FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND id=$4 AND browser_session_hash=$5 AND erased_at IS NULL AND (status NOT IN ('cancelled','replaced') OR outcome->>'cancelled_by'='upgrade')",
                &[&tenant,&scope.user(),&agent.connection(),&review.id,&agent.browser_session_fingerprint()])
                .await.map_err(Database::from)?.is_none() {
                return Err(Error::Forbidden);
            }
        }
        let saved = receipt.cipher.decrypt(&sealed, &receipt.binding)?;
        let tenant = row.get(0);
        let workplace = if let Some(company) = saved.get("work_company_id") {
            if company.is_null() {
                Some(Workplace {
                    tenant,
                    company: None,
                })
            } else {
                company
                    .as_i64()
                    .and_then(|id| OrganisationId::new(id).ok())
                    .map(|company| Workplace {
                        tenant,
                        company: Some(company),
                    })
            }
        } else {
            Workplace::load(row.get(3)).ok()
        };
        Ok((
            None,
            Some(Saved {
                workplace,
                refs: saved["refs"].clone(),
            }),
        ))
    }
}

const PURGE: &str = "base/agent_api-receipt-purge";
pub(crate) const PURGE_SERVICE: &str = "base/agent_api.receipt_purge";
macro_rules! provenance {
    () => {
        Provenance {
            module: "base/agent_api",
            source: file!(),
            line: line!(),
        }
    };
}

fn no_arguments(args: Value) -> bilibi_database::Result<Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Database::Invalid),
    }
}
inventory::submit! { Contribution::new(WORKERS, PURGE, provenance!(), &Worker { max_attempts: 5, validate: |args| worker::validate(args, no_arguments) }) }
inventory::submit! { Contribution::new(HANDLERS, PURGE, provenance!(), &HandlerBinding { service: PURGE_SERVICE, capability: EXECUTE }) }
inventory::submit! { Contribution::new(DEFINITIONS, PURGE, provenance!(), &Definition {
    name: "Prune old agent request receipts", expression: "23 3 * * *", timezone: "Etc/UTC",
    task_name: "Base Agent API receipt retention", worker: PURGE, args: || json!({}),
    overlap: Overlap::Forbid, misfire: Misfire::Coalesce, reach: Reach::Installation, owner_route: None,
}) }

pub(crate) struct Purge {
    pub schedule: Arc<Schedule>,
}
impl Handler for Purge {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            let pruned = async {
                let client = db.get().await?;
                client
                    .execute(
                        "DELETE FROM base_agent_api_commits WHERE (answered_at IS NULL AND created_at < clock_timestamp() - interval '1 day') OR answered_at < clock_timestamp() - interval '30 days'",
                        &[],
                    )
                    .await?;
                Ok::<_, Database>(())
            }
            .await;
            match pruned {
                Ok(()) => Outcome::Completed,
                Err(_) => Outcome::Retry("agent_receipt_store_unavailable"),
            }
        }))
    }
}
