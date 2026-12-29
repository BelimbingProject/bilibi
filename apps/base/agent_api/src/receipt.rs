//! One receipt per plan or review batch. It holds a fingerprint of the
//! request and encrypts any declared preview facts until save. Commit locks
//! the receipt before running owners and fills it in the same transaction,
//! including after a simulation rollback.
//! A daily task deletes unused receipts after one day and saved answers after
//! 30 days.
use crate::{
    plan_work_company::{Workplace, WorkplaceSource},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    review_batches::ReviewCommit,
    review_binding::Bindings,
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
use std::{collections::BTreeMap, sync::Arc};
use tokio_postgres::Transaction;

pub(crate) struct Receipt {
    hash: Vec<u8>,
    binding: Vec<u8>,
    cipher: Encryption,
    pub(crate) workplace: Option<Workplace>,
    pub(crate) reviewed: Bindings,
}

pub(crate) struct Saved {
    review: Option<String>,
    workplace: Option<Workplace>,
    answer: Value,
    binding: String,
}

pub(crate) fn written_record(
    authority: &dyn PlanAuthority,
    registry: &crate::Registry,
    step: &crate::result_page::CommittedStep<'_>,
    changes: &[(String, i64)],
) -> Option<(String, i64)> {
    let reference = if let Some(created) = step.owner.creates() {
        let id = step.output.pointer(created.id_pointer)?;
        (
            created.kind,
            id.as_i64().or_else(|| id.as_str()?.parse().ok())?,
        )
    } else {
        let (_, path) = crate::result_page::declared_page(&registry.routes, step)?;
        let (kind, id) = authority.record_on_path(&path)?;
        (kind, id.parse().ok()?)
    };
    changes
        .iter()
        .find(|(kind, id)| kind.as_str() == reference.0 && *id == reference.1)
        .cloned()
}

pub(crate) fn review_record(item: &Value) -> Option<(usize, Workplace, Value)> {
    let workplace = Workplace::load(item.get("workplace").cloned()).ok()?;
    let index = usize::try_from(item["step"].as_u64()?).ok()?;
    let kind = item["kind"].as_str()?;
    let id = item["id"].as_i64().filter(|id| *id > 0)?;
    Some((index, workplace, json!({"kind":kind,"id":id.to_string()})))
}

fn record_reference(authority: &dyn PlanAuthority, entry: &Value) -> Option<Value> {
    if let (Some(kind), Some(pointer)) = (
        entry["created"]["kind"].as_str(),
        entry["created"]["id_pointer"].as_str(),
    ) {
        let id = match entry["result"]["result"].pointer(pointer)? {
            Value::Number(number) => number.to_string(),
            Value::String(id) => id.clone(),
            _ => return None,
        };
        return Some(json!({"kind":kind,"id":id}));
    }
    let (kind, id) = authority.record_on_path(entry["path"].as_str()?)?;
    Some(json!({"kind":kind,"id":id}))
}

fn mismatch() -> Error {
    crate::invalid(
        "request_key",
        "Check the tenant and whether the write was already saved. If it was not, plan again.",
    )
}

fn batch_key(
    id: &str,
    session: &[u8],
    rows: Option<&[usize]>,
    browser: bool,
    encoded: &str,
    check: Option<&str>,
) -> String {
    let context = json!(["review", id, session, rows, browser]);
    Sha256::new()
        .chain_update(context.to_string())
        .chain_update(check.unwrap_or_default())
        .chain_update(if rows.is_none() { encoded } else { "" })
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn batch_hash(key: &str) -> Vec<u8> {
    Sha256::new()
        .chain_update(b"review:")
        .chain_update(key)
        .finalize()
        .to_vec()
}

// Compare against the original retry binding without exposing that binding,
// copying inputs to the outcome call or storing another digest on the review.
fn submission_digest(binding: &[u8]) -> String {
    Sha256::digest(binding)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) async fn submission(
    tx: &Transaction<'_>,
    identity: &PlanIdentity,
    scope: &Scope,
    id: &str,
    rows: &[usize],
    browser: bool,
    encoded: &str,
    reviewed: &Bindings,
) -> Result<Value> {
    let session = identity
        .scope
        .agent()
        .and_then(|agent| agent.browser_session_fingerprint())
        .ok_or(Error::Forbidden)?;
    // Two tabs can check identical inputs against different live facts.
    // Keep those checks independent, even if the older one finishes last.
    let check = (!reviewed.is_empty()).then(|| uuid::Uuid::new_v4().simple().to_string());
    let key = batch_key(id, session, Some(rows), browser, "", check.as_deref());
    let mut receipt = Receipt::new(&key, identity, encoded)?;
    let mut submission =
        json!({"rows":rows,"browser":browser,"digest":submission_digest(&receipt.binding)});
    if let Some(check) = check {
        receipt.hash = batch_hash(&key);
        receipt.insert(tx, scope, reviewed).await?;
        submission["check"] = json!(check);
    }
    Ok(submission)
}

pub(crate) async fn matches_submission(
    tx: &Transaction<'_>,
    tenant: i64,
    id: &str,
    session: &[u8],
    submission: &Value,
    saved: &std::collections::BTreeSet<usize>,
) -> Result<bool> {
    let rows: Vec<usize> =
        serde_json::from_value(submission["rows"].clone()).map_err(|_| Error::Forbidden)?;
    if rows.is_empty() || rows.len() > crate::review::MAX_REVIEW_ENTRIES {
        return Err(Error::Forbidden);
    }
    if !rows.iter().any(|row| saved.contains(row)) {
        return Ok(true);
    }
    let browser = submission["browser"].as_bool().ok_or(Error::Forbidden)?;
    let key = batch_key(
        id,
        session,
        Some(&rows),
        browser,
        "",
        submission["check"].as_str(),
    );
    let row = tx.query_opt(
        "SELECT binding FROM base_agent_api_commits WHERE tenant_id=$1 AND request_hash=$2 AND answer IS NOT NULL",
        &[&tenant, &batch_hash(&key)],
    ).await.map_err(Database::from)?;
    Ok(row.is_some_and(|row| submission["digest"] == submission_digest(row.get::<_, &[u8]>(0))))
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
            reviewed: Bindings::new(),
        })
    }

    pub(crate) async fn issue(
        tx: &Transaction<'_>,
        identity: &PlanIdentity,
        encoded: &str,
        scope: &Scope,
        reviewed: &Bindings,
    ) -> Result<String> {
        let key = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let receipt = Self::new(&key, identity, encoded)?;
        receipt.insert(tx, scope, reviewed).await?;
        Ok(key)
    }

    async fn insert(&self, tx: &Transaction<'_>, scope: &Scope, reviewed: &Bindings) -> Result<()> {
        let sealed = if reviewed.is_empty() {
            None
        } else {
            Some(self.cipher.encrypt(&json!(reviewed), &self.binding)?)
        };
        tx.execute(
            "INSERT INTO base_agent_api_commits(tenant_id,request_hash,binding,workplace,review_bindings) VALUES($1,$2,$3,$4,$5)",
            &[&scope.tenant(), &self.hash, &self.binding, &json!(Workplace::capture(scope)), &sealed],
        )
        .await
        .map_err(Database::from)?;
        Ok(())
    }

    pub(crate) async fn save(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        answer: &Value,
    ) -> Result<()> {
        let sealed = self.cipher.encrypt(answer, &self.binding)?;
        let rows = tx.execute("UPDATE base_agent_api_commits SET answer=$4,workplace=$5,review_bindings=NULL,answered_at=clock_timestamp() WHERE tenant_id=$1 AND request_hash=$2 AND binding=$3 AND answer IS NULL",
            &[&scope.tenant(), &self.hash, &self.binding, &sealed, &json!(Workplace::capture(scope))]).await.map_err(Database::from)?;
        if rows != 1 {
            return Err(Database::Conflict.into());
        }
        Ok(())
    }
}

// A denied read omits a link. A failed query must abort the entire lookup
// so the caller can retry it with a fresh transaction.
fn receipt_access<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(
            Error::Forbidden
            | Error::InvalidInput(_)
            | Error::Backend(Database::Forbidden | Database::Unauthorized),
        ) => Ok(None),
        Err(error) => Err(error),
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
            if review.check.is_some() && review.selection.rows.is_none() {
                return Err(crate::invalid(
                    "review_rows",
                    "Send the positions of the checked rows.",
                ));
            }
            // A review can contain several independent, even identical, rows.
            // Clients without row indices identify a batch by its exact input.
            let agent = scope.agent().ok_or(Error::Forbidden)?;
            let session = agent
                .browser_session_fingerprint()
                .ok_or(Error::Forbidden)?;
            batch = batch_key(
                review.selection.id,
                session,
                review.selection.rows,
                review.selection.trusted_card,
                encoded,
                review.check,
            );
            &batch
        } else if let Some(key) = key {
            key
        } else {
            return Ok((None, None));
        };
        let mut receipt = Receipt::new(key, identity, encoded)?;
        if review.is_some() {
            receipt.hash = batch_hash(key);
        }
        let tenant = identity.scope.tenant();
        let unbound_batch = review.is_some_and(|review| review.check.is_none());
        if unbound_batch && lock {
            tx.execute("INSERT INTO base_agent_api_commits(tenant_id,request_hash,binding) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                &[&tenant,&receipt.hash,&receipt.binding]).await.map_err(Database::from)?;
        }
        // The key finds the tenant it was planned in: the write may since have
        // moved the connection to another one.
        let sql = if lock {
            "SELECT tenant_id,binding,answer,workplace,review_bindings FROM base_agent_api_commits WHERE request_hash=$1 FOR UPDATE"
        } else {
            "SELECT tenant_id,binding,answer,workplace,review_bindings FROM base_agent_api_commits WHERE request_hash=$1"
        };
        let row = tx
            .query_opt(sql, &[&receipt.hash])
            .await
            .map_err(Database::from)?;
        let Some(row) = row else {
            if unbound_batch && !lock {
                // Preflight must also refuse a missing check before staging.
                return Ok((Some(receipt), None));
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
            if let Some(sealed) = row.get::<_, Option<Value>>(4) {
                let values = receipt.cipher.decrypt(&sealed, &receipt.binding)?;
                receipt.reviewed = serde_json::from_value(values).map_err(|_| mismatch())?;
            }
            if !unbound_batch {
                receipt.workplace = Some(Workplace::load(row.get(3))?);
            }
            return Ok((Some(receipt), None));
        };
        let answer = receipt.cipher.decrypt(&sealed, &receipt.binding)?;
        let workplace = Workplace::load(row.get(3))
            .ok()
            .filter(|w| w.tenant == row.get::<_, i64>(0));
        Ok((
            None,
            Some(Saved {
                review: review.map(|r| r.selection.id.to_owned()),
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
        let result = self.replay_in(&tx, authority, operations, saved).await;
        crate::finish_read_transaction(tx, &result).await?;
        result
    }

    async fn replay_in(
        &self,
        tx: &Transaction<'_>,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        saved: Saved,
    ) -> Result<Value> {
        let live = self
            .workplace_proof(tx, async {
                authority.verify(tx).await.map_err(Error::from)
            })
            .await?;
        if live.credential_binding != saved.binding {
            return Err(Error::Forbidden);
        }
        // Use the live holder in the same snapshot as the record reads.
        // The encrypted retry receipt names positions, never a second copy
        // of the records which could outlive erasure of the review.
        let mut records = BTreeMap::new();
        if let Some(id) = &saved.review {
            let agent = live.scope.agent().ok_or(Error::Forbidden)?;
            let session = agent
                .browser_session_fingerprint()
                .ok_or(Error::Forbidden)?;
            let row = tx.query_opt(
                "SELECT record_refs FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND id=$4 AND browser_session_hash=$5 AND erased_at IS NULL AND status <> 'replaced'",
                &[&live.scope.tenant(), &live.scope.user(), &agent.connection(), id, &session],
            ).await.map_err(Database::from)?.ok_or(Error::Forbidden)?;
            let refs: Value = row.get(0);
            for item in refs.as_array().into_iter().flatten() {
                if let Some((index, workplace, reference)) = review_record(item) {
                    records.insert(index, (workplace, reference));
                }
            }
        }
        let mut answer = json!({"replayed": true});
        let Some(workplace) = saved.workplace.filter(|w| w.tenant == live.scope.tenant()) else {
            return Ok(answer);
        };
        let (results, links) = if saved.review.is_some() {
            if self
                .receipt_scope(tx, &live.scope, workplace, &[])
                .await?
                .is_some()
            {
                answer["tenant_id"] = json!(workplace.tenant);
                answer["work_company_id"] = json!(workplace.company);
            }
            let refs = operations.iter().enumerate().filter_map(|(index, op)| {
                if self.registry.operations.get(op.key.as_str())?.output["x-one-time-secret"]
                    == true
                {
                    return None;
                }
                let row = usize::try_from(saved.answer["review_rows"][index].as_u64()?).ok()?;
                let (workplace, reference) = records.remove(&row)?;
                Some((index, workplace, reference))
            });
            self.resolve_review_receipt(tx, &live.scope, refs, false)
                .await?
        } else {
            let Some(scope) = self
                .receipt_scope(tx, &live.scope, workplace, operations)
                .await?
            else {
                return Ok(answer);
            };
            answer["tenant_id"] = json!(workplace.tenant);
            answer["work_company_id"] = json!(workplace.company);
            let refs: Vec<_> = operations
                .iter()
                .enumerate()
                .filter_map(|(index, op)| {
                    if self.registry.operations.get(op.key.as_str())?.output["x-one-time-secret"]
                        == true
                    {
                        return None;
                    }
                    let reference = record_reference(authority, &saved.answer["results"][index])?;
                    Some((index, reference))
                })
                .collect();
            self.resolve_receipt(tx, &scope, &refs, saved.answer.get("results"), false)
                .await?
        };
        if !results.is_empty() {
            answer["results"] = json!(results);
        }
        if !links.is_empty() {
            answer["next"] = json!(crate::result_page::next_instruction(&links));
            answer["links"] = json!(links);
        }
        Ok(answer)
    }

    async fn receipt_scope(
        &self,
        tx: &Transaction<'_>,
        live: &Scope,
        workplace: Workplace,
        operations: &[PlannedOperation],
    ) -> Result<Option<Scope>> {
        if workplace.tenant != live.tenant() {
            return Ok(None);
        }
        let source = WorkplaceSource::Plan(workplace);
        let scope = self
            .workplace_proof(tx, self.plan_scope(tx, live, live, operations, source))
            .await;
        Ok(receipt_access(scope)?.filter(|scope| scope.current_company() == workplace.company))
    }

    pub(crate) async fn resolve_review_receipt(
        &self,
        tx: &Transaction<'_>,
        live: &Scope,
        refs: impl Iterator<Item = (usize, Workplace, Value)>,
        browser_labels: bool,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (index, workplace, reference) in refs {
            if workplace.tenant == live.tenant() {
                groups
                    .entry(workplace.company)
                    .or_default()
                    .push((index, reference));
            }
        }
        let mut results = Vec::new();
        let mut links = Vec::new();
        for (company, group) in groups {
            let workplace = Workplace {
                tenant: live.tenant(),
                company,
            };
            let Some(scope) = self.receipt_scope(tx, live, workplace, &[]).await? else {
                continue;
            };
            let Some((group_results, group_links)) = receipt_access(
                self.resolve_receipt(tx, &scope, &group, None, browser_labels)
                    .await,
            )?
            else {
                continue;
            };
            results.extend(group_results);
            for link in group_links {
                if !links.contains(&link) {
                    links.push(link);
                }
            }
        }
        results.sort_by_key(|record| record["index"].as_u64());
        Ok((results, links))
    }

    /// Resolve only the exact saved record. A merge can redirect a reference
    /// to a different ID. Ordinary plan receipts also pin the original page.
    pub(crate) async fn resolve_receipt(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        refs: &[(usize, Value)],
        original: Option<&Value>,
        browser_labels: bool,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut results = Vec::new();
        let mut links = Vec::new();
        for group in refs.chunks(100) {
            let input = json!({"references": group.iter().map(|(_, r)| r).collect::<Vec<_>>()});
            let read = match self
                .registry
                .call_in(tx, scope, "base.records.resolve", &input)
                .await
            {
                Ok(read) => read,
                Err(
                    Error::Forbidden
                    | Error::UnknownOperation
                    | Error::ChannelNotAllowed
                    | Error::Backend(Database::Forbidden),
                ) => continue,
                Err(error) => return Err(error),
            };
            let Some(records) = read["result"]["references"].as_array() else {
                continue;
            };
            for ((index, reference), record) in group.iter().zip(records) {
                if !record["label"].is_string()
                    || record["id"] != reference["id"]
                    || record["kind"] != reference["kind"]
                {
                    continue;
                }
                let mut result = json!({"index":index,"kind":record["kind"],"id":record["id"]});
                if record["path"].is_string()
                    && original.is_none_or(|items| record["path"] == items[*index]["path"])
                {
                    result["path"] = record["path"].clone();
                    if browser_labels {
                        result["label"] = record["label"].clone();
                    }
                }
                results.push(result);
            }
        }
        if !results.is_empty() {
            let origin = bilibi_system_instance::Instance::resolve(&self.settings, tx)
                .await?
                .origin;
            crate::result_page::receipt_links(tx, self, scope, &origin, &mut results, &mut links)
                .await?;
        }
        Ok((results, links))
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
