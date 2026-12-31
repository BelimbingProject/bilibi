//! The field plan and save semantics behind the editor. The screen names no fields: every contributed definition
//! with editor metadata and the selected target's scope (global, the tenant,
//! or company once a company is picked) is one, so a module that declares a
//! setting gets it on screen with no UI change.
//!
//! Three rules are easy to get wrong. Clearing is not writing an empty value:
//! a blank submission deletes this scope's override so the value inherits
//! again. Inherited is not the same as set here: `overridden` says which, and
//! the screen shows it. An encrypted value never reaches the browser: a stored
//! secret renders the keep-current mask, and a submission still equal to that
//! mask means "unchanged".
use bilibi_authz::effective_grants_in_company;
use bilibi_database::{Error, Result};
use bilibi_settings::{Definition, Editor, ScopeKind, Settings, Target, ValueType};
use bilibi_tenancy::{ReadClient, Scope};
use bilibi_ui::SECRET_MASK;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tokio_postgres::GenericClient;

/// One rendered field. `value` is null for an encrypted field: storage is
/// read masked, so plaintext never enters the plan.
#[derive(Clone)]
pub struct Field {
    pub key: &'static str,
    pub module: &'static str,
    pub definition: &'static Definition,
    pub editor: &'static Editor,
    pub manage_capability: Option<&'static str>,
    pub value: Value,
    pub overridden: bool,
    pub install_seeded: bool,
    pub stored_secret: bool,
    /// Where an inherited value comes from; `None` is the declared default.
    pub source: Option<ScopeKind>,
    /// The owner's choice contribution for this setting, if any.
    pub choices: Option<&'static crate::ChoiceSetting>,
    /// Those choices resolved against the value above.
    pub resolved: Option<crate::choices::FieldChoices>,
}
impl Field {
    pub fn dom(&self) -> String {
        dom(self.key)
    }
    pub fn encrypted(&self) -> bool {
        self.definition.encrypted
    }
    /// A stored secret whose definition allows the stored-secret reveal
    /// (not `NEVER_REVEALED`).
    pub fn revealable(&self) -> bool {
        self.encrypted() && self.stored_secret && self.editor.revealable()
    }
    /// Whether restoring defaults or clearing at `target` may remove this row.
    /// Install-seeded global settings are kept so Restore Defaults never wipes
    /// installation paths or identity.
    pub fn restorable(&self, target: Target) -> bool {
        self.overridden && !(matches!(target, Target::Global) && self.install_seeded)
    }
}
pub fn dom(key: &str) -> String {
    key.replace('.', "-")
}

/// The fields the actor may see, and the capabilities of those withheld. A
/// field without a grant is withheld here, not by the template, so forged
/// submissions for it are ignored too and the page can say what it withheld.
pub struct Plan {
    pub fields: Vec<Field>,
    pub withheld: BTreeSet<&'static str>,
    pub capabilities: BTreeSet<&'static str>,
}
impl Plan {
    pub fn field(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.key == key)
    }
}

/// Who is building the field plan.
pub enum Mode {
    /// Platform operator with `base.settings.global.manage`.
    Operator,
    /// Company administrator without `base.settings.global.manage`: only
    /// company-scoped settings whose `manage_capability` (and any
    /// `editor.capability`) are in this proved set for the target company.
    Delegated(BTreeSet<&'static str>),
}

/// One fresh read: capabilities without decision-log rows (a hidden field is
/// not an access attempt) and every value in one masked storage snapshot.
pub async fn plan(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
    target: Target,
    mode: Mode,
    choices: &HashMap<&'static str, &'static crate::ChoiceSetting>,
) -> Result<Plan> {
    // The company target shows company-scoped definitions only, the tenant target tenant-scoped ones, and the
    // global page global ones.
    let wanted = match target {
        Target::Company(_) => ScopeKind::Company,
        Target::Tenant => ScopeKind::Tenant,
        _ => ScopeKind::Global,
    };
    let company = match target {
        Target::Company(id) => Some(id.get()),
        _ => scope.current_company().map(|id| id.get()),
    };
    let capabilities = effective_grants_in_company(client, scope, company)
        .await?
        .allowed;
    let mut visible = Vec::new();
    let mut withheld = BTreeSet::new();
    match &mode {
        Mode::Operator => {
            for owned in settings.definitions().all() {
                let Some(definition) = owned.setting.definition() else {
                    continue;
                };
                let Some(editor) = definition.editor.as_ref() else {
                    continue;
                };
                if owned.pattern.contains('*') || !definition.scopes.contains(&wanted) {
                    continue;
                }
                if !crate::system_settings::visible(client, scope, target, owned.pattern).await? {
                    continue;
                }
                match editor.capability {
                    Some(capability) if !capabilities.contains(capability) => {
                        withheld.insert(capability);
                    }
                    _ => visible.push((
                        owned.pattern,
                        owned.owner,
                        definition,
                        editor,
                        owned.setting.manage_capability(),
                    )),
                }
            }
        }
        Mode::Delegated(proved) => {
            if !matches!(target, Target::Company(_)) || proved.is_empty() {
                return Err(Error::Forbidden);
            }
            for owned in settings.definitions().company_delegated() {
                let Some(manage) = owned.setting.manage_capability() else {
                    continue;
                };
                if !proved.contains(manage) {
                    continue;
                }
                let Some(definition) = owned.setting.definition() else {
                    continue;
                };
                let Some(editor) = definition.editor.as_ref() else {
                    continue;
                };
                if !definition.scopes.contains(&ScopeKind::Company) {
                    continue;
                }
                match editor.capability {
                    Some(capability) if !proved.contains(capability) => {
                        withheld.insert(capability);
                    }
                    _ => {
                        visible.push((owned.pattern, owned.owner, definition, editor, Some(manage)))
                    }
                }
            }
        }
    }
    let keys: Vec<&str> = visible.iter().map(|(key, _, _, _, _)| *key).collect();
    let mut resolved = settings
        .resolve_masked(client, scope, target, &keys)
        .await?;
    let fields = visible
        .into_iter()
        .filter_map(|(key, module, definition, editor, manage_capability)| {
            let resolved = resolved.remove(key)?;
            Some(Field {
                key,
                module,
                definition,
                editor,
                manage_capability,
                stored_secret: definition.encrypted
                    && (resolved.source.is_some() || present(&resolved.value)),
                value: if definition.encrypted {
                    Value::Null
                } else {
                    resolved.value
                },
                overridden: resolved.overridden,
                install_seeded: settings.definitions().is_install_seeded(key),
                source: resolved.source.map(|source| source.kind),
                choices: choices.get(key).copied(),
                resolved: None,
            })
        })
        .collect();
    let mut fields: Vec<Field> = fields;
    for field in &mut fields {
        if let Some(setting) = field.choices {
            field.resolved = crate::choices::resolve(
                client as &dyn ReadClient,
                scope,
                target,
                setting,
                &field.value,
            )
            .await?;
        } else if let Some(resolved) = crate::system_settings::choices(target, field.key) {
            field.resolved = Some(resolved);
        }
    }
    Ok(Plan {
        fields,
        withheld,
        capabilities,
    })
}

fn present(value: &Value) -> bool {
    !(value.is_null() || value.as_str() == Some(""))
}

/// The string one submitted field sends the owner: a single value as typed,
/// or the JSON a choice control's several fields assemble into, blank when
/// every choice was removed. `None` when the form carried nothing for it.
pub fn submitted(payload: &Value, field: &Field) -> Option<String> {
    let name = format!("settings[{}]", field.key);
    match field.resolved.as_ref() {
        Some(crate::choices::FieldChoices::MultiSelect { selected, .. }) => {
            if let Some(ordered) = ticked(payload, &name, selected) {
                return assembled(field, ordered.into());
            }
            payload
                .get(&name)
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        Some(crate::choices::FieldChoices::TextList {
            selected,
            separators,
            ..
        }) => {
            if let Some(ordered) = ticked(payload, &name, selected) {
                return Some(joined(field, selected, &ordered, separators));
            }
            payload
                .get(&name)
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        Some(crate::choices::FieldChoices::Keyed(_)) => keyed(payload, field).or_else(|| {
            payload
                .get(&name)
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        _ => payload
            .get(&name)
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

/// The values a multi-select posted: the stored ones first, in their order,
/// then the new ones. `None` when the form carried no list.
fn ticked<'a>(payload: &'a Value, name: &str, selected: &'a [String]) -> Option<Vec<&'a str>> {
    let items = payload.get(format!("{name}[]")).and_then(Value::as_array)?;
    let posted: Vec<&str> = items
        .iter()
        .filter_map(Value::as_str)
        .filter(|value| !value.is_empty())
        .collect();
    let mut ordered: Vec<&str> = selected
        .iter()
        .map(String::as_str)
        .filter(|value| posted.contains(value))
        .collect();
    ordered.extend(
        posted
            .iter()
            .filter(|value| !selected.iter().any(|kept| kept == *value)),
    );
    Some(ordered)
}

/// The text a text list sends its owner. The same choices send the stored
/// text as it is, so a save that changes nothing does not respell it.
fn joined(field: &Field, selected: &[String], ordered: &[&str], separators: &[char]) -> String {
    match &field.value {
        Value::String(stored) if selected == ordered => stored.clone(),
        _ => ordered.join(&separators.first().map_or_else(String::new, char::to_string)),
    }
}

/// A keyed control posts one hidden key and one select per row, indexed
/// together as `settings[<key>][k<index>]` and `settings[<key>][v<index>]`.
fn keyed(payload: &Value, field: &Field) -> Option<String> {
    let prefix = format!("settings[{}][", field.key);
    let map = payload.as_object()?;
    let mut keys = BTreeMap::new();
    let mut values = BTreeMap::new();
    for (name, value) in map {
        let Some(row) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(']'))
        else {
            continue;
        };
        let Some(value) = value.as_str() else {
            continue;
        };
        let Some((kind, index)) = row.split_at_checked(1) else {
            continue;
        };
        let Ok(index) = index.parse::<u32>() else {
            continue;
        };
        match kind {
            "k" => keys.insert(index, value.to_owned()),
            "v" => values.insert(index, value.to_owned()),
            _ => None,
        };
    }
    if keys.is_empty() {
        return None;
    }
    let mut object = serde_json::Map::new();
    for (index, key) in keys {
        let value = values.get(&index).cloned().unwrap_or_default();
        if !key.is_empty() && !value.is_empty() {
            object.insert(key, Value::String(value));
        }
    }
    assembled(field, Value::Object(object))
}

/// No choice left is the text control's blank, so the field inherits again,
/// unless the setting already holds that empty value.
fn assembled(field: &Field, value: Value) -> Option<String> {
    let empty = value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(serde_json::Map::is_empty);
    if empty && value != field.value {
        return Some(String::new());
    }
    serde_json::to_string(&value).ok()
}

/// The text a control shows for a non-secret value.
pub fn input_value(field: &Field) -> String {
    match &field.value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        value @ (Value::Array(_) | Value::Object(_))
            if field.definition.value_type == ValueType::Array =>
        {
            value.to_string()
        }
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", "),
        value => value.to_string(),
    }
}

pub enum Step {
    Skip,
    Clear,
    Write(Value),
}

/// Decides one submitted field without touching storage. A blank on an
/// inherited field and a value equal to what the field already resolves to are
/// both `Skip`: neither changes anything, and writing an inherited value would
/// pin an override that silently stops following its default.
pub fn decide(field: &Field, submitted: &str) -> std::result::Result<Step, String> {
    let definition = field.definition;
    if field.encrypted() && submitted == SECRET_MASK {
        return Ok(Step::Skip);
    }
    if submitted.trim().is_empty() && definition.value_type != ValueType::Boolean {
        return Ok(if field.overridden {
            Step::Clear
        } else {
            Step::Skip
        });
    }
    let value = cast(submitted, definition)?;
    if !field.encrypted() && value == field.value {
        return Ok(Step::Skip);
    }
    Ok(Step::Write(value))
}

/// Converts browser text to the declared type and validates it, refusing
/// rather than coercing: "abc" is never saved as 0.
pub fn cast(submitted: &str, definition: &Definition) -> std::result::Result<Value, String> {
    let text = submitted.trim();
    let value = match definition.value_type {
        ValueType::Integer => text
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| "must be a whole number")?,
        ValueType::Float => text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(Value::from)
            .ok_or("must be a number")?,
        ValueType::Boolean => match text.to_ascii_lowercase().as_str() {
            "true" | "1" | "on" | "yes" => Value::Bool(true),
            "false" | "0" | "off" | "no" => Value::Bool(false),
            _ => return Err("must be true or false".into()),
        },
        // Structured settings travel as JSON across the browser's text boundary.
        ValueType::Array => match serde_json::from_str::<Value>(text) {
            Ok(value @ (Value::Array(_) | Value::Object(_))) => value,
            _ => return Err("must be a JSON object or array".into()),
        },
        ValueType::String | ValueType::Mixed => Value::String(text.to_owned()),
    };
    if matches!(definition.value_type, ValueType::Integer | ValueType::Float) {
        let number = value.as_f64().unwrap_or_default();
        if definition.minimum.is_some_and(|min| number < min)
            || definition.maximum.is_some_and(|max| number > max)
        {
            return Err("must be within the configured range".into());
        }
    }
    definition.validate(&value).map_err(str::to_owned)?;
    Ok(value)
}

/// "1 setting", "3 overrides"; `None` for nothing, so a message omits it.
pub fn count(n: usize, noun: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!("1 {noun}")),
        n => Some(format!("{n} {noun}s")),
    }
}

/// Say what happened, not "Settings saved": a save that only cleared
/// overrides otherwise looks like a no-op.
pub fn saved_message(written: usize, cleared: usize) -> String {
    let parts: Vec<String> = [
        (count(written, "setting"), "updated"),
        (count(cleared, "override"), "cleared"),
    ]
    .into_iter()
    .filter_map(|(phrase, verb)| phrase.map(|phrase| format!("{phrase} {verb}")))
    .collect();
    if parts.is_empty() {
        "No changes to save.".into()
    } else {
        format!("{}.", parts.join(", "))
    }
}

/// "Shown", not "every setting": restore reaches only the fields this account
/// may see, and a withheld field may still hold an override.
pub fn restored_message(cleared: usize, kept: usize) -> String {
    match count(cleared, "override") {
        None if kept > 0 => "Nothing to restore because installation settings are kept.".into(),
        None => "Nothing to restore; every setting shown is already inherited.".into(),
        Some(phrase) if kept > 0 => {
            format!("{phrase} cleared, while installation settings are kept.")
        }
        Some(phrase) => format!("{phrase} cleared. Values now come from what they inherit."),
    }
}
