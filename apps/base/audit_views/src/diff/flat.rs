//! One change's values as flat, comparable rows. A nested object gives one
//! path per field (`assignment.company_id`). A list of objects gives a segment
//! per row (`sections.~0001.title`), with each row matched to itself across the
//! change, so only the rows that changed show. A list of plain values stays
//! one value.
use bilibi_audit::MutationEntry;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Marks a path segment that stands for a row of a list, not a stored key.
const ROW: char = '~';
/// The path of a change whose values are not an object and hold one value.
const BARE: &str = "value";
/// What tells a list's rows apart, in the order tried.
const IDENTITIES: [&str; 4] = ["id", "key", "code", "name"];
/// What a reader calls a row, in the order tried.
const NAMES: [&str; 4] = ["name", "title", "label", "code"];

pub(super) struct Flat {
    pub old: BTreeMap<String, Value>,
    pub new: BTreeMap<String, Value>,
    /// What each row segment is called, by its whole path.
    rows: HashMap<String, String>,
}

/// The kind of record and the id a stored party holds
/// (`bilibi_party_ids::PartyId`): one value, a company or a person.
pub(super) fn party(value: &Value) -> Option<(&'static str, &Value)> {
    let fields = value.as_object().filter(|fields| fields.len() == 2)?;
    let kind = match fields.get("kind")?.as_str()? {
        "organisation" => "company",
        "person" => "person",
        _ => return None,
    };
    Some((kind, fields.get("id")?))
}

/// The time a stored `SystemTime` holds: one value, in the shape serde gives it.
pub(super) fn moment(value: &Value) -> Option<jiff::Timestamp> {
    let fields = value.as_object().filter(|fields| fields.len() == 2)?;
    jiff::Timestamp::new(
        fields.get("secs_since_epoch")?.as_i64()?,
        fields.get("nanos_since_epoch")?.as_i64()?.try_into().ok()?,
    )
    .ok()
}

/// Holds nothing: a change between two such values is no change.
pub(super) fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(fields)) => fields.is_empty(),
        _ => false,
    }
}

pub(super) fn is_row(segment: &str) -> bool {
    segment.starts_with(ROW)
}

/// The path without its row segments: which stored field it is.
pub(super) fn stored(path: &str) -> String {
    path.split('.')
        .filter(|segment| !is_row(segment))
        .collect::<Vec<_>>()
        .join(".")
}

/// The stored key a path ends in.
pub(super) fn leaf(path: &str) -> &str {
    path.rsplit('.')
        .find(|segment| !is_row(segment))
        .unwrap_or(path)
}

/// Whether the path ends in a field of a list's row.
pub(super) fn in_row(path: &str) -> bool {
    path.rsplit('.').nth(1).is_some_and(is_row)
}

pub(super) fn row_name(row: &Value) -> Option<&str> {
    NAMES
        .iter()
        .find_map(|name| row.get(name)?.as_str().filter(|text| !text.is_empty()))
}

/// A whole row without what already names it, or `None` when that is all it
/// holds.
pub(super) fn beside_name(row: &Value) -> Option<Value> {
    let name = NAMES.iter().find(|name| {
        row.get(name)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
    })?;
    let rest: serde_json::Map<String, Value> = row
        .as_object()?
        .iter()
        .filter(|(key, value)| {
            key != name && !["id", "key"].contains(&key.as_str()) && !is_blank(Some(value))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!rest.is_empty()).then_some(Value::Object(rest))
}

fn join(path: &str, segment: &str) -> String {
    if path.is_empty() {
        segment.to_owned()
    } else {
        format!("{path}.{segment}")
    }
}

fn is_rows(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| !items.is_empty() && items.iter().all(Value::is_object))
}

impl Flat {
    pub fn of(entry: &MutationEntry) -> Self {
        let mut flat = Self {
            old: BTreeMap::new(),
            new: BTreeMap::new(),
            rows: HashMap::new(),
        };
        flat.add(Some(&entry.old_values), Some(&entry.new_values), "");
        flat
    }

    /// What the row segment that ends `path` is called.
    pub fn row_label(&self, path: &str) -> Option<&str> {
        self.rows.get(path).map(String::as_str)
    }

    fn add(&mut self, old: Option<&Value>, new: Option<&Value>, path: &str) {
        let held = |value: Option<&Value>| value.is_some_and(|value| !is_blank(Some(value)));
        let every = |shape: &dyn Fn(&Value) -> bool| {
            (held(old) || held(new))
                && [old, new]
                    .into_iter()
                    .flatten()
                    .all(|value| is_blank(Some(value)) || shape(value))
        };
        let nested =
            |value: &Value| value.is_object() && party(value).is_none() && moment(value).is_none();
        if every(&nested) {
            let keys: BTreeSet<&String> = [old, new]
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .flat_map(serde_json::Map::keys)
                .collect();
            for key in keys {
                self.add(
                    old.and_then(|fields| fields.get(key)),
                    new.and_then(|fields| fields.get(key)),
                    &join(path, key),
                );
            }
        } else if every(&is_rows) {
            let rows = |value: Option<&'_ Value>| -> Vec<Value> {
                value.and_then(Value::as_array).cloned().unwrap_or_default()
            };
            self.add_rows(&rows(old), &rows(new), path);
        } else {
            for (side, value) in [(&mut self.old, old), (&mut self.new, new)] {
                let Some(value) = value else { continue };
                if path.is_empty() {
                    if !is_blank(Some(value)) {
                        side.insert(BARE.into(), value.clone());
                    }
                } else if !value.as_object().is_some_and(serde_json::Map::is_empty) {
                    side.insert(path.to_owned(), value.clone());
                }
            }
        }
    }

    fn add_rows(&mut self, old: &[Value], new: &[Value], path: &str) {
        let (pairs, moved) = paired(old, new);
        for (before, after) in pairs {
            let row = after.map(|at| &new[at]).or(before.map(|at| &old[at]));
            let at = after.or(before).unwrap_or_default() + 1;
            // A removed row keeps its own place, apart from the new row there.
            let gone = if after.is_none() { "x" } else { "" };
            let path = join(path, &format!("{ROW}{at:04}{gone}"));
            let name = row.and_then(row_name).map_or(at.to_string(), str::to_owned);
            self.rows.insert(path.clone(), name);
            match (before.map(|at| &old[at]), after.map(|at| &new[at])) {
                (Some(before), Some(after)) => self.add(Some(before), Some(after), &path),
                (before, after) => {
                    if let Some(row) = before {
                        self.old.insert(path.clone(), row.clone());
                    }
                    if let Some(row) = after {
                        self.new.insert(path, row.clone());
                    }
                }
            }
        }
        if moved {
            let path = join(path, &format!("{ROW}order"));
            let order = |rows: &[Value]| {
                Value::Array(
                    rows.iter()
                        .zip(1..)
                        .map(|(row, at)| {
                            Value::String(row_name(row).map_or(format!("{at}"), str::to_owned))
                        })
                        .collect(),
                )
            };
            self.rows.insert(path.clone(), "Order".into());
            self.old.insert(path.clone(), order(old));
            self.new.insert(path, order(new));
        }
    }
}

type Pair = (Option<usize>, Option<usize>);

/// Each row beside itself on the other side, and whether the rows both sides
/// hold changed places. Rows are matched by the first identity all of them
/// carry; without one, equal rows match and the rest pair up in order.
fn paired(old: &[Value], new: &[Value]) -> (Vec<Pair>, bool) {
    let ids = |rows: &[Value], key: &str| -> Option<Vec<String>> {
        let ids: Vec<String> = rows
            .iter()
            .map(|row| match row.get(key)? {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        (ids.iter().collect::<BTreeSet<_>>().len() == ids.len()).then_some(ids)
    };
    let known = IDENTITIES.iter().find_map(|key| {
        let (before, after) = (ids(old, key)?, ids(new, key)?);
        // Rows written anew on every save share no ID with the old ones.
        let shared = before.iter().any(|id| after.contains(id));
        (shared || before.is_empty() || after.is_empty()).then_some((before, after))
    });
    let mut from: Vec<Option<usize>> = vec![None; new.len()];
    let mut left: Vec<usize> = (0..old.len()).collect();
    let mut moved = false;
    if let Some((before, after)) = known {
        for (at, id) in after.iter().enumerate() {
            from[at] = before.iter().position(|other| other == id);
        }
        let kept: Vec<usize> = from.iter().flatten().copied().collect();
        moved = !kept.is_sorted();
        left.retain(|at| !kept.contains(at));
    } else {
        for (at, row) in new.iter().enumerate() {
            if let Some(found) = left.iter().position(|other| old[*other] == *row) {
                from[at] = Some(left.remove(found));
            }
        }
        for from in from.iter_mut().filter(|from| from.is_none()) {
            if !left.is_empty() {
                *from = Some(left.remove(0));
            }
        }
    }
    let pairs = from
        .into_iter()
        .enumerate()
        .map(|(at, before)| (before, Some(at)))
        .chain(left.into_iter().map(|at| (Some(at), None)))
        .collect();
    (pairs, moved)
}
