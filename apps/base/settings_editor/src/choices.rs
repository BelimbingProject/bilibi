//! Owner-supplied choices for a setting's value control.
//!
//! A module contributes a [`ChoiceSetting`] under [`CHOICE_SETTINGS`] with the
//! setting key as the contribution id. The definition stays the one source of
//! the label, validation, capability and storage: this only says which choices
//! the editor offers and how to read a value back into them.
use crate::{ImageSetting, IMAGE_SETTINGS};
use bilibi_database::Result;
use bilibi_module_registry::{Catalog, Entry, RegistryError};
use bilibi_settings::{Definition, Definitions, ScopeKind, Target, ValueType};
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
};

/// The choices an owning module supplies for one of its settings. The
/// contribution id is the exact setting key.
pub const CHOICE_SETTINGS: &str = "base/settings_editor.choice-settings";

/// One owner contribution: how the Settings Editor draws the setting's value.
pub struct ChoiceSetting {
    pub control: ChoiceControl,
}

/// The value control a choice contribution asks for.
pub enum ChoiceControl {
    /// One choice for a string value.
    Select(ChoiceSource),
    /// Any number of choices for a list value.
    MultiSelect(ChoiceSource),
    /// Any number of choices for a string value that holds them as text: the
    /// text is split at any of `separators` and joined with the first one. A
    /// company with no choices to offer keeps the text field.
    TextList {
        choices: ChoiceSource,
        separators: &'static [char],
    },
    /// One choice per row for a map value: the row keys, then each row's
    /// value choices.
    Keyed {
        keys: ChoiceSource,
        values: ChoiceSource,
    },
}

/// Where a control's choices come from.
pub enum ChoiceSource {
    /// A fixed list of `(label, value)` pairs.
    Fixed(&'static [(&'static str, &'static str)]),
    /// Read by the owning module, for the reader's sealed scope and the
    /// settings target being edited (so a company setting can read that
    /// company's own choices).
    Owner(ChoiceRead),
}

pub type ChoiceFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<(String, String)>>> + Send + 'a>>;
pub type ChoiceRead = for<'a> fn(&'a dyn ReadClient, &'a Scope, Target) -> ChoiceFuture<'a>;

/// One choice as the editor draws it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChoiceOption {
    pub label: String,
    pub value: String,
}

/// One row of a keyed control: the map key, its value choices and the value
/// the setting holds for it now (empty when it holds none).
#[derive(Clone, Debug)]
pub struct KeyedChoice {
    pub key: ChoiceOption,
    pub choices: Vec<ChoiceOption>,
    pub value: String,
}

/// A choice contribution resolved against the current value. The owner
/// supplies only choices; the definition still validates and stores them.
#[derive(Clone, Debug)]
pub enum FieldChoices {
    Select(Vec<ChoiceOption>),
    MultiSelect {
        options: Vec<ChoiceOption>,
        selected: Vec<String>,
    },
    TextList {
        options: Vec<ChoiceOption>,
        selected: Vec<String>,
        separators: &'static [char],
    },
    Keyed(Vec<KeyedChoice>),
}

pub(crate) fn validate(catalog: &Catalog) -> bilibi_module_registry::Result<()> {
    let definitions = Definitions::from_catalog(catalog)?;
    let images: BTreeSet<&str> = catalog
        .entries::<ImageSetting>(IMAGE_SETTINGS)?
        .iter()
        .map(|entry| entry.id)
        .collect();
    let mut seen = BTreeSet::new();
    for entry in catalog.entries::<ChoiceSetting>(CHOICE_SETTINGS)? {
        let choice = entry.get::<ChoiceSetting>()?;
        if !seen.insert(entry.id) {
            return Err(invalid(entry, "must be contributed once"));
        }
        let reason = match definitions.lookup(entry.id) {
            Err(_) => Some("must name one exact setting"),
            Ok(owned) => match owned.setting.definition() {
                None => Some("must name a defined setting"),
                Some(_) if owned.owner != entry.provenance.module => {
                    Some("must be contributed by the setting's owner")
                }
                Some(definition) if definition.editor.is_none() => {
                    Some("needs a setting with editor metadata")
                }
                Some(definition) if definition.encrypted => {
                    Some("belongs only on an unencrypted setting")
                }
                Some(_) if images.contains(entry.id) => {
                    Some("cannot share a setting with an image setting")
                }
                Some(definition)
                    if !definition.scopes.iter().any(|scope| {
                        matches!(
                            scope,
                            ScopeKind::Global | ScopeKind::Tenant | ScopeKind::Company
                        )
                    }) =>
                {
                    Some("needs a scope the Settings Editor shows: global, tenant or company")
                }
                Some(definition) => control_problem(&choice.control, definition),
            },
        };
        if let Some(reason) = reason {
            return Err(invalid(entry, reason));
        }
    }
    Ok(())
}

fn invalid(entry: &Entry, reason: &str) -> RegistryError {
    RegistryError::Contribution(format!(
        "choice setting {} at {}:{} {reason}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

fn control_problem(control: &ChoiceControl, definition: &Definition) -> Option<&'static str> {
    let default = (definition.default)();
    match control {
        ChoiceControl::Select(source) => {
            if definition.value_type != ValueType::String {
                Some("Select needs a string setting")
            } else if !source.valid() {
                Some("has an invalid fixed choice list")
            } else if !(default.is_null() || default.is_string()) {
                Some("Select needs a string or null default")
            } else {
                None
            }
        }
        ChoiceControl::MultiSelect(source) => {
            if definition.value_type != ValueType::Array {
                Some("MultiSelect needs a list setting")
            } else if !source.valid() {
                Some("has an invalid fixed choice list")
            } else if !(default.is_null() || default.is_array()) {
                Some("MultiSelect needs an array or null default")
            } else {
                None
            }
        }
        ChoiceControl::TextList {
            choices,
            separators,
        } => {
            if definition.value_type != ValueType::String {
                Some("TextList needs a string setting")
            } else if separators.is_empty() {
                Some("TextList needs a separator")
            } else if !choices.valid() || !choices.fixed_without(separators) {
                Some("has an invalid fixed choice list")
            } else if !(default.is_null() || default.is_string()) {
                Some("TextList needs a string or null default")
            } else {
                None
            }
        }
        ChoiceControl::Keyed { keys, values } => {
            if definition.value_type != ValueType::Array {
                Some("Keyed needs a map setting")
            } else if !keys.valid() || !values.valid() {
                Some("has an invalid fixed choice list")
            } else if !(default.is_null() || default.is_object()) {
                Some("Keyed needs an object or null default")
            } else {
                None
            }
        }
    }
}

/// The entries of a text list, in order, each once.
pub(crate) fn text_entries(text: &str, separators: &[char]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    text.split(separators)
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && seen.insert(*entry))
        .map(str::to_owned)
        .collect()
}

impl ChoiceSource {
    /// A fixed choice that holds a separator would be read back as two.
    fn fixed_without(&self, separators: &[char]) -> bool {
        match self {
            Self::Owner(_) => true,
            Self::Fixed(pairs) => pairs.iter().all(|(_, value)| !value.contains(separators)),
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Owner(_) => true,
            Self::Fixed(pairs) => {
                let values: BTreeSet<&str> = pairs.iter().map(|(_, value)| *value).collect();
                !pairs.is_empty()
                    && values.len() == pairs.len()
                    && pairs
                        .iter()
                        .all(|(label, value)| !label.trim().is_empty() && !value.is_empty())
            }
        }
    }
}

/// Resolve one contribution against the value the setting holds now.
/// `None` keeps the plain text control when the stored value has a shape the
/// chosen control cannot read, so an older value is never rewritten blind.
pub(crate) async fn resolve(
    client: &dyn ReadClient,
    scope: &Scope,
    target: Target,
    setting: &ChoiceSetting,
    value: &Value,
) -> Result<Option<FieldChoices>> {
    Ok(match &setting.control {
        ChoiceControl::Select(source) => {
            let current = match value {
                Value::Null => "",
                Value::String(current) => current,
                _ => return Ok(None),
            };
            let mut options = read(client, scope, target, source).await?;
            keep_current(&mut options, current);
            Some(FieldChoices::Select(options))
        }
        ChoiceControl::MultiSelect(source) => {
            let items = match value {
                Value::Null => &[][..],
                Value::Array(items) => items.as_slice(),
                _ => return Ok(None),
            };
            let Some(selected) = items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(None);
            };
            let mut options = read(client, scope, target, source).await?;
            for value in &selected {
                keep_current(&mut options, value);
            }
            Some(FieldChoices::MultiSelect { options, selected })
        }
        ChoiceControl::TextList {
            choices,
            separators,
        } => {
            let text = match value {
                Value::Null => "",
                Value::String(text) => text,
                _ => return Ok(None),
            };
            let mut options = read(client, scope, target, choices).await?;
            options.retain(|option| !option.value.contains(*separators));
            if options.is_empty() {
                return Ok(None);
            }
            let selected = text_entries(text, separators);
            for value in &selected {
                keep_current(&mut options, value);
            }
            Some(FieldChoices::TextList {
                options,
                selected,
                separators,
            })
        }
        ChoiceControl::Keyed { keys, values } => {
            let stored: BTreeMap<String, String> = match value {
                Value::Null => BTreeMap::new(),
                Value::Object(map) => {
                    let Some(pairs) = map
                        .iter()
                        .map(|(key, value)| {
                            value.as_str().map(|value| (key.clone(), value.to_owned()))
                        })
                        .collect::<Option<BTreeMap<_, _>>>()
                    else {
                        return Ok(None);
                    };
                    pairs
                }
                _ => return Ok(None),
            };
            let key_choices = read(client, scope, target, keys).await?;
            let value_choices = read(client, scope, target, values).await?;
            let mut rows = Vec::new();
            let mut seen = BTreeSet::new();
            for key in key_choices {
                if key.value.is_empty() || !seen.insert(key.value.clone()) {
                    continue;
                }
                let current = stored.get(&key.value).cloned().unwrap_or_default();
                let mut choices = value_choices.clone();
                keep_current(&mut choices, &current);
                rows.push(KeyedChoice {
                    key,
                    choices,
                    value: current,
                });
            }
            // A stored row whose key the owner no longer offers stays
            // editable instead of disappearing on the next save.
            for (key, current) in stored {
                if seen.insert(key.clone()) {
                    let mut choices = value_choices.clone();
                    keep_current(&mut choices, &current);
                    rows.push(KeyedChoice {
                        key: ChoiceOption {
                            label: key.clone(),
                            value: key,
                        },
                        choices,
                        value: current,
                    });
                }
            }
            Some(FieldChoices::Keyed(rows))
        }
    })
}

async fn read(
    client: &dyn ReadClient,
    scope: &Scope,
    target: Target,
    source: &ChoiceSource,
) -> Result<Vec<ChoiceOption>> {
    let pairs: Vec<(String, String)> = match source {
        ChoiceSource::Fixed(pairs) => pairs
            .iter()
            .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
            .collect(),
        ChoiceSource::Owner(read) => read(client, scope, target).await?,
    };
    let mut seen = BTreeSet::new();
    Ok(pairs
        .into_iter()
        .filter_map(|(label, value)| {
            if value.is_empty() || !seen.insert(value.clone()) {
                return None;
            }
            Some(ChoiceOption {
                label: if label.is_empty() {
                    value.clone()
                } else {
                    label
                },
                value,
            })
        })
        .collect())
}

fn keep_current(options: &mut Vec<ChoiceOption>, current: &str) {
    if !current.is_empty() && !options.iter().any(|option| option.value == current) {
        options.insert(
            0,
            ChoiceOption {
                label: current.to_owned(),
                value: current.to_owned(),
            },
        );
    }
}

// Cross-checks against the definitions and image settings run when the
// services are built, as image delegation does.
inventory::submit! {
    bilibi_module_registry::Consumer::new::<ChoiceSetting>(CHOICE_SETTINGS, "base/settings_editor", |_| Ok(()))
}
