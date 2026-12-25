//! What an agent request operated on, recorded with its exchange row so the
//! person's AI panel can say "Read 12 companies" instead of "Read records"
//! (`core/agent` `ai_status.rs` is the reader). Facts only: the
//! operation's registry key, the record kind its key belongs to
//! (`Records::kind_of_operation`), how many records, and the id when it was
//! exactly one. A name is looked up when it is shown, with the reader's own
//! access, and is never stored here.
use bilibi_base::integration::Target;
use bilibi_base::records::Records;
use serde_json::Value;
use std::collections::HashSet;

/// One read: its key, the input it was called with, and its answer envelope
/// (`{"result": …, "meta": …}`; `None` when the call failed).
pub(crate) fn read(records: &Records, key: &str, input: &Value, answer: Option<&Value>) -> Target {
    let kind = records.kind_of_operation(key).map(|k| k.key);
    let ids = record_ids(kind, input, answer);
    target(key, kind, ids.len(), only(ids))
}

/// What each answered read of one list operated on (key, input, answer
/// envelope). A record read twice in the call counts once, and a read that
/// found only records already counted adds nothing.
pub(crate) fn reads<'a>(
    records: &Records,
    answered: impl Iterator<Item = (&'a str, &'a Value, &'a Value)>,
) -> Vec<Target> {
    let mut seen = HashSet::new();
    answered
        .filter_map(|(key, input, answer)| {
            let kind = records.kind_of_operation(key).map(|k| k.key);
            let mut ids = record_ids(kind, input, Some(answer));
            let found = !ids.is_empty();
            ids.retain(|id| match (kind, id) {
                (Some(kind), Some(id)) => seen.insert((kind.to_owned(), id.clone())),
                _ => true,
            });
            (!found || !ids.is_empty()).then(|| target(key, kind, ids.len(), only(ids)))
        })
        .collect()
}

/// One entry per record a read answered, with its id where it states one.
fn record_ids(kind: Option<&str>, input: &Value, answer: Option<&Value>) -> Vec<Option<String>> {
    match answer.and_then(|answer| answer.get("result")) {
        Some(Value::Array(items)) => items.iter().map(|item| id_of(item, kind)).collect(),
        Some(item @ Value::Object(_)) => {
            vec![id_of(item, kind).or_else(|| id_of(input, kind))]
        }
        _ => Vec::new(),
    }
}

/// The id of the one record, when there is exactly one.
fn only(mut ids: Vec<Option<String>>) -> Option<String> {
    if ids.len() == 1 {
        ids.pop().flatten()
    } else {
        None
    }
}

/// One write of a plan or commit: its key and input, and the committed entry
/// (`results[i]` of the commit answer) once it ran. A write names the one
/// record it changes: the record a creating operation declares it made
/// (`created: {kind, id_pointer}`, which wins over the key), else the id in
/// its input.
pub(crate) fn write(
    records: &Records,
    key: &str,
    input: &Value,
    committed: Option<&Value>,
) -> Target {
    let created = committed.and_then(|entry| entry.get("created")?.as_object());
    let kind = created
        .and_then(|created| created.get("kind")?.as_str())
        .or_else(|| records.kind_of_operation(key).map(|k| k.key));
    let made = created
        .and_then(|created| created.get("id_pointer")?.as_str())
        .and_then(|pointer| committed?.pointer("/result/result")?.pointer(pointer))
        .and_then(scalar);
    let id = made
        .or_else(|| {
            committed
                .and_then(|entry| entry.pointer("/result/result"))
                .and_then(|result| id_of(result, kind))
        })
        .or_else(|| id_of(input, kind))
        .filter(|id| valid(id));
    target(key, kind, 1, id)
}

fn target(key: &str, kind: Option<&str>, count: usize, id: Option<String>) -> Target {
    // A count means nothing without the noun it counts.
    let kind = kind.map(str::to_owned);
    Target {
        operation: key.chars().take(255).collect(),
        count: if kind.is_some() {
            u32::try_from(count).unwrap_or(u32::MAX)
        } else {
            0
        },
        id: if kind.is_some() { id } else { None },
        kind,
    }
}

/// The record id an object states: `id`, or `<kind>_id` (`company_id`); a
/// restricted or non-scalar value states none. Ids are one path segment of at
/// most 64 bytes, as `base/records` takes them.
fn id_of(object: &Value, kind: Option<&str>) -> Option<String> {
    let tail = kind.and_then(|kind| kind.rsplit('.').next());
    ["id"]
        .into_iter()
        .map(str::to_owned)
        .chain(tail.map(|tail| format!("{tail}_id")))
        .find_map(|field| scalar(object.get(field)?))
        .filter(|id| valid(id))
}
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}
fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && !id.contains('/')
}
