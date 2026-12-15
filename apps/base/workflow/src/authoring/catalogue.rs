//! The step catalogue (ADR 44): what a module lets a tenant put in a process.
//! Workflow owns the definition and its structure; the contributing module
//! owns what each kind of step means. Both are contributed beside the module's
//! other Workflow definitions, as `Contribution::StepKind` and
//! `Contribution::ProcessOwner`.
use super::document::{Document, DocumentStep, Problem};
use crate::{OwnerFuture, ProcessAdapter};
use bilibi_database::Change;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

/// The dependency outcome of a step that has only one way to end.
pub const COMPLETED: &str = "completed";

/// One way a step can end, and so one path out of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOutcome {
    /// What `depends_on.outcomes` names.
    pub key: String,
    /// The words that start the path: "Then", "If opened", "Otherwise".
    pub lead: String,
}

impl StepOutcome {
    pub fn new(key: impl Into<String>, lead: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            lead: lead.into(),
        }
    }
    /// The single path of an ordinary step.
    pub fn then() -> Self {
        Self::new(COMPLETED, "Then")
    }
}

/// One setting of a step kind, in the shared form vocabulary.
#[derive(Clone, Copy)]
pub struct StepField {
    pub key: &'static str,
    pub label: &'static str,
    /// Empty when the label already says it.
    pub hint: &'static str,
    pub required: bool,
    pub kind: StepFieldKind,
}

impl StepField {
    pub const fn new(key: &'static str, label: &'static str, kind: StepFieldKind) -> Self {
        Self {
            key,
            label,
            hint: "",
            required: true,
            kind,
        }
    }
    pub const fn hint(mut self, hint: &'static str) -> Self {
        self.hint = hint;
        self
    }
    pub const fn optional(mut self) -> Self {
        self.required = false;
        self
    }
}

#[derive(Clone, Copy)]
pub enum StepFieldKind {
    /// A line of text of at most this many characters.
    Text { max: usize },
    /// A whole number.
    Number { min: i64, max: i64 },
    /// A length of time, saved as whole minutes.
    Duration { max_minutes: i64 },
    /// One of the `(value, label)` pairs.
    Choice(&'static [(&'static str, &'static str)]),
    /// A record the subject's owner finds and names, saved as its integer id.
    /// `source` tells the owner which records to offer.
    Record { source: &'static str },
    /// An earlier step of one of these kinds, saved as its step key.
    Step { kinds: &'static [&'static str] },
    /// Named paths whose shares total 100, saved as
    /// `[{"key":"v1","name":"A","weight":50}]`. Each path is an outcome.
    Weighted { min: usize, max: usize },
}

impl StepFieldKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::Number { .. } => "number",
            Self::Duration { .. } => "duration",
            Self::Choice(_) => "choice",
            Self::Record { .. } => "record",
            Self::Step { .. } => "step",
            Self::Weighted { .. } => "weighted_paths",
        }
    }
}

/// One saved row of a [`StepFieldKind::Weighted`] setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WeightedPath {
    pub key: String,
    pub name: String,
    pub weight: i64,
}

pub const PATH_NAME_MAX: usize = 40;

/// The rows of a weighted setting, or `None` when it is not one.
pub fn weighted_paths(value: &Value) -> Option<Vec<WeightedPath>> {
    value
        .as_array()?
        .iter()
        .map(|row| {
            let row = row.as_object()?;
            (row.len() == 3).then_some(())?;
            Some(WeightedPath {
                key: row.get("key")?.as_str()?.to_owned(),
                name: row.get("name")?.as_str()?.to_owned(),
                weight: row.get("weight")?.as_i64()?,
            })
        })
        .collect()
}

/// What one step kind means.
pub trait StepRules: Send + Sync {
    /// The ways a step with these settings can end. Empty ends the process.
    fn outcomes(&self, _settings: &serde_json::Map<String, Value>) -> Vec<StepOutcome> {
        vec![StepOutcome::then()]
    }
    /// Business meaning, checked in the caller's transaction after the shared
    /// structure and settings checks. Problems are plain sentences.
    fn check<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _document: &'a Document,
        _step: &'a DocumentStep,
    ) -> OwnerFuture<'a, Vec<Problem>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Rules for a kind whose settings need nothing beyond the shared checks.
pub struct Plain;
impl StepRules for Plain {}

/// Rules for a kind that ends the process.
pub struct Terminal;
impl StepRules for Terminal {
    fn outcomes(&self, _settings: &serde_json::Map<String, Value>) -> Vec<StepOutcome> {
        Vec::new()
    }
}

/// A kind of step a tenant may add to a subject's processes.
#[derive(Clone, Copy)]
pub struct StepKind {
    /// Starts with the contributing module's ID, dots for slashes.
    pub key: &'static str,
    /// The subject whose processes may use it, owned by the contributor.
    pub subject: &'static str,
    pub label: &'static str,
    /// One line in the Add step dialog.
    pub summary: &'static str,
    /// The executor key a run of this step asks for.
    pub executor: &'static str,
    /// Needed to add or change a step of this kind.
    pub capability: &'static str,
    /// A sensitive effect (a send to many people, a call out): publishing a
    /// definition that has this kind asks for 2FA.
    pub sensitive: bool,
    /// Plain rules a person or an AI reads before using the kind.
    pub guidance: &'static [&'static str],
    pub fields: &'static [StepField],
    pub rules: &'static dyn StepRules,
}

impl StepKind {
    pub fn field(&self, key: &str) -> Option<&StepField> {
        self.fields.iter().find(|field| field.key == key)
    }
}

/// A published version handed to the subject's owner in the publish
/// transaction.
pub struct Publication<'a> {
    pub key: &'a str,
    pub version: i32,
    pub fingerprint: &'a str,
    pub document: &'a Document,
}

/// The owner record a definition belongs to.
#[derive(Clone, Debug)]
pub struct Described {
    pub title: String,
    /// The record's page.
    pub href: String,
}

/// What the module that owns a subject says about its processes.
pub trait ProcessRules: Send + Sync {
    /// Rules about the whole definition, after the structure checks.
    fn check<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _document: &'a Document,
    ) -> OwnerFuture<'a, Vec<Problem>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The `(id, name)` records a [`StepFieldKind::Record`] may pick, at most
    /// 200 and only those the scope may read. The page filters them as the
    /// person types.
    fn records<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _source: &'a str,
    ) -> OwnerFuture<'a, Vec<(i64, String)>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Names of saved record ids. An id the scope may not read is absent.
    fn names<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _source: &'a str,
        _ids: &'a [i64],
    ) -> OwnerFuture<'a, BTreeMap<i64, String>> {
        Box::pin(async { Ok(BTreeMap::new()) })
    }
    /// Effects of a publication, in its transaction.
    fn published<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _publication: &'a Publication<'a>,
    ) -> OwnerFuture<'a, Vec<Change>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The record a definition belongs to, or `None` when the key alone
    /// names it.
    fn describe<'a>(
        &'a self,
        _sql: &'a Transaction<'_>,
        _scope: &'a Scope,
        _key: &'a str,
    ) -> OwnerFuture<'a, Option<Described>> {
        Box::pin(async { Ok(None) })
    }
}

/// The module that owns a subject lets tenants define its processes.
#[derive(Clone, Copy)]
pub struct ProcessOwner {
    pub subject: &'static str,
    /// The most steps one definition may have, at most [`STEPS_MAX`].
    pub max_steps: usize,
    pub rules: &'static dyn ProcessRules,
    /// Run policy for a definition key that no code process supplies. Without
    /// one, only keys with a code default can start runs.
    pub adapter: Option<&'static dyn ProcessAdapter>,
}

/// No definition has more steps than this.
pub const STEPS_MAX: usize = 100;

/// The JSON Schema of every setting any kind declares, so an agent cannot
/// invent one. The dialect has no `oneOf`: a setting given to the wrong kind
/// is refused by the structure check.
pub(crate) fn settings_schema<'a>(kinds: impl Iterator<Item = &'a StepKind>) -> Value {
    let mut properties = serde_json::Map::new();
    let mut choices: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for kind in kinds {
        for field in kind.fields {
            if let StepFieldKind::Choice(options) = field.kind {
                choices
                    .entry(field.key)
                    .or_default()
                    .extend(options.iter().map(|(value, _)| *value));
            }
            let schema = match field.kind {
                StepFieldKind::Text { max } => json!({"type":"string","maxLength":max}),
                StepFieldKind::Choice(_) | StepFieldKind::Step { .. } => {
                    json!({"type":"string","maxLength":64})
                }
                StepFieldKind::Number { .. }
                | StepFieldKind::Duration { .. }
                | StepFieldKind::Record { .. } => json!({"type":"integer"}),
                StepFieldKind::Weighted { .. } => json!({"type":"array","items":{
                    "type":"object","required":["key","name","weight"],"properties":{
                        "key":{"type":"string","maxLength":64},
                        "name":{"type":"string","maxLength":PATH_NAME_MAX},
                        "weight":{"type":"integer","minimum":1,"maximum":99}
                    }
                }}),
            };
            properties.insert(field.key.to_owned(), schema);
        }
    }
    for (key, values) in choices {
        if let Some(property) = properties.get_mut(key) {
            if property["type"] == "string" {
                property["enum"] = json!(values);
            }
        }
    }
    json!({"type":"object","properties":properties})
}
