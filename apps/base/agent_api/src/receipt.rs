//! One receipt per plan, or per batch of a review. The plan holds no input
//! values. The commit locks the receipt before running owners and fills it
//! before the same transaction commits, including after a simulation rollback.
//! A daily task deletes unused receipts after one day and saved answers after
//! 30 days.
use crate::{
    plan_work_company::Workplace,
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    review_batches::ReviewCommit,
    Error, Result,
};
use bilibi_database::{Db, Error as Database};
use bilibi_module_registry::{Contribution, Provenance};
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
use std::{collections::HashSet, sync::Arc};
use tokio_postgres::Transaction;

pub(crate) struct Receipt {
    hash: Vec<u8>,
    binding: Vec<u8>,
    cipher: Encryption,
    pub(crate) workplace: Option<Workplace>,
}

pub(crate) struct Saved {
    workplace: Option<Workplace>,
    answer: Value,
    binding: String,
}

fn record_reference(
    authority: &dyn PlanAuthority,
    created: Option<(&str, &str)>,
    result: &Value,
    path: &Value,
) -> Option<Value> {
    if let Some((kind, pointer)) = created {
        let id = match result.pointer(pointer)? {
            Value::Number(number) => number.to_string(),
            Value::String(id) => id.clone(),
            _ => return None,
        };
        return Some(json!({"kind":kind,"id":id}));
    }
    let (kind, id) = authority.record_on_path(path.as_str()?)?;
    Some(json!({"kind":kind,"id":id}))
}

fn contains_restricted_field(value: &Value, fields: &HashSet<String>) -> bool {
    match value {
        Value::Object(object) => {
            let restricted_custom_value = (object.contains_key("value")
                || object.contains_key("values"))
                && object
                    .get("key")
                    .and_then(Value::as_str)
                    .is_some_and(|key| fields.contains(&format!("cf_{key}")));
            restricted_custom_value
                || object.iter().any(|(key, value)| {
                    fields.contains(key) || contains_restricted_field(value, fields)
                })
        }
        Value::Array(items) => items
            .iter()
            .any(|item| contains_restricted_field(item, fields)),
        _ => false,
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
        answer: &Value,
    ) -> Result<()> {
        let sealed = self.cipher.encrypt(answer, &self.binding)?;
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
        let workplace = if let Some(review) = review {
            let agent = scope.agent().ok_or(Error::Forbidden)?;
            tx.query_opt("SELECT card->'workplace' FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND id=$4 AND browser_session_hash=$5 AND erased_at IS NULL AND (status NOT IN ('cancelled','replaced') OR outcome->>'cancelled_by'='upgrade')",
                &[&tenant,&scope.user(),&agent.connection(),&review.id,&agent.browser_session_fingerprint()])
                .await.map_err(Database::from)?.ok_or(Error::Forbidden)?.get(0)
        } else {
            row.get(3)
        };
        let answer = receipt.cipher.decrypt(&sealed, &receipt.binding)?;
        let workplace = Workplace::load(workplace)
            .ok()
            .filter(|w| w.tenant == row.get::<_, i64>(0));
        Ok((
            None,
            Some(Saved {
                workplace,
                answer,
                binding: identity.credential_binding.clone(),
            }),
        ))
    }

    // A waiting retry can see a completed write only after taking the key lock.
    // Release it before starting the consistent snapshot required by Records.
    pub(crate) async fn replay_answer(
        &self,
        client: &mut tokio_postgres::Client,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        saved: Saved,
    ) -> Result<Value> {
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await
            .map_err(Database::from)?;
        let live = self
            .workplace_proof(&tx, async {
                authority.verify(&tx).await.map_err(Error::from)
            })
            .await?;
        if live.credential_binding != saved.binding {
            return Err(Error::Forbidden);
        }
        let mut answer = json!({"replayed": true});
        let Some(workplace) = saved.workplace.filter(|w| w.tenant == live.scope.tenant()) else {
            return Ok(answer);
        };
        let scope = match self
            .workplace_proof(
                &tx,
                self.plan_scope(
                    &tx,
                    &live.scope,
                    &live.scope,
                    operations,
                    crate::plan_work_company::WorkplaceSource::Plan(workplace),
                ),
            )
            .await
        {
            Ok(scope) if scope.current_company() == workplace.company => scope,
            Ok(_)
            | Err(
                Error::Forbidden
                | Error::InvalidInput(_)
                | Error::Backend(Database::Forbidden | Database::Unauthorized),
            ) => return Ok(answer),
            Err(error) => return Err(error),
        };
        answer["tenant_id"] = json!(workplace.tenant);
        answer["work_company_id"] = json!(workplace.company);
        let mut results = Vec::new();
        let mut links = Vec::new();
        let refs: Vec<_> = operations
            .iter()
            .enumerate()
            .filter_map(|(index, op)| {
                if self.registry.operations.get(op.key.as_str())?.output["x-one-time-secret"]
                    == true
                {
                    return None;
                }
                let entry = &saved.answer["results"][index];
                let created = entry["created"]["kind"]
                    .as_str()
                    .zip(entry["created"]["id_pointer"].as_str());
                let reference = record_reference(
                    authority,
                    created,
                    &entry["result"]["result"],
                    &entry["path"],
                )?;
                Some((index, reference))
            })
            .collect();
        if !refs.is_empty() {
            let input = json!({"references": refs.iter().map(|(_, r)| r).collect::<Vec<_>>()});
            let read = match self
                .registry
                .call_in(&tx, &scope, "base.records.resolve", &input)
                .await
            {
                Ok(read) => Some(read),
                Err(
                    Error::Forbidden
                    | Error::UnknownOperation
                    | Error::ChannelNotAllowed
                    | Error::Backend(Database::Forbidden),
                ) => None,
                Err(error) => return Err(error),
            };
            for ((index, reference), record) in refs.iter().zip(
                read.as_ref()
                    .and_then(|read| read["result"]["references"].as_array())
                    .into_iter()
                    .flatten(),
            ) {
                if !record["label"].is_string()
                    || record["id"] != reference["id"]
                    || record["kind"] != reference["kind"]
                {
                    continue;
                }
                let mut result = json!({"index":index,"kind":record["kind"],"id":record["id"]});
                if record["path"].is_string()
                    && record["path"] == saved.answer["results"][*index]["path"]
                {
                    result["path"] = record["path"].clone();
                }
                results.push(result);
            }
        }
        if !results.is_empty() {
            let origin = bilibi_system_instance::Instance::resolve(&self.settings, &tx)
                .await?
                .origin;
            crate::result_page::receipt_links(&tx, self, &scope, &origin, &mut results, &mut links)
                .await?;
            answer["results"] = json!(results);
            if !links.is_empty() {
                answer["links"] = json!(links);
            }
        }
        tx.commit().await.map_err(Database::from)?;
        Ok(answer)
    }

    pub(crate) fn stored_answer(&self, operations: &[PlannedOperation], answer: &Value) -> Value {
        let mut stored = answer.clone();
        for (index, op) in operations.iter().enumerate() {
            if self
                .registry
                .operations
                .get(op.key.as_str())
                .is_some_and(|registered| registered.output["x-one-time-secret"] == true)
            {
                stored["results"][index]["result"]["result"] = json!({"already_saved":true});
            }
        }
        stored
    }

    pub(crate) async fn may_read_review_receipt(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        outcome: &Value,
        origin: &str,
    ) -> Result<bool> {
        let (Some(operations), Some(results)) = (
            outcome["final_operations"].as_array(),
            outcome["results"].as_array(),
        ) else {
            return Ok(false);
        };
        if operations.is_empty() || operations.len() != results.len() {
            return Ok(false);
        }
        let mut references = Vec::new();
        for (step, result) in operations.iter().zip(results) {
            let Some(operation) = step["key"]
                .as_str()
                .and_then(|key| self.registry.operations.get(key))
            else {
                return Ok(false);
            };
            let crate::Handler::SafeWrite(owner) = operation.definition.handler else {
                return Ok(false);
            };
            if !operation.definition.channels.allows(scope.channel()) {
                return Ok(false);
            }
            let input = &step["input"];
            let step_scope = crate::input::step_scope(scope, input);
            match crate::authorize_target(tx, &step_scope, operation.definition.capability, input)
                .await
            {
                Ok(()) => {}
                Err(Database::Forbidden | Database::Unauthorized) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
            let created = owner
                .creates()
                .map(|created| (created.kind, created.id_pointer));
            if let Some(reference) = record_reference(authority, created, result, &result["path"]) {
                if created.is_some() {
                    let destination = record_reference(authority, None, result, &result["path"]);
                    references.extend(destination.filter(|destination| destination != &reference));
                }
                references.push(reference);
            } else if created.is_none() && result["path"].is_string() {
                if let Some(company) = crate::input::explicit_company_id(Some(input)) {
                    references.push(json!({"kind":"company","id":company.to_string()}));
                } else if owner.uses_selected_work_company()
                    || !owner
                        .resolve_page(input, result)
                        .is_some_and(|page| page.id.is_none() && page.params.is_empty())
                {
                    return Ok(false);
                }
            } else {
                return Ok(false);
            }
        }
        let restricted = bilibi_authz::fields::restricted(tx, scope).await?;
        if !restricted.is_empty() {
            let kinds: Vec<_> = references
                .iter()
                .filter_map(|reference| reference["kind"].as_str())
                .collect();
            let aliases = bilibi_authz::fields::withheld_by_record_type(tx, scope, &kinds).await?;
            let fields = restricted
                .into_values()
                .chain(aliases.into_values())
                .flatten()
                .collect();
            if contains_restricted_field(outcome, &fields) {
                return Ok(false);
            }
        }
        for chunk in references.chunks(100) {
            let read = match self
                .registry
                .call_in(
                    tx,
                    scope,
                    "base.records.resolve",
                    &json!({"references":chunk}),
                )
                .await
            {
                Ok(read) => read,
                Err(
                    Error::Forbidden
                    | Error::UnknownOperation
                    | Error::ChannelNotAllowed
                    | Error::Backend(Database::Forbidden | Database::Unauthorized),
                ) => return Ok(false),
                Err(error) => return Err(error),
            };
            let Some(records) = read["result"]["references"].as_array() else {
                return Ok(false);
            };
            if records.len() != chunk.len()
                || !chunk.iter().zip(records).all(|(reference, record)| {
                    record["label"].is_string()
                        && record["id"] == reference["id"]
                        && record["kind"] == reference["kind"]
                })
            {
                return Ok(false);
            }
        }
        let mut checked: Vec<_> = results
            .iter()
            .map(|result| json!({"path": result["path"]}))
            .collect();
        crate::result_page::receipt_links(tx, self, scope, origin, &mut checked, &mut Vec::new())
            .await?;
        Ok(results
            .iter()
            .zip(checked)
            .all(|(stored, checked)| stored["path"] == checked["path"]))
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
