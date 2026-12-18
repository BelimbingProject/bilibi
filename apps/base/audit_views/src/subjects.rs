//! Human-readable subject naming and resolved-name search for Data Mutations.
//!
//! Every row names what changed in words — including Authz grants (`Role
//! assignment · Mary Lee · QA Test Role`, `Role permission · QA Test Role ·
//! View user`, `System principal · Domain events · Deliver events`) and
//! settings (`Setting · Time display mode · Mary Lee`) — while keeping the
//! recorded kind and ID underneath for the exact filters.
use crate::{diff, mutations, names::Names, present};
use bilibi_audit::{MutationEntry, MutationSearchMatches};
use bilibi_database::{Db, Result};
use bilibi_principal_directory::{
    PrincipalDirectory, PrincipalKind, PrincipalRef, Query as DirectoryQuery, DEFAULT_CEILING,
};
use bilibi_records::{Records, Reference};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::SystemTime,
};

/// The fields whose stored value names the record itself, in the order tried.
const NAME_FIELDS: [&str; 3] = ["name", "title", "label"];

/// Base audit kinds that carry a clearer human noun than their raw last segment.
const KNOWN_KINDS: [(&str, &str); 8] = [
    ("authz.role", "Role"),
    ("authz.principal_role", "Role assignment"),
    ("authz.role_capability", "Role permission"),
    ("authz.system_principal", "System principal"),
    ("authz.principal_capability", "User permission"),
    ("authz.field_restriction", "Field restriction"),
    ("authz.identity_role", "Sign-in role"),
    ("base/settings", "Setting"),
];

/// `core.activity.mail.settle` reads "Settle activity mail": the action first,
/// then what it acts on, without a layer word (`admin`, `base`, `core`) in
/// front — matching Automation access.
pub(crate) fn capability_words(key: &str) -> String {
    let mut parts: Vec<&str> = key.split('.').collect();
    let Some(action) = parts.pop() else {
        return present::principal_words(key);
    };
    if parts.len() > 1 && ["admin", "base", "core"].contains(&parts[0]) {
        parts.remove(0);
    }
    let verb = match action {
        "fail" => "mark",
        "execute" => "run",
        other => other,
    };
    let mut words: Vec<&str> = verb.split(['.', '-', '_', '/']).collect();
    for part in &parts {
        for word in part.split(['.', '-', '_', '/']) {
            if !word.is_empty() && word != verb {
                words.push(word);
            }
        }
    }
    if action == "fail" {
        words.push("failed");
    }
    let mut out = String::new();
    for word in words.into_iter().filter(|word| !word.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.eq_ignore_ascii_case("ai") {
            out.push_str("AI");
        } else if word.eq_ignore_ascii_case("sso") {
            out.push_str("SSO");
        } else if word.eq_ignore_ascii_case("id") {
            out.push_str("ID");
        } else if out.is_empty() {
            out.push_str(&mutations::capitalize(word));
        } else {
            out.push_str(word);
        }
    }
    out
}

/// The kind in words: the noun `base/records` registers for it, a known Base
/// audit kind's plain name, or the last segment of the recorded kind in words.
pub(crate) fn kind_words(records: &Records, kind: &str) -> String {
    if records.kind(kind).is_some() {
        return mutations::capitalize(&records.kind_nouns(kind).0);
    }
    if let Some((_, label)) = KNOWN_KINDS.iter().find(|(k, _)| *k == kind) {
        return (*label).to_owned();
    }
    diff::words(kind.rsplit(['\\', '.', '/']).next().unwrap_or(kind))
}

/// Human label for a setting key: its declared editor label when present, else
/// the key in words.
pub(crate) fn setting_label(settings: &Settings, key: &str) -> String {
    settings
        .definitions()
        .lookup(key)
        .ok()
        .and_then(|owned| owned.setting.definition())
        .and_then(|definition| definition.editor.as_ref())
        .map(|editor| editor.label.to_owned())
        .unwrap_or_else(|| diff::words(key))
}

/// Reads a string field from `new_values`, falling back to `old_values`.
pub(crate) fn entry_str<'a>(entry: &'a MutationEntry, field: &str) -> Option<&'a str> {
    [&entry.new_values, &entry.old_values]
        .into_iter()
        .find_map(|values| {
            values
                .get(field)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
        })
}

/// Reads a positive integer ID from `new_values`, falling back to `old_values`.
pub(crate) fn entry_id(entry: &MutationEntry, field: &str) -> Option<i64> {
    [&entry.new_values, &entry.old_values]
        .into_iter()
        .find_map(|values| parse_positive_id(values.get(field)?))
}

fn parse_positive_id(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().filter(|id| *id > 0),
        Value::String(text) => text.trim().parse::<i64>().ok().filter(|id| *id > 0),
        _ => None,
    }
}

fn entry_user_id(entry: &MutationEntry) -> Option<i64> {
    match entry.auditable_type.as_str() {
        "authz.principal_role" | "authz.identity_role" => {
            entry_id(entry, "user_id").or_else(|| entry_id(entry, "user"))
        }
        "authz.principal_capability" => entry.auditable_id.parse::<i64>().ok().filter(|id| *id > 0),
        "base/settings" if entry_str(entry, "scope") == Some("user") => entry_id(entry, "scope_id"),
        _ => None,
    }
}

/// Positive user IDs referenced in subjects or open diffs of `entries`, so
/// `Names::read_with_users` resolves actors and subjects in one directory call.
pub(crate) fn referenced_user_ids<'a>(
    entries: impl IntoIterator<Item = &'a MutationEntry>,
) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for entry in entries {
        if let Some(id) = entry_user_id(entry) {
            ids.insert(id);
        }
        for values in [&entry.old_values, &entry.new_values] {
            if let Some(id) = values.get("user_id").and_then(parse_positive_id) {
                ids.insert(id);
            }
            if entry.auditable_type.starts_with("authz.") {
                if let Some(id) = values.get("user").and_then(parse_positive_id) {
                    ids.insert(id);
                }
            }
        }
    }
    ids.into_iter().collect()
}

/// Positive role IDs referenced by `authz.*` mutations.
pub(crate) fn referenced_role_ids<'a>(
    entries: impl IntoIterator<Item = &'a MutationEntry>,
) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for entry in entries {
        if matches!(
            entry.auditable_type.as_str(),
            "authz.role"
                | "authz.principal_role"
                | "authz.role_capability"
                | "authz.field_restriction"
                | "authz.identity_role"
        ) {
            if let Ok(id) = entry.auditable_id.parse::<i64>() {
                if id > 0 {
                    ids.insert(id);
                }
            }
        }
    }
    ids.into_iter().collect()
}

/// Company IDs referenced by `base/settings` (`scope = "company"`).
pub(crate) fn referenced_company_ids<'a>(
    entries: impl IntoIterator<Item = &'a MutationEntry>,
) -> Vec<String> {
    let mut ids = BTreeSet::new();
    for entry in entries {
        if entry.auditable_type == "base/settings" && entry_str(entry, "scope") == Some("company") {
            if let Some(id) = entry_id(entry, "scope_id") {
                ids.insert(id.to_string());
            }
        }
    }
    ids.into_iter().collect()
}

/// Batch-resolved context for naming the subjects on one page of mutations.
pub(crate) struct SubjectContext {
    pub roles: HashMap<i64, String>,
    pub companies: HashMap<String, String>,
    pub settings: Arc<Settings>,
}

impl SubjectContext {
    fn role_name(&self, entry: &MutationEntry) -> Option<String> {
        let id = entry.auditable_id.parse::<i64>().ok().filter(|id| *id > 0);
        id.and_then(|id| self.roles.get(&id).cloned())
            .or_else(|| entry_str(entry, "role_name").map(str::to_owned))
            .or_else(|| {
                (entry.auditable_type == "authz.role")
                    .then(|| entry_str(entry, "name").map(str::to_owned))
                    .flatten()
            })
            .or_else(|| id.map(|id| format!("Role #{id}")))
    }

    fn user_name(names: &Names, id: Option<i64>) -> Option<String> {
        let id = id?;
        Some(
            names
                .get(id)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("User {id}")),
        )
    }
}

/// Grid table and field label for an `authz.field_restriction` mutation.
fn restriction_field_label(entry: &MutationEntry) -> Option<String> {
    let table_id = entry_str(entry, "table_id")?;
    let field_id = entry_str(entry, "field_id")?;
    if let Ok(installed) = bilibi_grid::installed() {
        if let Some(table) = installed.table(table_id) {
            let field = table
                .field(field_id)
                .map(|found| table.field_label(found).to_owned())
                .unwrap_or_else(|| diff::words(field_id));
            return Some(format!("{} › {field}", table.label()));
        }
    }
    Some(format!(
        "{} › {}",
        diff::words(table_id),
        diff::words(field_id)
    ))
}

fn generic_subject_name(
    mutation: &MutationEntry,
    resolved: Option<&bilibi_records::Resolved>,
) -> Option<String> {
    let present = |text: Option<&str>| {
        text.filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
    };
    present(resolved.and_then(|row| row.label.as_deref()))
        .or_else(|| present(mutation.subject_identifier.as_deref()))
        .or_else(|| present(mutation.subject_name.as_deref()))
        .or_else(|| {
            NAME_FIELDS.iter().find_map(|field| {
                [&mutation.new_values, &mutation.old_values]
                    .into_iter()
                    .find_map(|values| present(values.get(*field).and_then(Value::as_str)))
            })
        })
}

/// The subject in plain words (for example `"Role assignment · Mary Lee · QA
/// Test Role"`), and the kind and ID as recorded underneath for exact filters.
pub(crate) fn subject(
    mutation: &MutationEntry,
    records: &Records,
    resolved: Option<&bilibi_records::Resolved>,
    names: &Names,
    ctx: &SubjectContext,
) -> (String, String) {
    let kind = kind_words(records, &mutation.auditable_type);
    let mut parts = vec![kind];
    match mutation.auditable_type.as_str() {
        "authz.role" => {
            if let Some(name) = ctx.role_name(mutation) {
                parts.push(name);
            }
        }
        "authz.principal_role" | "authz.identity_role" => {
            if let Some(user) = SubjectContext::user_name(names, entry_user_id(mutation)) {
                parts.push(user);
            }
            if let Some(role) = ctx.role_name(mutation) {
                parts.push(role);
            }
        }
        "authz.role_capability" => {
            if let Some(role) = ctx.role_name(mutation) {
                parts.push(role);
            }
            if let Some(cap) = entry_str(mutation, "capability") {
                parts.push(capability_words(cap));
            }
        }
        "authz.system_principal" => {
            if let Some(principal) = entry_str(mutation, "principal") {
                parts.push(present::principal_words(principal));
            }
            if let Some(cap) = entry_str(mutation, "capability") {
                parts.push(capability_words(cap));
            }
        }
        "authz.principal_capability" => {
            if let Some(user) = SubjectContext::user_name(names, entry_user_id(mutation)) {
                parts.push(user);
            }
            if let Some(cap) = entry_str(mutation, "capability") {
                parts.push(capability_words(cap));
            }
        }
        "authz.field_restriction" => {
            if let Some(role) = ctx.role_name(mutation) {
                parts.push(role);
            }
            if let Some(field) = restriction_field_label(mutation) {
                parts.push(field);
            }
        }
        "base/settings" => {
            if let Some(key) = entry_str(mutation, "key") {
                parts.push(setting_label(&ctx.settings, key));
            }
            match entry_str(mutation, "scope") {
                Some("user") => {
                    if let Some(user) =
                        SubjectContext::user_name(names, entry_id(mutation, "scope_id"))
                    {
                        parts.push(user);
                    }
                }
                Some("company") => {
                    if let Some(id) = entry_id(mutation, "scope_id") {
                        let key = id.to_string();
                        parts.push(
                            ctx.companies
                                .get(&key)
                                .cloned()
                                .unwrap_or_else(|| format!("Company #{id}")),
                        );
                    }
                }
                _ => {}
            }
        }
        _ => {
            if let Some(name) = generic_subject_name(mutation, resolved) {
                parts.push(name);
            }
        }
    }
    let sub = if mutation.auditable_type == "authz.system_principal" {
        let mut keys = vec![mutation.auditable_type.as_str()];
        if let Some(principal) = entry_str(mutation, "principal") {
            keys.push(principal);
        }
        if let Some(cap) = entry_str(mutation, "capability") {
            keys.push(cap);
        }
        keys.join(" · ")
    } else if mutation.auditable_id.is_empty() || mutation.auditable_id == "0" {
        mutation.auditable_type.clone()
    } else {
        format!("{} #{}", mutation.auditable_type, mutation.auditable_id)
    };
    (parts.join(" · "), sub)
}

/// Resolves displayed actor, subject, role, kind, capability and setting names
/// matching `search`, while excluding any `name`/`title`/`label` fields
/// withheld from this reader.
pub(crate) async fn resolve_search(
    db: &mut Db,
    scope: &Scope,
    directory: &PrincipalDirectory,
    records: &Records,
    settings: &Settings,
    since: SystemTime,
    until: SystemTime,
    search: &str,
) -> Result<MutationSearchMatches> {
    let needle = search.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(MutationSearchMatches::default());
    }
    let mut matches = MutationSearchMatches::default();

    // 1. Live records matching via `base/records` (respects owner access &
    //    field restrictions; runs its own REPEATABLE READ transaction).
    let record_kinds: Vec<&str> = records.kinds().map(|kind| kind.key).collect();
    if !record_kinds.is_empty() {
        if let Ok(hits) = records.search(db, scope, &record_kinds, search).await {
            for hit in hits {
                matches.records.push((hit.kind, hit.id));
            }
        }
    }

    // 2. Database-backed actor candidates, live roles and withheld name fields.
    let client = db.get_mut().await?;
    let candidates = bilibi_audit::mutation_principal_candidates(
        &mut *client,
        scope,
        since,
        until,
        DEFAULT_CEILING as i64,
    )
    .await?;

    let bound: HashSet<PrincipalKind> = directory.bound().into_iter().map(|(k, _)| k).collect();
    let mut user_ids: BTreeSet<i64> = BTreeSet::new();
    let mut connection_ids: BTreeSet<i64> = BTreeSet::new();
    for (kind, ids) in [
        (PrincipalKind::User, &candidates.user_ids),
        (PrincipalKind::AgentConnection, &candidates.connection_ids),
    ] {
        if !bound.contains(&kind) || ids.is_empty() {
            continue;
        }
        let refs: Vec<PrincipalRef> = ids
            .iter()
            .filter_map(|id| PrincipalRef::new(kind, *id).ok())
            .collect();
        if refs.is_empty() {
            continue;
        }
        if let Ok(ranked) = directory
            .rank(
                &**client,
                scope,
                &refs,
                &DirectoryQuery::default().search(search),
            )
            .await
        {
            for named in ranked.named {
                match named.principal.kind() {
                    PrincipalKind::User => {
                        user_ids.insert(named.principal.id());
                    }
                    PrincipalKind::AgentConnection => {
                        connection_ids.insert(named.principal.id());
                    }
                    _ => {}
                }
            }
        }
    }
    matches.user_ids = user_ids.into_iter().collect();
    matches.connection_ids = connection_ids.into_iter().collect();

    if let Ok(roles) = bilibi_authz::roles::search_ids(&**client, scope, search, 200).await {
        matches.role_ids = roles.into_iter().map(|id| id.to_string()).collect();
    }

    // Withheld `name`, `title` or `label` fields must never be probed by SQL search.
    let mut catalog_kinds: BTreeSet<&str> = record_kinds.iter().copied().collect();
    if let Ok(installed) = bilibi_grid::installed() {
        for table in installed.tables() {
            for kind in table.record_kinds() {
                catalog_kinds.insert(kind);
            }
        }
    }
    let catalog_vec: Vec<&str> = catalog_kinds.into_iter().collect();
    if let Ok(withheld) =
        bilibi_authz::fields::withheld_by_record_type(&**client, scope, &catalog_vec).await
    {
        for (kind, fields) in withheld {
            if fields.contains("name") {
                matches.withheld_name.push(kind.clone());
            }
            if fields.contains("title") {
                matches.withheld_title.push(kind.clone());
            }
            if fields.contains("label") {
                matches.withheld_label.push(kind);
            }
        }
    }

    // 3. In-memory human labels: kind nouns, capability phrases and setting labels.
    let mut matched_kinds = BTreeSet::new();
    for kind in &record_kinds {
        if kind_words(records, kind).to_lowercase().contains(&needle) {
            matched_kinds.insert((*kind).to_owned());
        }
    }
    for (kind, label) in KNOWN_KINDS {
        if label.to_lowercase().contains(&needle) {
            matched_kinds.insert(kind.to_owned());
        }
    }
    matches.auditable_types = matched_kinds.into_iter().collect();

    if let Ok(vocab) = bilibi_authz::vocabulary() {
        matches.capabilities = vocab
            .capabilities
            .keys()
            .filter(|key| capability_words(key).to_lowercase().contains(&needle))
            .map(|key| (*key).to_owned())
            .collect();
    }

    matches.setting_keys = settings
        .definitions()
        .all()
        .filter(|owned| !owned.pattern.contains('*'))
        .filter(|owned| {
            setting_label(settings, owned.pattern)
                .to_lowercase()
                .contains(&needle)
        })
        .map(|owned| owned.pattern.to_owned())
        .collect();

    Ok(matches)
}

/// Resolves company names for `base/settings` company-scoped rows in one batch.
pub(crate) async fn company_names(
    records: &Records,
    db: &mut Db,
    scope: &Scope,
    entries: &[MutationEntry],
) -> HashMap<String, String> {
    let refs: Vec<Reference> = referenced_company_ids(entries)
        .into_iter()
        .map(|id| Reference::new("company", id))
        .collect();
    if refs.is_empty() {
        return HashMap::new();
    }
    let Ok(resolved) = records.resolve(db, scope, &refs).await else {
        return HashMap::new();
    };
    refs.into_iter()
        .zip(resolved)
        .filter_map(|(reference, row)| Some((reference.id, row.label?)))
        .collect()
}
