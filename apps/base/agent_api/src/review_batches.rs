//! Review batch arbitration, replay prevention, scoped linked-Company
//! matching, and literal-JSON safe-integer checks.
use crate::{
    plans::{CommitReview, PlannedOperation},
    review::valid_review_id,
    Error, Handler, Registry, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tokio_postgres::Transaction;

const MAX_SAFE_JSON_INT: i64 = 9_007_199_254_740_991;

pub(crate) struct ReviewCommit<'a> {
    pub id: &'a str,
    pub trusted_card: bool,
    pub rows: Option<&'a [usize]>,
}

pub(crate) struct ClaimedBatch {
    pub review: CommitReview,
    pub row_indices: Vec<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CommittedBatch {
    operations: Vec<PlannedOperation>,
    #[serde(default)]
    results: Vec<Value>,
    rows: Vec<usize>,
}

pub(crate) fn check_literal_json_safe_integers(
    schema: &Value,
    value: &Value,
    path: &str,
) -> Result<()> {
    fn walk_literal(value: &Value, path: &str) -> Result<()> {
        match value {
            Value::Number(number) => {
                let unsafe_int = number
                    .as_i64()
                    .is_some_and(|n| !(-MAX_SAFE_JSON_INT..=MAX_SAFE_JSON_INT).contains(&n))
                    || number
                        .as_u64()
                        .is_some_and(|n| n > MAX_SAFE_JSON_INT as u64);
                if unsafe_int {
                    return Err(crate::invalid(
                        path,
                        "Integers in structured JSON fields must be between -9007199254740991 and 9007199254740991 for review; pass larger integers as strings.",
                    ));
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk_literal(item, path)?;
                }
            }
            Value::Object(fields) => {
                for item in fields.values() {
                    walk_literal(item, path)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    if schema["x-bilibi-literal-json"] == true {
        return walk_literal(value, path);
    }
    match (schema["type"].as_str(), value) {
        (Some("object"), Value::Object(fields)) => {
            for (key, child) in fields {
                let child_schema = &schema["properties"][key];
                if !child_schema.is_null() {
                    let next = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    check_literal_json_safe_integers(child_schema, child, &next)?;
                }
            }
        }
        (Some("array"), Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let next = format!("{path}[{index}]");
                check_literal_json_safe_integers(&schema["items"], item, &next)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) async fn verify_and_claim(
    tx: &Transaction<'_>,
    registry: &Registry,
    scope: &bilibi_tenancy::Scope,
    operations: &[PlannedOperation],
    commit: &ReviewCommit<'_>,
    lock: bool,
) -> Result<ClaimedBatch> {
    if !valid_review_id(commit.id) || operations.is_empty() {
        return Err(Error::Forbidden);
    }
    if operations.iter().any(|op| {
        registry
            .operations
            .get(op.key.as_str())
            .is_some_and(|registered| {
                registered.output["x-one-time-secret"] == true
                    || registered.output["x-plan-only"] == true
            })
    }) {
        return Err(Error::Forbidden);
    }
    let agent = scope.agent().ok_or(Error::Forbidden)?;
    let session = agent
        .browser_session_fingerprint()
        .ok_or(Error::Forbidden)?;
    let sql = if lock {
        "SELECT card,original_operations,committed_batches,status FROM base_agent_api_reviews WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND browser_session_hash=$5 FOR UPDATE"
    } else {
        "SELECT card,original_operations,committed_batches,status FROM base_agent_api_reviews WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND connection_id=$4 AND browser_session_hash=$5"
    };
    let row = tx
        .query_opt(
            sql,
            &[
                &commit.id,
                &scope.tenant(),
                &scope.user(),
                &agent.connection(),
                &session,
            ],
        )
        .await
        .map_err(bilibi_database::Error::from)?
        .ok_or(Error::Forbidden)?;
    let card: Value = row.get(0);
    let original_value: Value = row.get(1);
    let batches_value: Value = row.get(2);
    let status: String = row.get(3);
    if !matches!(status.as_str(), "open" | "refused") {
        return Err(Error::Forbidden);
    }
    let original_operations: Vec<PlannedOperation> =
        serde_json::from_value(original_value).map_err(|_| Error::Forbidden)?;
    let committed_batches: Vec<CommittedBatch> =
        serde_json::from_value(batches_value).map_err(|_| Error::Forbidden)?;
    let linked = card.get("linked").and_then(Value::as_bool).unwrap_or(false);
    if linked && !committed_batches.is_empty() {
        return Err(Error::Forbidden);
    }
    let committed_rows = committed_indices(&committed_batches);
    if let Some(rows) = commit.rows {
        let unique: BTreeSet<usize> = rows.iter().copied().collect();
        if rows.len() != operations.len()
            || unique.len() != rows.len()
            || rows.iter().any(|row| committed_rows.contains(row))
            || (!commit.trusted_card && rows.iter().any(|&row| row >= original_operations.len()))
        {
            return Err(Error::Forbidden);
        }
    } else if committed_rows.len() + operations.len() > original_operations.len() {
        return Err(Error::Forbidden);
    }

    if commit.trusted_card {
        let row_indices = commit.rows.map_or_else(
            || fallback_indices(&committed_rows, operations.len()),
            |rows| rows.to_vec(),
        );
        return Ok(ClaimedBatch {
            review: CommitReview::ReviewedCard,
            row_indices,
        });
    }

    let has_company_create = original_operations
        .iter()
        .any(|op| op.key == "core.company.create")
        || operations.iter().any(|op| op.key == "core.company.create");

    if let Some(rows) = commit.rows {
        if (linked && !rows.iter().copied().eq(0..operations.len()))
            || (has_company_create && !rows.windows(2).all(|pair| pair[0] < pair[1]))
        {
            return Err(Error::Forbidden);
        }
    }

    if linked
        && original_operations
            .iter()
            .any(|op| op.key == "core.company.create")
    {
        if operations.len() != original_operations.len() {
            return Err(Error::Forbidden);
        }
        let mut exact_except_blank_dates = true;
        for (index, (orig, sub)) in original_operations.iter().zip(operations).enumerate() {
            if orig.key != sub.key {
                return Err(Error::Forbidden);
            }
            if orig.key == "core.company.create" {
                if !json_numeric_eq(&orig.input, &sub.input) {
                    return Err(Error::Forbidden);
                }
                continue;
            }
            if crate::plan_references::collect(registry, &original_operations, index)?
                != crate::plan_references::collect(registry, operations, index)?
            {
                return Err(Error::Forbidden);
            }
            if orig.input != sub.input {
                let schema = registry
                    .operations
                    .get(orig.key.as_str())
                    .map_or(&Value::Null, |registered| &registered.input);
                if !companion_unchanged_except_blank_dates(schema, &orig.input, &sub.input) {
                    exact_except_blank_dates = false;
                }
            }
        }
        let review = if exact_except_blank_dates {
            CommitReview::ReviewedCard
        } else {
            CommitReview::Standard
        };
        return Ok(ClaimedBatch {
            review,
            row_indices: (0..operations.len()).collect(),
        });
    }

    if let Some(rows) = commit.rows {
        let mut all_match = true;
        for (&row, sub) in rows.iter().zip(operations) {
            let Some(orig) = original_operations.get(row) else {
                all_match = false;
                break;
            };
            if orig.key != sub.key || !input_matches(&orig.key, &orig.input, &sub.input) {
                all_match = false;
                break;
            }
        }
        return if all_match {
            Ok(ClaimedBatch {
                review: CommitReview::ReviewedCard,
                row_indices: rows.to_vec(),
            })
        } else if has_company_create {
            Err(Error::Forbidden)
        } else {
            Ok(ClaimedBatch {
                review: CommitReview::Standard,
                row_indices: rows.to_vec(),
            })
        };
    }

    if let Some(matched) = match_subsequence(&original_operations, &committed_rows, operations) {
        return Ok(ClaimedBatch {
            review: CommitReview::ReviewedCard,
            row_indices: matched,
        });
    }
    if has_company_create {
        return Err(Error::Forbidden);
    }
    Ok(ClaimedBatch {
        review: CommitReview::Standard,
        row_indices: fallback_indices(&committed_rows, operations.len()),
    })
}

pub(crate) async fn record_batch(
    tx: &Transaction<'_>,
    registry: &Registry,
    review_id: &str,
    scope: &bilibi_tenancy::Scope,
    operations: &[PlannedOperation],
    committed: &[Value],
    row_indices: &[usize],
) -> Result<()> {
    let mut scrubbed = operations.to_vec();
    let mut results = Vec::with_capacity(committed.len());
    let mut refs = Vec::new();
    let workplace = crate::plan_work_company::Workplace::capture(scope);
    for (index, (op, entry)) in scrubbed.iter_mut().zip(committed).enumerate() {
        let step = row_indices.get(index).copied().unwrap_or(index);
        let prior_refs = refs.len();
        if let Some(registered) = registry.operations.get(op.key.as_str()) {
            crate::schema::scrub_write_only(&registered.input, &mut op.input);
            if let Handler::SafeWrite(owner) = registered.definition.handler {
                owner.scrub_input(&mut op.input);
                let company = crate::privacy::is_company_key(&op.key);
                if let Some(created) = owner
                    .creates()
                    .filter(|created| !company || created.kind == "company")
                {
                    if let Some(id) = entry["result"]["result"]
                        .pointer(created.id_pointer)
                        .and_then(Value::as_i64)
                        .filter(|id| *id > 0)
                    {
                        refs.push(json!({"step": step, "kind": created.kind, "id": id, "workplace": workplace}));
                    }
                } else if company {
                    if let Some(id) = op
                        .input
                        .get("company_id")
                        .or_else(|| op.input.get("id"))
                        .or_else(|| entry["result"]["result"].get("company_id"))
                        .and_then(Value::as_i64)
                        .filter(|id| *id > 0)
                    {
                        refs.push(json!({"step": step, "kind": "company", "id": id, "workplace": workplace}));
                    }
                }
            }
        }
        if refs.len() == prior_refs {
            if let Some(mut reference) = crate::receipt::record_reference(step, entry) {
                reference["workplace"] = json!(workplace);
                refs.push(reference);
            }
        }
        let mut stored = json!({"result": entry["result"]["result"]});
        for field in ["path", "url"] {
            if let Some(value) = entry.get(field).filter(|value| value.is_string()) {
                stored[field] = value.clone();
            }
        }
        results.push(stored);
    }
    let batch = json!([{
        "operations": scrubbed,
        "results": results,
        "rows": row_indices,
    }]);
    let refs = Value::Array(refs);
    tx.execute(
        "UPDATE base_agent_api_reviews SET committed_batches = committed_batches || $2::jsonb, record_refs = record_refs || $3::jsonb WHERE id=$1 AND tenant_id=$4",
        &[&review_id, &batch, &refs, &scope.tenant()],
    )
    .await
    .map_err(bilibi_database::Error::from)?;
    Ok(())
}

pub(crate) fn save_outcome_rows(
    outcome: &mut Value,
    batches: Value,
    include_results: bool,
) -> Result<()> {
    let batches: Vec<CommittedBatch> =
        serde_json::from_value(batches).map_err(|_| Error::Forbidden)?;
    let mut saved = std::collections::BTreeMap::new();
    for batch in batches {
        let mut results = batch.results.into_iter();
        for (row, operation) in batch.rows.into_iter().zip(batch.operations) {
            saved.insert(row, (operation, results.next().unwrap_or(Value::Null)));
        }
    }
    if saved.is_empty() {
        return Err(Error::Forbidden);
    }
    let mut rows = Vec::with_capacity(saved.len());
    let mut operations = Vec::with_capacity(saved.len());
    let mut results = Vec::with_capacity(saved.len());
    for (row, (operation, result)) in saved {
        rows.push(row);
        operations.push(operation);
        if include_results {
            results.push(result);
        }
    }
    outcome["final_rows"] = json!(rows);
    outcome["final_operations"] = json!(operations);
    if include_results {
        outcome["results"] = json!(results);
    }
    Ok(())
}

pub(crate) fn normalize_outcome_rows(outcome: &mut Value, batches_value: &Value) {
    let Some(obj) = outcome.as_object_mut() else {
        return;
    };
    let Some(final_ops) = obj.get("final_operations").and_then(Value::as_array) else {
        obj.remove("final_rows");
        return;
    };
    let batches: Vec<CommittedBatch> =
        serde_json::from_value(batches_value.clone()).unwrap_or_default();
    let mut committed_items: Vec<(usize, &PlannedOperation)> = Vec::new();
    for batch in &batches {
        for (&step, op) in batch.rows.iter().zip(&batch.operations) {
            committed_items.push((step, op));
        }
    }
    if committed_items.is_empty() {
        obj.remove("final_rows");
        return;
    }
    let valid_caller_rows = obj
        .get("final_rows")
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            if rows.len() != final_ops.len() {
                return false;
            }
            let mut seen = BTreeSet::new();
            let mut step_pos = std::collections::BTreeMap::new();
            for (pos, value) in rows.iter().enumerate() {
                if value.is_null() {
                    continue;
                }
                let Some(step) = value.as_u64().and_then(|n| usize::try_from(n).ok()) else {
                    return false;
                };
                if !seen.insert(step) {
                    return false;
                }
                step_pos.insert(step, pos);
            }
            committed_items.iter().all(|&(step, committed_op)| {
                let Some(&pos) = step_pos.get(&step) else {
                    return false;
                };
                let op = &final_ops[pos];
                op.get("key").and_then(Value::as_str) == Some(committed_op.key.as_str())
                    && op.get("input").is_some_and(|input| {
                        input == &committed_op.input || json_numeric_eq(input, &committed_op.input)
                    })
            })
        });
    if valid_caller_rows {
        return;
    }
    let results = obj.get("results").and_then(Value::as_array);
    let mut used = vec![false; committed_items.len()];
    let mut derived = vec![Value::Null; final_ops.len()];
    for require_result in [true, false] {
        for (pos, op) in final_ops.iter().enumerate() {
            if !derived[pos].is_null() {
                continue;
            }
            let has_result = results
                .and_then(|items| items.get(pos))
                .is_some_and(|r| !r.is_null());
            if require_result && !has_result {
                continue;
            }
            let key = op.get("key").and_then(Value::as_str);
            let input = op.get("input");
            let matched = committed_items
                .iter()
                .enumerate()
                .find(|(idx, (_, committed_op))| {
                    !used[*idx]
                        && Some(committed_op.key.as_str()) == key
                        && input.is_some_and(|value| {
                            value == &committed_op.input
                                || json_numeric_eq(value, &committed_op.input)
                        })
                });
            if let Some((idx, &(step, _))) = matched {
                used[idx] = true;
                derived[pos] = json!(step);
            }
        }
    }
    if derived.iter().any(|value| !value.is_null()) {
        obj.insert("final_rows".into(), Value::Array(derived));
    } else {
        obj.remove("final_rows");
    }
}

fn committed_indices(batches: &[CommittedBatch]) -> BTreeSet<usize> {
    batches
        .iter()
        .flat_map(|batch| batch.rows.iter().copied())
        .collect()
}

fn fallback_indices(committed: &BTreeSet<usize>, count: usize) -> Vec<usize> {
    let mut result = Vec::with_capacity(count);
    let mut cursor = 0;
    while result.len() < count {
        if !committed.contains(&cursor) {
            result.push(cursor);
        }
        cursor += 1;
    }
    result
}

fn match_subsequence(
    original: &[PlannedOperation],
    committed: &BTreeSet<usize>,
    submitted: &[PlannedOperation],
) -> Option<Vec<usize>> {
    let mut matched = Vec::with_capacity(submitted.len());
    let mut cursor = 0;
    for sub in submitted {
        let mut found = None;
        for (index, orig) in original.iter().enumerate().skip(cursor) {
            if committed.contains(&index) {
                continue;
            }
            if orig.key == sub.key && input_matches(&orig.key, &orig.input, &sub.input) {
                found = Some(index);
                break;
            }
        }
        let index = found?;
        matched.push(index);
        cursor = index + 1;
    }
    Some(matched)
}

fn input_matches(key: &str, orig: &Value, sub: &Value) -> bool {
    if key == "core.company.create" {
        json_numeric_eq(orig, sub)
    } else {
        orig == sub
    }
}

fn numbers_equal(a: &serde_json::Number, b: &serde_json::Number) -> bool {
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_u64(), b.as_u64()) {
        return x == y;
    }
    let int_matches_float = |n: &serde_json::Number, f: f64| {
        if let Some(i) = n.as_i64() {
            (-MAX_SAFE_JSON_INT..=MAX_SAFE_JSON_INT).contains(&i) && (i as f64) == f
        } else if let Some(u) = n.as_u64() {
            u <= MAX_SAFE_JSON_INT as u64 && (u as f64) == f
        } else {
            false
        }
    };
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
            if (a.is_i64() || a.is_u64()) && !(b.is_i64() || b.is_u64()) {
                int_matches_float(a, y)
            } else if (b.is_i64() || b.is_u64()) && !(a.is_i64() || a.is_u64()) {
                int_matches_float(b, x)
            } else {
                x == y
            }
        }
        _ => false,
    }
}

fn json_numeric_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => numbers_equal(a, b),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| json_numeric_eq(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|bv| json_numeric_eq(v, bv)))
        }
        _ => a == b,
    }
}

fn companion_unchanged_except_blank_dates(schema: &Value, orig: &Value, sub: &Value) -> bool {
    if orig == sub {
        return true;
    }
    match (schema["type"].as_str(), orig, sub) {
        (Some("object"), Value::Object(orig_map), Value::Object(sub_map)) => {
            for (k, v) in sub_map {
                let Some(ov) = orig_map.get(k) else {
                    return false;
                };
                if !companion_unchanged_except_blank_dates(&schema["properties"][k], ov, v) {
                    return false;
                }
            }
            let required = schema["required"].as_array();
            for (k, ov) in orig_map {
                if sub_map.contains_key(k) {
                    continue;
                }
                let is_required =
                    required.is_some_and(|items| items.iter().any(|item| item.as_str() == Some(k)));
                let prop = &schema["properties"][k];
                let prunable_date = !is_required
                    && prop["type"] == "string"
                    && prop["format"] == "date"
                    && ov.as_str() == Some("");
                if !prunable_date {
                    return false;
                }
            }
            true
        }
        (Some("array"), Value::Array(orig_arr), Value::Array(sub_arr)) => {
            orig_arr.len() == sub_arr.len()
                && orig_arr.iter().zip(sub_arr).all(|(ov, sv)| {
                    companion_unchanged_except_blank_dates(&schema["items"], ov, sv)
                })
        }
        _ => false,
    }
}
