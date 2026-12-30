//! The names behind the ids a change stores.
//!
//! What an id points at is told by its key: `user_id` and `<role>_user_id` are
//! accounts, `<kind>_id` is a record of a kind `base/records` registers,
//! `<role>_company_id` and `<role>_person_id` are companies and people, and any
//! other key is what the kind's owner declared (`bilibi_authz::history_names!`).
//! A plural (`company_ids`) is a list of them. No key is guessed beyond that,
//! because a wrong record's name is worse than a number.
//!
//! Every name is read as this reader: `base/records` asks the record's own
//! access rule, a declared table its owner's (`bilibi_table_columns`), and the
//! principal directory names accounts. A name the reader may not see stays a
//! number.
use super::{data_keys, flat, text, words, DiffRow, DiffValue, Flat};
use crate::{names::Names, present, subjects};
use bilibi_audit::MutationEntry;
use bilibi_authz::history::{HistoryNames, HISTORY_NAMES};
use bilibi_database::Db;
use bilibi_datetime::DisplayContext;
use bilibi_module_registry::Contribution;
use bilibi_records::{Records, Reference};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, OnceLock},
};

/// The kinds a key may name with the record's role before it.
const ROLES: [&str; 2] = ["company", "person"];
const ACCOUNTS: &str = "users";

/// What an id points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Target {
    User,
    /// A kind `base/records` registers.
    Record(&'static str),
    /// A table whose owner names its records.
    Table(&'static str),
}

/// The table each declared field's ids point at, by audit kind and field.
fn declared(kind: &str, key: &str) -> Option<&'static str> {
    type Fields = HashMap<&'static str, &'static str>;
    static DECLARED: OnceLock<HashMap<&'static str, Fields>> = OnceLock::new();
    DECLARED
        .get_or_init(|| {
            let mut declared: HashMap<&'static str, Fields> = HashMap::new();
            for contribution in inventory::iter::<Contribution> {
                if contribution.consumer != HISTORY_NAMES {
                    continue;
                }
                let Ok(names) = contribution.get::<HistoryNames>() else {
                    continue;
                };
                for kind in names.kinds {
                    declared
                        .entry(kind)
                        .or_default()
                        .extend(names.fields.iter().copied());
                }
            }
            declared
        })
        .get(kind)?
        .get(key)
        .copied()
}

fn stem(key: &str) -> Option<&str> {
    key.strip_suffix("_id").or_else(|| key.strip_suffix("_ids"))
}

fn target(records: &Records, entry: &MutationEntry, key: &str) -> Option<Target> {
    let kind = entry.auditable_type.as_str();
    if let Some(table) = declared(kind, key) {
        return Some(if table == ACCOUNTS {
            Target::User
        } else {
            records
                .kinds()
                .find(|kind| kind.table == table)
                .map_or(Target::Table(table), |kind| Target::Record(kind.key))
        });
    }
    if kind == "base/settings" && key == "scope_id" {
        return match subjects::entry_str(entry, "scope") {
            Some("company") => records.kind("company").map(|kind| Target::Record(kind.key)),
            Some("user") => Some(Target::User),
            _ => None,
        };
    }
    if kind.starts_with("authz.") && key == "user" {
        return Some(Target::User);
    }
    let stem = stem(key)?;
    if stem == "user" || stem.ends_with("_user") {
        return Some(Target::User);
    }
    records
        .kind(stem)
        .or_else(|| {
            let role = ROLES.iter().find(|kind| {
                stem.strip_suffix(*kind)
                    .is_some_and(|role| role.ends_with('_'))
            })?;
            records.kind(role)
        })
        .map(|kind| Target::Record(kind.key))
}

/// What a reader calls a field that holds ids: the record it points at, not
/// "… ID". `None` for a field that holds none.
pub(super) fn label(records: &Records, entry: &MutationEntry, key: &str) -> Option<String> {
    let target = target(records, entry, key)?;
    let Some(stem) = stem(key) else {
        return Some(words(key));
    };
    let plural = key.ends_with("_ids");
    if let (true, Some(kind)) = (plural, records.kind(stem)) {
        return Some(crate::mutations::capitalize(
            &records.kind_nouns(kind.key).1,
        ));
    }
    // `worker_user_id` is the worker; `user_id` alone is the user.
    let role = match target {
        Target::User => stem.strip_suffix("_user").unwrap_or(stem),
        _ => stem,
    };
    Some(format!("{}{}", words(role), if plural { "s" } else { "" }))
}

fn parse_id(value: &Value) -> Option<String> {
    let id = match value {
        Value::Number(number) => number.as_i64()?,
        Value::String(text) if text.bytes().all(|byte| byte.is_ascii_digit()) => {
            text.parse().ok()?
        }
        _ => return None,
    };
    (id > 0).then(|| id.to_string())
}

/// Hands every id under `value` to `found` with what it points at.
fn each_id(
    records: &Records,
    entry: &MutationEntry,
    key: &str,
    value: &Value,
    found: &mut dyn FnMut(Target, String),
) {
    if let Some((kind, id)) = flat::party(value) {
        if let (Some(kind), Some(id)) = (records.kind(kind), parse_id(id)) {
            found(Target::Record(kind.key), id);
        }
        return;
    }
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                each_id(records, entry, key, value, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                each_id(records, entry, key, item, found);
            }
        }
        _ => {
            if let (Some(id), Some(target)) = (parse_id(value), target(records, entry, key)) {
                found(target, id);
            }
        }
    }
}

/// The ids in the changed fields of `entry`.
fn changed_ids(records: &Records, entry: &MutationEntry, found: &mut dyn FnMut(Target, String)) {
    let flat = Flat::of(entry);
    for field in data_keys(entry, &flat) {
        for value in [flat.old.get(&field), flat.new.get(&field)]
            .into_iter()
            .flatten()
        {
            each_id(records, entry, flat::leaf(&field), value, found);
        }
    }
}

/// The accounts the changed fields of `entry` point at, so the directory
/// names them with the actors in one call.
pub fn user_ids(records: &Records, entry: &MutationEntry) -> BTreeSet<i64> {
    let mut ids = BTreeSet::new();
    changed_ids(records, entry, &mut |target, id| {
        if target == Target::User {
            ids.extend(id.parse::<i64>());
        }
    });
    ids
}

/// The accounts `value` of `field` points at.
pub fn user_ids_in(
    records: &Records,
    entry: &MutationEntry,
    field: &str,
    value: &Value,
) -> BTreeSet<i64> {
    let mut ids = BTreeSet::new();
    each_id(records, entry, field, value, &mut |target, id| {
        if target == Target::User {
            ids.extend(id.parse::<i64>());
        }
    });
    ids
}

/// The ids a page of changes needs names for.
#[derive(Default)]
pub struct Wanted(BTreeMap<Target, BTreeSet<String>>);
impl Wanted {
    /// The changed ids of `entry`.
    pub fn entry(&mut self, records: &Records, entry: &MutationEntry) {
        changed_ids(records, entry, &mut |target, id| {
            self.0.entry(target).or_default().insert(id);
        });
    }
    /// The ids in a `value` of `field` that a heading shows.
    pub fn heading(
        &mut self,
        records: &Records,
        entry: &MutationEntry,
        field: &str,
        value: &Value,
    ) {
        each_id(records, entry, field, value, &mut |target, id| {
            self.0.entry(target).or_default().insert(id);
        });
    }
}

/// The names of the records the shown changes' ids point at, for this reader.
pub struct References {
    names: HashMap<(Target, String), String>,
    settings: Arc<Settings>,
    tenant_id: i64,
    tenant_name: String,
}

impl References {
    /// Reads the names behind `wanted`, in one batch for each kind of record.
    /// Call it with no connection of the caller's held: it takes its own.
    pub async fn read(
        records: &Records,
        settings: Arc<Settings>,
        accounts: &Names,
        db: &mut Db,
        scope: &Scope,
        Wanted(wanted): Wanted,
    ) -> Self {
        let mut names = HashMap::new();
        let mut references = Vec::new();
        for (target, ids) in wanted {
            match target {
                Target::User => names.extend(ids.into_iter().filter_map(|id| {
                    let name = accounts.get(id.parse().ok()?)?.to_owned();
                    Some(((target, id), name))
                })),
                Target::Record(kind) => {
                    references.extend(ids.into_iter().map(|id| (target, Reference::new(kind, id))))
                }
                // A name that cannot be read stays a number.
                Target::Table(table) => {
                    let ids: Vec<String> = ids.into_iter().collect();
                    let named = bilibi_table_columns::record_names(db, scope, table, &ids)
                        .await
                        .unwrap_or_default();
                    names.extend(named.into_iter().map(|(id, name)| ((target, id), name)));
                }
            }
        }
        if !references.is_empty() {
            let asked: Vec<Reference> = references.iter().map(|(_, one)| one.clone()).collect();
            if let Ok(resolved) = records.resolve(db, scope, &asked).await {
                names.extend(references.into_iter().zip(resolved).filter_map(
                    |((target, reference), row)| Some(((target, reference.id), row.label?)),
                ));
            }
        }
        Self {
            names,
            settings,
            tenant_id: scope.tenant(),
            tenant_name: scope.tenant_name.clone(),
        }
    }

    /// The name of the record `value` points at, or the durable number.
    fn name(&self, records: &Records, target: Target, value: &Value) -> Option<String> {
        let id = parse_id(value)?;
        Some(match self.names.get(&(target, id.clone())) {
            Some(name) => name.clone(),
            None => match target {
                Target::User => format!("User {id}"),
                Target::Record(kind) => format!(
                    "{} #{id}",
                    crate::mutations::capitalize(&records.kind_nouns(kind).0)
                ),
                Target::Table(_) => format!("#{id}"),
            },
        })
    }

    /// What the value of `key` says to a reader; `None` when the value says it.
    fn said(
        &self,
        records: &Records,
        entry: &MutationEntry,
        key: &str,
        raw: &Value,
    ) -> Option<String> {
        let kind = entry.auditable_type.as_str();
        if let Value::String(code) = raw {
            match (kind, key) {
                ("authz.role_capability" | "authz.principal_capability", "reach") => {
                    if let Some(reach) = bilibi_authz::Reach::parse(code) {
                        return Some(reach.label().into());
                    }
                }
                (
                    "authz.role_capability"
                    | "authz.system_principal"
                    | "authz.principal_capability",
                    "capability",
                ) => return Some(subjects::capability_words(code)),
                ("authz.system_principal", "principal") => {
                    return Some(present::principal_words(code));
                }
                ("base/settings", "key") => {
                    return Some(subjects::setting_label(&self.settings, code));
                }
                ("base/settings", "scope") => return Some(words(code)),
                _ => {}
            }
        }
        if (kind, key) == ("base/settings", "scope_id") {
            match subjects::entry_str(entry, "scope") {
                Some("tenant") => {
                    let id = parse_id(raw)?;
                    return Some(
                        if id == self.tenant_id.to_string() && !self.tenant_name.is_empty() {
                            self.tenant_name.clone()
                        } else {
                            format!("Tenant #{id}")
                        },
                    );
                }
                Some("global") => return Some("Installation".into()),
                _ => {}
            }
        }
        if let Some((kind, id)) = flat::party(raw) {
            return self.name(records, Target::Record(records.kind(kind)?.key), id);
        }
        let target = target(records, entry, key)?;
        match raw {
            Value::Array(ids) => {
                let names: Vec<String> = ids
                    .iter()
                    .filter_map(|id| self.name(records, target, id))
                    .collect();
                (!names.is_empty()).then(|| names.join(", "))
            }
            id => self.name(records, target, id),
        }
    }

    fn side(
        &self,
        records: &Records,
        entry: &MutationEntry,
        field: &str,
        raw: Option<&Value>,
        display: Option<&DisplayContext>,
    ) -> Option<DiffValue> {
        let key = flat::leaf(field);
        let kind = entry.auditable_type.as_str();
        if key == "allowed"
            && matches!(
                kind,
                "authz.system_principal" | "authz.principal_capability"
            )
        {
            let rule = match raw {
                Some(Value::Bool(true)) => "Granted",
                Some(Value::Bool(false)) => "Denied",
                _ => "No saved rule",
            };
            return Some(DiffValue::Text(rule.into()));
        }
        let raw = raw?;
        if (kind, key) == ("authz.system_principal", "company_ids")
            && raw.as_array().is_some_and(Vec::is_empty)
        {
            return Some(DiffValue::Text("All companies".into()));
        }
        if let Some(said) = self.said(records, entry, key, raw) {
            return Some(DiffValue::Text(said));
        }
        if !matches!(raw, Value::Array(_) | Value::Object(_)) || flat::moment(raw).is_some() {
            return None;
        }
        let rest = flat::is_row(field.rsplit('.').next()?)
            .then(|| flat::beside_name(raw))
            .flatten();
        text(rest.as_ref().unwrap_or(raw), &|key, value| {
            self.said(records, entry, key, value).or_else(|| {
                match (super::value(Some(value)), display) {
                    (DiffValue::Date(date), Some(display)) => Some(display.render_date(date)),
                    _ => None,
                }
            })
        })
        .map(DiffValue::Text)
    }

    /// `row` with stored ids, rules, reach and setting scopes replaced by
    /// plain human words. `display` writes the dates inside a list's row as the
    /// page does; without it they stay as stored.
    pub fn apply(
        &self,
        records: &Records,
        entry: &MutationEntry,
        row: &mut DiffRow,
        display: Option<&DisplayContext>,
    ) {
        if row.withheld || row.sensitive || row.masked {
            return;
        }
        let (old, new) = (
            self.side(records, entry, &row.field, row.stored.0.as_ref(), display),
            self.side(records, entry, &row.field, row.stored.1.as_ref(), display),
        );
        if let Some(old) = old {
            row.old = old;
        }
        if let Some(new) = new {
            row.new = new;
        }
    }

    /// The value of `field` as part of a heading.
    pub fn heading(
        &self,
        records: &Records,
        entry: &MutationEntry,
        field: &str,
        value: &Value,
        display: &DisplayContext,
    ) -> Option<String> {
        if let Some(said) = self.said(records, entry, field, value) {
            return Some(said);
        }
        match super::value(Some(value)) {
            DiffValue::Date(date) => Some(display.render_date(date)),
            _ => match value {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            },
        }
    }
}
