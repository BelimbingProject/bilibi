//! Personal-data retention and erasure for `base_agent_api_reviews`.
//!
//! Receipt-retention contract:
//! - While pending (`open`, `refused`), a review keeps `card`,
//!   `original_operations`, and any partial `committed_batches`.
//! - When terminal (`saved`, `edited_and_saved`, `cancelled`, `uncertain`,
//!   `replaced`), `card`, `original_operations`, and `committed_batches` are
//!   cleared. New receipts retain only row references and status. Older
//!   outcomes may still contain operations and results and need erasure.
//! - On privacy erasure, confirmed reviews matching the subject's identifiers
//!   are cancelled (if pending) and redacted through the `base/agent_api.reviews`
//!   store; unheld erased Companies also scrub their copied fields (including
//!   `metadata`) from `card`, `original_operations`, `committed_batches`, and
//!   `outcome` via [`crate::Reviews::erase_company_reviews_in`].
use crate::Reviews;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_personal_data::{
    Action, Candidate, Disclosure, Erased, Erasure, Exported, Handler, HandlerFuture, Holds, Kept,
    KindCount, Located, PersonalData, RecordKind, Subject, ERASED, MAX_CANDIDATES, PERSONAL_DATA,
    RECORD_KINDS,
};
use bilibi_tenancy::Scope;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Client;

pub(crate) const KIND: &str = "base/agent_api.review";

const COMPANY_ERASED_FIELDS: [&str; 12] = [
    "email",
    "phone",
    "tax_id",
    "legal_name",
    "registration_number",
    "website",
    "metadata",
    "scope_activities",
    "custom_fields",
    "custom",
    "name",
    "code",
];

const TEXT: &str = "concat_ws(' ',card::text,original_operations::text,committed_batches::text,coalesce(outcome::text,''))";

fn matching() -> String {
    format!(
        "tenant_id=$1 AND erased_at IS NULL AND ({TEXT} ILIKE ANY($2) OR regexp_replace({TEXT},'[^0-9]','','g') LIKE ANY($3))"
    )
}

pub struct ErasedCompany {
    pub id: i64,
    pub sole_proprietorship: bool,
    pub clear_email: bool,
    pub clear_phone: bool,
}

#[derive(Deserialize)]
struct RecordRef {
    step: usize,
    // A saved row may have no associated record.
    #[serde(default)]
    kind: String,
    #[serde(default)]
    id: i64,
}

impl Reviews {
    /// Scrubs or cancels reviews holding copies of confirmed, unheld Companies
    /// inside the caller's erasure transaction. Returns `Conflict` on lock
    /// contention so the erasure job retries.
    pub async fn erase_company_reviews_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        grant: &Erasure,
        companies: &[ErasedCompany],
    ) -> Result<()> {
        grant.check(scope)?;
        if companies.is_empty() {
            return Ok(());
        }
        let tenant = scope.tenant();
        if tx.context().tenant != tenant {
            return Err(Error::Forbidden);
        }
        let mut by_id: BTreeMap<i64, &ErasedCompany> = BTreeMap::new();
        let mut ref_probes = Vec::with_capacity(companies.len());
        let mut op_probes = Vec::with_capacity(companies.len() * 2);
        for company in companies {
            by_id.insert(company.id, company);
            ref_probes.push(json!([{"kind": "company", "id": company.id}]));
            op_probes.push(json!([{"input": {"company_id": company.id}}]));
            op_probes.push(json!([{"input": {"id": company.id}}]));
        }
        let rows = tx
            .sql()
            .query(
                "SELECT seq,id,status,card,original_operations,committed_batches,outcome,record_refs \
                 FROM base_agent_api_reviews \
                 WHERE tenant_id=$1 AND erased_at IS NULL \
                   AND (record_refs @> ANY($2::jsonb[]) OR original_operations @> ANY($3::jsonb[]) OR coalesce(outcome->'final_operations','[]'::jsonb) @> ANY($3::jsonb[])) \
                 ORDER BY seq FOR UPDATE NOWAIT",
                &[&tenant, &ref_probes, &op_probes],
            )
            .await
            .map_err(|error| {
                let error = Error::from(error);
                if error.is_retryable_lock_contention() {
                    Error::Conflict
                } else {
                    error
                }
            })?;
        if rows.is_empty() {
            return Ok(());
        }
        let mut updates = Vec::new();
        let mut cancelled_ids = Vec::new();
        for row in rows {
            let seq: i64 = row.get(0);
            let review_id: String = row.get(1);
            let status: String = row.get(2);
            let mut card: Value = row.get(3);
            let mut original: Value = row.get(4);
            let mut batches: Value = row.get(5);
            let mut outcome: Option<Value> = row.get(6);
            let mut refs_val: Value = row.get(7);
            let refs: Vec<RecordRef> = serde_json::from_value(refs_val.clone()).unwrap_or_default();
            let pending = matches!(status.as_str(), "open" | "refused");

            let matched = matched_companies(&refs, &original, &batches, outcome.as_ref(), &by_id);
            if matched.companies.is_empty() {
                continue;
            }
            let any_sole = matched
                .companies
                .iter()
                .any(|id| by_id.get(id).is_some_and(|c| c.sole_proprietorship));
            if pending && any_sole {
                cancelled_ids.push(review_id.clone());
                updates.push((
                    seq,
                    review_id,
                    true,
                    json!({}),
                    json!([]),
                    json!([]),
                    Some(json!({"reason": ERASED})),
                    refs_val,
                    true,
                ));
                continue;
            }
            let mut changed = false;
            // A mixed receipt can stay readable for its other rows.
            for item in refs_val.as_array_mut().into_iter().flatten() {
                if item["kind"] == "company"
                    && item["id"]
                        .as_i64()
                        .and_then(|id| by_id.get(&id))
                        .is_some_and(|c| c.sole_proprietorship)
                {
                    if let Some(fields) = item.as_object_mut() {
                        changed |= fields.remove("workplace").is_some();
                    }
                }
            }
            changed |= scrub_operations_array(&mut original, &matched.draft_steps, &by_id);
            changed |= scrub_card(&mut card, &matched.draft_steps, &by_id);
            changed |= scrub_batches(&mut batches, &matched.committed_steps, &by_id);
            if let Some(outcome_obj) = outcome.as_mut() {
                changed |= scrub_outcome(outcome_obj, &matched, &by_id);
            }
            let fully_erased = review_fully_erased(
                &refs,
                &card,
                &original,
                &batches,
                outcome.as_ref(),
                &matched,
                &by_id,
            );
            // A minimal receipt has no copied fields to scrub. Erasure
            // still withdraws access to its record references.
            if !changed && !fully_erased {
                continue;
            }
            updates.push((
                seq,
                review_id,
                false,
                card,
                original,
                batches,
                outcome,
                refs_val,
                fully_erased,
            ));
        }
        if updates.is_empty() {
            return Ok(());
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::with_capacity(updates.len());
                for (seq, review_id, cancel, card, original, batches, outcome, refs_val, mark_erased) in
                    updates
                {
                    sql.execute(
                        "UPDATE base_agent_api_reviews \
                         SET status=CASE WHEN $3 THEN 'cancelled' ELSE status END, \
                             ended_at=CASE WHEN $3 THEN coalesce(ended_at,clock_timestamp()) ELSE ended_at END, \
                             card=$4,original_operations=$5,committed_batches=$6,outcome=$7,record_refs=$9, \
                             erased_at=CASE WHEN $8 THEN coalesce(erased_at,clock_timestamp()) ELSE erased_at END \
                         WHERE tenant_id=$1 AND id=$2",
                        &[
                            &tenant,
                            &review_id,
                            &cancel,
                            &card,
                            &original,
                            &batches,
                            &outcome,
                            &mark_erased,
                            &refs_val,
                        ],
                    )
                    .await?;
                    changes.push(Change {
                        kind: KIND.into(),
                        id: seq,
                        old: json!({"review": "kept"}),
                        new: json!({"erased": true}),
                    });
                }
                Ok(((), changes))
            })
        })
        .await?;
        if !cancelled_ids.is_empty() {
            let changed = self.changed.clone();
            tx.after_commit(move || {
                for review_id in cancelled_ids {
                    let _ = changed.send(review_id);
                }
            });
        }
        Ok(())
    }
}

fn is_erased_sole(company: Option<&ErasedCompany>) -> bool {
    company.is_some_and(|c| c.sole_proprietorship)
}

fn all_erased_sole_ops_and_results(
    ops: Option<&Vec<Value>>,
    results: Option<&Vec<Value>>,
    step_at: impl Fn(usize) -> Option<i64>,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> bool {
    let ops_ok = ops.is_none_or(|items| {
        items
            .iter()
            .enumerate()
            .all(|(i, op)| is_erased_sole(op_target_company(op, step_at(i), by_id)))
    });
    let results_ok = results.is_none_or(|items| {
        items.iter().enumerate().all(|(i, res)| {
            if res.is_null() {
                return ops.is_some_and(|items| {
                    items
                        .get(i)
                        .is_some_and(|op| is_erased_sole(op_target_company(op, step_at(i), by_id)))
                });
            }
            is_erased_sole(result_target_company(
                ops.and_then(|items| items.get(i)),
                res,
                step_at(i),
                by_id,
            ))
        })
    });
    ops_ok && results_ok
}

fn review_fully_erased(
    refs: &[RecordRef],
    card: &Value,
    original: &Value,
    batches: &Value,
    outcome: Option<&Value>,
    matched: &MatchedCompanies,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> bool {
    let any_sole = matched
        .companies
        .iter()
        .any(|id| by_id.get(id).is_some_and(|c| c.sole_proprietorship));
    if !any_sole {
        return false;
    }
    if !refs
        .iter()
        .all(|r| r.kind == "company" && is_erased_sole(by_id.get(&r.id).copied()))
    {
        return false;
    }
    if !all_erased_sole_ops_and_results(
        original.as_array(),
        None,
        |i| matched.draft_steps.get(&i).copied(),
        by_id,
    ) {
        return false;
    }
    if let Some(entries) = card.get("entries").and_then(Value::as_array) {
        if !(0..entries.len()).all(|i| {
            is_erased_sole(
                matched
                    .draft_steps
                    .get(&i)
                    .and_then(|id| by_id.get(id).copied()),
            )
        }) {
            return false;
        }
    }
    if !all_erased_sole_ops_and_results(
        card.get("operations").and_then(Value::as_array),
        None,
        |i| matched.draft_steps.get(&i).copied(),
        by_id,
    ) {
        return false;
    }
    if let Some(list) = batches.as_array() {
        for batch in list {
            let rows = batch_rows(batch);
            if !all_erased_sole_ops_and_results(
                batch.get("operations").and_then(Value::as_array),
                batch.get("results").and_then(Value::as_array),
                |pos| {
                    rows.get(pos)
                        .and_then(|step| matched.committed_steps.get(step).copied())
                },
                by_id,
            ) {
                return false;
            }
        }
    }
    if let Some(outcome_obj) = outcome {
        if !all_erased_sole_ops_and_results(
            outcome_obj
                .get("final_operations")
                .and_then(Value::as_array),
            outcome_obj.get("results").and_then(Value::as_array),
            |i| matched.outcome_steps.get(&i).copied(),
            by_id,
        ) {
            return false;
        }
    }
    true
}

struct MatchedCompanies {
    draft_steps: BTreeMap<usize, i64>,
    committed_steps: BTreeMap<usize, i64>,
    outcome_steps: BTreeMap<usize, i64>,
    companies: BTreeSet<i64>,
}

fn is_company_op(op: &Value) -> bool {
    op["key"].as_str().is_some_and(is_company_key)
}

/// Whether an operation key acts on one Company, so its input `company_id`
/// or `id` and its result's `company_id` or `/record/id` name that Company.
/// Reference types, relationships and relationship roles live under
/// `core.company.` but their ids name other records.
pub(crate) fn is_company_key(key: &str) -> bool {
    key.starts_with("core.company.")
        && ![
            "core.company.reference_type.",
            "core.company.relationship.",
            "core.company.relationship_role.",
        ]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

fn op_company_id(op: &Value) -> Option<i64> {
    is_company_op(op)
        .then(|| {
            op["input"]
                .get("company_id")
                .or_else(|| op["input"].get("id"))
                .and_then(Value::as_i64)
        })
        .flatten()
}

fn result_company_id(mut value: &Value) -> Option<i64> {
    while let Some(inner) = value.get("result") {
        value = inner;
    }
    value
        .pointer("/record/id")
        .or_else(|| value.get("company_id"))
        .and_then(Value::as_i64)
}

fn batch_rows(batch: &Value) -> Vec<usize> {
    batch
        .get("rows")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_u64().and_then(|n| usize::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default()
}

fn matched_companies(
    refs: &[RecordRef],
    original: &Value,
    batches: &Value,
    outcome: Option<&Value>,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> MatchedCompanies {
    let mut committed_steps = BTreeMap::new();
    let mut outcome_steps = BTreeMap::new();
    let mut companies = BTreeSet::new();
    for r in refs {
        if r.kind == "company" && by_id.contains_key(&r.id) {
            committed_steps.insert(r.step, r.id);
            companies.insert(r.id);
        }
    }
    if let Some(list) = batches.as_array() {
        for batch in list {
            let rows = batch_rows(batch);
            let ops = batch.get("operations").and_then(Value::as_array);
            let results = batch.get("results").and_then(Value::as_array);
            for (pos, &step) in rows.iter().enumerate() {
                let op = ops.and_then(|items| items.get(pos));
                if let Some(explicit_id) = op.and_then(op_company_id) {
                    if by_id.contains_key(&explicit_id) {
                        committed_steps.entry(step).or_insert(explicit_id);
                        companies.insert(explicit_id);
                    }
                    continue;
                }
                if op.is_none_or(is_company_op) {
                    if let Some(id) = results
                        .and_then(|items| items.get(pos))
                        .and_then(result_company_id)
                        .filter(|id| by_id.contains_key(id))
                    {
                        committed_steps.entry(step).or_insert(id);
                        companies.insert(id);
                    }
                }
            }
        }
    }
    let mut draft_steps = committed_steps.clone();
    if let Some(ops) = original.as_array() {
        for (index, op) in ops.iter().enumerate() {
            if let Some(id) = op_company_id(op).filter(|id| by_id.contains_key(id)) {
                draft_steps.entry(index).or_insert(id);
                companies.insert(id);
            }
        }
    }
    let final_ops = outcome.and_then(|o| o.get("final_operations").and_then(Value::as_array));
    let results = outcome.and_then(|o| o.get("results").and_then(Value::as_array));
    let final_rows = outcome.and_then(|o| o.get("final_rows").and_then(Value::as_array));
    let outcome_len = final_ops
        .map_or(0, Vec::len)
        .max(results.map_or(0, Vec::len))
        .max(final_rows.map_or(0, Vec::len));
    for index in 0..outcome_len {
        let op = final_ops.and_then(|ops| ops.get(index));
        if let Some(explicit_id) = op.and_then(op_company_id) {
            if by_id.contains_key(&explicit_id) {
                outcome_steps.entry(index).or_insert(explicit_id);
                companies.insert(explicit_id);
            }
            continue;
        }
        if op.is_none_or(is_company_op) {
            if let Some(id) = results
                .and_then(|items| items.get(index))
                .and_then(result_company_id)
                .filter(|id| by_id.contains_key(id))
            {
                outcome_steps.entry(index).or_insert(id);
                companies.insert(id);
            } else if let Some(id) = final_rows
                .and_then(|rows| rows.get(index))
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|step| committed_steps.get(&step).copied())
            {
                outcome_steps.entry(index).or_insert(id);
                companies.insert(id);
            }
        }
    }
    MatchedCompanies {
        draft_steps,
        committed_steps,
        outcome_steps,
        companies,
    }
}

fn scrub_company_object(
    object: &mut serde_json::Map<String, Value>,
    company: &ErasedCompany,
) -> bool {
    let mut changed = false;
    let mut clear_key = |key: &str| {
        if let Some(slot) = object.get_mut(key) {
            if *slot != json!(ERASED) && !slot.is_null() {
                *slot = json!(ERASED);
                changed = true;
            }
        }
    };
    if company.sole_proprietorship {
        for key in COMPANY_ERASED_FIELDS {
            clear_key(key);
        }
        if let Some(Value::Object(fields)) = object.get_mut("fields") {
            changed |= scrub_company_object(fields, company);
        }
    } else {
        if company.clear_email {
            clear_key("email");
        }
        if company.clear_phone {
            clear_key("phone");
        }
        if let Some(Value::Object(fields)) = object.get_mut("fields") {
            changed |= scrub_company_object(fields, company);
        }
    }
    changed
}

fn op_target_company<'a>(
    op: &Value,
    step_company: Option<i64>,
    by_id: &'a BTreeMap<i64, &ErasedCompany>,
) -> Option<&'a ErasedCompany> {
    match op_company_id(op) {
        Some(id) => by_id.get(&id).copied(),
        None => is_company_op(op)
            .then_some(step_company)
            .flatten()
            .and_then(|id| by_id.get(&id).copied()),
    }
}

fn result_target_company<'a>(
    op: Option<&Value>,
    result: &Value,
    step_company: Option<i64>,
    by_id: &'a BTreeMap<i64, &ErasedCompany>,
) -> Option<&'a ErasedCompany> {
    if let Some(op) = op {
        if !is_company_op(op) {
            return None;
        }
        if let Some(id) = op_company_id(op) {
            return by_id.get(&id).copied();
        }
    }
    result_company_id(result)
        .or(step_company)
        .and_then(|id| by_id.get(&id).copied())
}

fn scrub_operations_array(
    value: &mut Value,
    steps: &BTreeMap<usize, i64>,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> bool {
    let Some(items) = value.as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for (index, item) in items.iter_mut().enumerate() {
        let Some(company) = op_target_company(item, steps.get(&index).copied(), by_id) else {
            continue;
        };
        if let Some(Value::Object(input)) = item.get_mut("input") {
            changed |= scrub_company_object(input, company);
        }
    }
    changed
}

fn scrub_card(
    card: &mut Value,
    draft_steps: &BTreeMap<usize, i64>,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> bool {
    let mut changed = false;
    if let Some(entries) = card.get_mut("entries").and_then(Value::as_array_mut) {
        for (index, entry) in entries.iter_mut().enumerate() {
            let Some(company) = draft_steps.get(&index).and_then(|id| by_id.get(id)) else {
                continue;
            };
            if let Some(obj) = entry.as_object_mut() {
                changed |= scrub_company_object(obj, company);
            }
        }
    }
    if let Some(ops) = card.get_mut("operations") {
        changed |= scrub_operations_array(ops, draft_steps, by_id);
    }
    changed
}

fn scrub_batches(
    batches: &mut Value,
    committed_steps: &BTreeMap<usize, i64>,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> bool {
    let Some(list) = batches.as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for batch in list {
        let rows = batch_rows(batch);
        let ops_snapshot = batch
            .get("operations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(ops) = batch.get_mut("operations").and_then(Value::as_array_mut) {
            for (pos, op) in ops.iter_mut().enumerate() {
                let step_company = rows
                    .get(pos)
                    .and_then(|step| committed_steps.get(step).copied());
                if let Some(company) = op_target_company(op, step_company, by_id) {
                    if let Some(Value::Object(input)) = op.get_mut("input") {
                        changed |= scrub_company_object(input, company);
                    }
                }
            }
        }
        if let Some(results) = batch.get_mut("results").and_then(Value::as_array_mut) {
            for (pos, result) in results.iter_mut().enumerate() {
                let step_company = rows
                    .get(pos)
                    .and_then(|step| committed_steps.get(step).copied());
                if let Some(company) =
                    result_target_company(ops_snapshot.get(pos), result, step_company, by_id)
                {
                    changed |= scrub_result_value(result, company);
                }
            }
        }
    }
    changed
}

fn scrub_result_value(result: &mut Value, company: &ErasedCompany) -> bool {
    let mut changed = false;
    if let Some(inner) = result.get_mut("result") {
        changed |= scrub_result_value(inner, company);
    } else if let Some(Value::Object(record)) = result.get_mut("record") {
        changed |= scrub_company_object(record, company);
    } else if let Some(obj) = result.as_object_mut() {
        changed |= scrub_company_object(obj, company);
    }
    changed
}

fn scrub_outcome(
    outcome: &mut Value,
    matched: &MatchedCompanies,
    by_id: &BTreeMap<i64, &ErasedCompany>,
) -> bool {
    let mut changed = false;
    let any_sole = matched
        .companies
        .iter()
        .any(|id| by_id.get(id).is_some_and(|c| c.sole_proprietorship));
    if any_sole {
        if let Some(slot) = outcome.get_mut("summary") {
            if *slot != json!(ERASED) && !slot.is_null() {
                *slot = json!(ERASED);
                changed = true;
            }
        }
    }
    let final_ops_snapshot = outcome
        .get("final_operations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(final_ops) = outcome.get_mut("final_operations") {
        changed |= scrub_operations_array(final_ops, &matched.outcome_steps, by_id);
    }
    if let Some(results) = outcome.get_mut("results").and_then(Value::as_array_mut) {
        for (index, result) in results.iter_mut().enumerate() {
            let step_company = matched.outcome_steps.get(&index).copied();
            if let Some(company) =
                result_target_company(final_ops_snapshot.get(index), result, step_company, by_id)
            {
                changed |= scrub_result_value(result, company);
            }
        }
    }
    if outcome.get("refusal").is_some_and(|v| *v != json!(ERASED)) {
        outcome["refusal"] = json!(ERASED);
        changed = true;
    }
    changed
}

struct ReviewsStore;
static REVIEWS_STORE: ReviewsStore = ReviewsStore;

impl Handler for ReviewsStore {
    fn locate<'a>(
        &'a self,
        client: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
    ) -> HandlerFuture<'a, Located> {
        Box::pin(async move {
            let client = client.client();
            let (emails, phones) = subject.patterns();
            if emails.is_empty() && phones.is_empty() {
                return Ok(Located::default());
            }
            let count: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM base_agent_api_reviews WHERE {}",
                        matching()
                    ),
                    &[&scope.tenant(), &emails, &phones],
                )
                .await?
                .get(0);
            let rows = client
                .query(
                    &format!(
                        "SELECT seq,status,coalesce(card#>>'{{operation,title}}','AI review'),to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') \
                         FROM base_agent_api_reviews WHERE {} ORDER BY seq LIMIT $4",
                        matching()
                    ),
                    &[&scope.tenant(), &emails, &phones, &(MAX_CANDIDATES as i64 + 1)],
                )
                .await?;
            let candidates = rows
                .iter()
                .take(MAX_CANDIDATES)
                .map(|row| Candidate {
                    kind: KIND.into(),
                    id: row.get::<_, i64>(0).to_string(),
                    summary: format!(
                        "AI review {} ({}): {}, {} UTC",
                        row.get::<_, i64>(0),
                        row.get::<_, String>(1),
                        row.get::<_, String>(2),
                        row.get::<_, String>(3)
                    ),
                })
                .collect();
            Ok(Located {
                kinds: vec![KindCount {
                    kind: KIND.into(),
                    by_person: 0,
                    by_identifier: count,
                }],
                candidates,
                truncated: rows.len() > MAX_CANDIDATES,
            })
        })
    }

    fn export<'a>(
        &'a self,
        client: &'a Client,
        scope: &'a Scope,
        subject: &'a Subject,
        grant: &'a Disclosure,
    ) -> HandlerFuture<'a, Exported> {
        Box::pin(async move {
            grant.check_subject(scope, subject)?;
            let ids = subject.confirmed_ids(KIND);
            if ids.is_empty() {
                return Ok(Exported::default());
            }
            let rows = client
                .query(
                    "SELECT seq,status,created_at::text,ended_at::text,card,original_operations,committed_batches,outcome \
                     FROM base_agent_api_reviews WHERE tenant_id=$1 AND seq=ANY($2) ORDER BY seq",
                    &[&scope.tenant(), &ids],
                )
                .await?;
            let reviews: Vec<Value> = rows
                .iter()
                .map(|row| {
                    json!({
                        "review_number": row.get::<_, i64>(0),
                        "status": row.get::<_, String>(1),
                        "created_at": row.get::<_, String>(2),
                        "ended_at": row.get::<_, Option<String>>(3),
                        "card": row.get::<_, Value>(4),
                        "original_operations": row.get::<_, Value>(5),
                        "committed_batches": row.get::<_, Value>(6),
                        "outcome": row.get::<_, Option<Value>>(7),
                    })
                })
                .collect();
            Ok(Exported {
                records: json!({"ai_reviews": reviews}),
                files: Vec::new(),
            })
        })
    }

    fn erase<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        grant: &'a Erasure,
        holds: &'a Holds,
    ) -> HandlerFuture<'a, Erased> {
        Box::pin(async move {
            grant.check_subject(scope, subject)?;
            let mut erased = Erased::default();
            let ids = subject.confirmed_ids(KIND);
            if ids.is_empty() {
                return Ok(erased);
            }
            let tenant = scope.tenant();
            let rows: Vec<i64> = tx
                .sql()
                .query(
                    "SELECT seq FROM base_agent_api_reviews WHERE tenant_id=$1 AND seq=ANY($2) AND erased_at IS NULL ORDER BY seq FOR UPDATE",
                    &[&tenant, &ids],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            let held = holds.records(tx.sql(), grant, KIND, &rows).await?;
            let mut erase = Vec::new();
            for seq in rows {
                match held.get(&seq) {
                    Some(hold) => erased.kept.push(Kept::held(KIND, seq, *hold)),
                    None => erase.push(seq),
                }
            }
            if erase.is_empty() {
                return Ok(erased);
            }
            let count = erase.len() as i64;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "UPDATE base_agent_api_reviews \
                             SET status=CASE WHEN status IN ('open','refused') THEN 'cancelled' ELSE status END, \
                                 ended_at=CASE WHEN status IN ('open','refused') THEN clock_timestamp() ELSE ended_at END, \
                                 card='{}'::jsonb,original_operations='[]'::jsonb,committed_batches='[]'::jsonb, \
                                 outcome=CASE WHEN outcome IS NULL AND status NOT IN ('open','refused') THEN NULL \
                                              ELSE jsonb_build_object('reason',$3::text,'summary',jsonb_build_object('erased',true)) END, \
                                 erased_at=clock_timestamp() \
                             WHERE tenant_id=$1 AND seq=ANY($2) RETURNING seq",
                            &[&tenant, &erase, &ERASED],
                        )
                        .await?;
                    let changes = rows
                        .iter()
                        .map(|row| Change {
                            kind: KIND.into(),
                            id: row.get(0),
                            old: json!({"review": "kept"}),
                            new: json!({"erased": true}),
                        })
                        .collect();
                    Ok(((), changes))
                })
            })
            .await?;
            erased.count(KIND, Action::Anonymised, count);
            Ok(erased)
        })
    }
}

inventory::submit! { Contribution::new(PERSONAL_DATA, "base/agent_api.reviews",
Provenance { module: "base/agent_api", source: file!(), line: line!() },
&PersonalData { label: "AI review drafts and saved reviews", kinds: &[KIND], person_subjects: &[], handler: &REVIEWS_STORE }) }
inventory::submit! { Contribution::new(RECORD_KINDS, "base/agent_api.review",
Provenance { module: "base/agent_api", source: file!(), line: line!() },
&RecordKind { kind: KIND, fields: &[], subject_identifier: false, person: false }) }
