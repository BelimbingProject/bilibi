//! The definition document (ADR 44): canonical JSON, its structure checks, its
//! fingerprint and the step contracts it compiles to.
use super::catalogue::{weighted_paths, StepFieldKind, StepKind, PATH_NAME_MAX};
use crate::{
    process::{self, DependencyDefinition, ProcessDefinition, StepDefinition},
    ProcessAdapter,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const SCHEMA_VERSION: u32 = 1;
/// The outcome of a step an operator waived.
pub(crate) const WAIVED: &str = "waived";
/// The largest saved document.
pub const DOCUMENT_MAX_BYTES: usize = 65_536;
pub const LABEL_MAX: usize = 120;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub key: String,
    pub subject: String,
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    /// The first step's key; empty while there is no step.
    #[serde(default)]
    pub start: String,
    /// In the order the editor lists and numbers them.
    #[serde(default)]
    pub steps: Vec<DocumentStep>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DocumentStep {
    /// Stable for the life of the step; paths and settings name it.
    pub key: String,
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub settings: Map<String, Value>,
    /// The paths that lead here.
    #[serde(default)]
    pub depends_on: Vec<DocumentDependency>,
    /// Whether every path, or any one, releases this step.
    #[serde(default)]
    pub mode: Join,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_signal: Option<String>,
    #[serde(default, skip_serializing_if = "zero")]
    pub delay_seconds: i32,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub max_attempts: i32,
    #[serde(default, skip_serializing_if = "zero")]
    pub priority: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DocumentDependency {
    pub step: String,
    pub outcomes: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Join {
    All,
    #[default]
    Any,
}

impl Join {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Any => "any",
        }
    }
}

fn schema_version() -> u32 {
    SCHEMA_VERSION
}
fn one() -> i32 {
    1
}
fn zero(value: &i32) -> bool {
    *value == 0
}
fn is_one(value: &i32) -> bool {
    *value == 1
}

/// One thing that stops a definition, in a plain sentence.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Problem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
}

impl Problem {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            step: None,
            field: None,
            message: message.into(),
            hint: String::new(),
        }
    }
    pub fn step(mut self, key: impl Into<String>) -> Self {
        self.step = Some(key.into());
        self
    }
    pub fn field(mut self, key: impl Into<String>) -> Self {
        self.field = Some(key.into());
        self
    }
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }
}

impl Document {
    pub fn new(key: impl Into<String>, subject: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            subject: subject.into(),
            schema_version: SCHEMA_VERSION,
            start: String::new(),
            steps: Vec::new(),
        }
    }
    pub fn step(&self, key: &str) -> Option<&DocumentStep> {
        self.steps.iter().find(|step| step.key == key)
    }
    /// The step's 1-based place in the list.
    pub fn number(&self, key: &str) -> Option<usize> {
        self.steps
            .iter()
            .position(|step| step.key == key)
            .map(|at| at + 1)
    }
    /// "Step 3 (Wait)", the way a problem names a step.
    pub fn name(&self, key: &str) -> String {
        match (self.number(key), self.step(key)) {
            (Some(number), Some(step)) => format!("Step {number} ({})", step.label),
            _ => format!("Step {key}"),
        }
    }
    /// The canonical saved text: sorted keys and no floating-point values.
    pub(crate) fn canonical(&self) -> bilibi_database::Result<String> {
        let value = serde_json::to_value(self).map_err(|_| bilibi_database::Error::Invalid)?;
        if !process::exact(&value) {
            return Err(bilibi_database::Error::Invalid);
        }
        let mut out = String::new();
        process::canonical(&value, &mut out);
        if out.len() > DOCUMENT_MAX_BYTES || out.contains("\\u0000") {
            return Err(bilibi_database::Error::refused(
                "The definition is too large to save.",
            ));
        }
        Ok(out)
    }
    pub(crate) fn parse(text: &str) -> bilibi_database::Result<Self> {
        serde_json::from_str(text).map_err(|_| bilibi_database::Error::Internal)
    }
}

/// SHA-256 of a saved document's text.
pub(crate) fn fingerprint(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) type Kinds = BTreeMap<&'static str, &'static StepKind>;

fn step_key(key: &str) -> bool {
    crate::definitions::key(key) && key.len() <= 64
}

/// What no saved document may break, finished or not: it must be a graph the
/// editor can draw from known kinds and settings.
pub(crate) fn shape(document: &Document, kinds: &Kinds, max_steps: usize) -> Vec<Problem> {
    let mut problems = Vec::new();
    if document.schema_version != SCHEMA_VERSION {
        problems.push(Problem::new("This document version is not supported."));
    }
    if document.steps.len() > max_steps {
        problems.push(Problem::new(format!(
            "A definition can have at most {max_steps} steps."
        )));
        return problems;
    }
    let mut seen = BTreeSet::new();
    for step in &document.steps {
        if !step_key(&step.key) || !seen.insert(step.key.as_str()) {
            problems.push(
                Problem::new("Every step needs its own key of lowercase letters and digits.")
                    .step(&step.key),
            );
        }
    }
    for step in &document.steps {
        let at = |message: &str| {
            Problem::new(format!("{}: {message}", document.name(&step.key))).step(&step.key)
        };
        if step.label.len() > LABEL_MAX || step.label.chars().any(char::is_control) {
            problems.push(at("use a shorter label on one line.").field("label"));
        }
        let Some(kind) = kinds.get(step.kind.as_str()) else {
            problems.push(at("this kind of step is not available here.").field("kind"));
            continue;
        };
        for (name, value) in &step.settings {
            let Some(field) = kind.field(name) else {
                problems.push(at(&format!("there is no setting named {name}.")).field(name));
                continue;
            };
            let fits = match field.kind {
                StepFieldKind::Text { max } => value
                    .as_str()
                    .is_some_and(|v| v.len() <= max * 4 && v.chars().count() <= max),
                StepFieldKind::Choice(_) | StepFieldKind::Step { .. } => {
                    value.as_str().is_some_and(|v| v.len() <= 64)
                }
                StepFieldKind::Number { .. }
                | StepFieldKind::Duration { .. }
                | StepFieldKind::Record { .. } => value.is_i64(),
                StepFieldKind::Weighted { max, .. } => weighted_paths(value)
                    .is_some_and(|paths| paths.len() <= max && distinct_keys(&paths)),
            };
            if !fits {
                problems.push(
                    at(&format!("{} is not valid.", field.label))
                        .field(name)
                        .hint(field.hint),
                );
            }
        }
        let mut sources = BTreeSet::new();
        for dependency in &step.depends_on {
            if dependency.step == step.key
                || !seen.contains(dependency.step.as_str())
                || !sources.insert(dependency.step.as_str())
                || dependency.outcomes.is_empty()
                || dependency.outcomes.iter().any(|o| !step_key(o))
            {
                problems.push(at("a path names a step that is not there."));
            }
        }
        if step.delay_seconds < 0
            || step.max_attempts < 1
            || step
                .required_signal
                .as_deref()
                .is_some_and(|s| !process::text(s))
        {
            problems.push(at("the wait, attempts or signal is not valid."));
        }
    }
    problems
}

fn distinct_keys(paths: &[super::catalogue::WeightedPath]) -> bool {
    let mut seen = BTreeSet::new();
    paths
        .iter()
        .all(|path| step_key(&path.key) && seen.insert(path.key.as_str()))
}

/// Everything Workflow itself checks before a publication: the shape, then
/// required settings and their limits, the paths and reachability.
pub(crate) fn structure(document: &Document, kinds: &Kinds, max_steps: usize) -> Vec<Problem> {
    let mut problems = shape(document, kinds, max_steps);
    if !problems.is_empty() {
        return problems;
    }
    if document.steps.is_empty() {
        return vec![Problem::new("Add a step.")];
    }
    for step in &document.steps {
        let Some(kind) = kinds.get(step.kind.as_str()) else {
            continue;
        };
        let at = |message: String| {
            Problem::new(format!("{}: {message}", document.name(&step.key))).step(&step.key)
        };
        if step.label.trim().is_empty() {
            problems.push(at("enter a label.".into()).field("label"));
        }
        for field in kind.fields {
            let value = step.settings.get(field.key);
            let empty = value.is_none_or(|v| {
                v.is_null()
                    || v.as_str().is_some_and(|s| s.trim().is_empty())
                    || v.as_array().is_some_and(Vec::is_empty)
            });
            if empty {
                if field.required {
                    problems.push(
                        at(format!("{} is required.", field.label))
                            .field(field.key)
                            .hint(field.hint),
                    );
                }
                continue;
            }
            if let Some(message) = value.and_then(|v| limit(document, step, &field.kind, v)) {
                problems.push(
                    at(format!("{}: {message}", field.label))
                        .field(field.key)
                        .hint(field.hint),
                );
            }
        }
        for dependency in &step.depends_on {
            let Some(source) = document.step(&dependency.step) else {
                continue;
            };
            let Some(source_kind) = kinds.get(source.kind.as_str()) else {
                continue;
            };
            let outcomes = source_kind.rules.outcomes(&source.settings);
            // An operator may waive any step, so a path may also take that.
            if dependency
                .outcomes
                .iter()
                .any(|wanted| wanted != WAIVED && !outcomes.iter().any(|o| &o.key == wanted))
            {
                problems.push(
                    at(format!(
                        "a path leaves {} by an outcome it does not have.",
                        document.name(&source.key)
                    ))
                    .field("paths"),
                );
            }
        }
    }
    if let Some(key) = cycle(document) {
        problems.push(
            Problem::new(format!(
                "{} leads back to itself. Paths cannot loop.",
                document.name(key)
            ))
            .step(key)
            .field("paths"),
        );
        return problems;
    }
    if document.step(&document.start).is_none() {
        problems.push(Problem::new("Choose the first step."));
        return problems;
    }
    let reached = reached(document);
    for step in &document.steps {
        if !reached.contains(step.key.as_str()) {
            problems.push(
                Problem::new(format!(
                    "{} is not reached from the first step. Edit an earlier step and choose it under Then go to.",
                    document.name(&step.key)
                ))
                .step(&step.key),
            );
        }
    }
    problems
}

fn limit(
    document: &Document,
    step: &DocumentStep,
    kind: &StepFieldKind,
    value: &Value,
) -> Option<String> {
    match *kind {
        StepFieldKind::Text { .. } => value
            .as_str()
            .is_some_and(|s| s.chars().any(char::is_control))
            .then(|| "use one line of text.".into()),
        StepFieldKind::Number { min, max } => value
            .as_i64()
            .filter(|n| (min..=max).contains(n))
            .is_none()
            .then(|| format!("enter a number from {min} to {max}.")),
        StepFieldKind::Duration { max_minutes } => value
            .as_i64()
            .filter(|n| (1..=max_minutes).contains(n))
            .is_none()
            .then(|| {
                format!(
                    "enter a time from 1 minute to {}.",
                    super::describe::duration(max_minutes)
                )
            }),
        StepFieldKind::Choice(options) => value
            .as_str()
            .is_none_or(|v| !options.iter().any(|(option, _)| *option == v))
            .then(|| "choose one of the options.".into()),
        StepFieldKind::Record { .. } => value
            .as_i64()
            .is_none_or(|id| id <= 0)
            .then(|| "choose a record.".into()),
        StepFieldKind::Step { kinds } => value
            .as_str()
            .and_then(|key| document.step(key))
            .filter(|other| other.key != step.key && kinds.contains(&other.kind.as_str()))
            .is_none()
            .then(|| "choose a step that is still in the list.".into()),
        StepFieldKind::Weighted { min, max } => {
            let paths = weighted_paths(value)?;
            if paths.len() < min || paths.len() > max {
                Some(format!("use {min} to {max} paths."))
            } else if paths
                .iter()
                .any(|p| p.name.trim().is_empty() || p.name.chars().count() > PATH_NAME_MAX)
            {
                Some(format!(
                    "give every path a name of at most {PATH_NAME_MAX} characters."
                ))
            } else if paths.iter().any(|p| !(1..=99).contains(&p.weight))
                || paths.iter().map(|p| p.weight).sum::<i64>() != 100
            {
                Some("shares must be whole numbers from 1 to 99 that total 100.".into())
            } else {
                None
            }
        }
    }
}

/// A step on a loop of paths, if there is one.
fn cycle(document: &Document) -> Option<&str> {
    fn visit<'a>(
        document: &'a Document,
        key: &'a str,
        state: &mut BTreeMap<&'a str, bool>,
    ) -> bool {
        match state.get(key) {
            Some(false) => return true,
            Some(true) => return false,
            None => {}
        }
        state.insert(key, false);
        if let Some(step) = document.step(key) {
            for dependency in &step.depends_on {
                if visit(document, &dependency.step, state) {
                    return true;
                }
            }
        }
        state.insert(key, true);
        false
    }
    let mut state = BTreeMap::new();
    document
        .steps
        .iter()
        .find(|step| visit(document, &step.key, &mut state))
        .map(|step| step.key.as_str())
}

/// The steps some chain of paths leads to from the first step.
pub(crate) fn reached(document: &Document) -> BTreeSet<&str> {
    let mut reached = BTreeSet::new();
    let mut next = vec![document.start.as_str()];
    while let Some(key) = next.pop() {
        if document.step(key).is_none() || !reached.insert(key) {
            continue;
        }
        next.extend(
            document
                .steps
                .iter()
                .filter(|step| step.depends_on.iter().any(|d| d.step == key))
                .map(|step| step.key.as_str()),
        );
    }
    reached
}

/// The step contracts a run of this document materializes. The fingerprint is
/// the saved version's, so a run pins the exact document.
pub(crate) fn compile(
    document: &Document,
    kinds: &Kinds,
    owner: &'static str,
    subject: &'static str,
    version: i32,
    fingerprint: String,
    adapter: &'static dyn ProcessAdapter,
) -> bilibi_database::Result<ProcessDefinition> {
    let steps = document
        .steps
        .iter()
        .map(|step| {
            let kind = kinds
                .get(step.kind.as_str())
                .ok_or(bilibi_database::Error::Invalid)?;
            Ok(StepDefinition {
                key: step.key.clone(),
                label: step.label.clone(),
                dependencies: step
                    .depends_on
                    .iter()
                    .map(|d| DependencyDefinition {
                        step_key: d.step.clone(),
                        acceptable_outcomes: d.outcomes.clone(),
                    })
                    .collect(),
                dependency_mode: step.mode.as_str().into(),
                required_signal: step.required_signal.clone(),
                delay_seconds: step.delay_seconds,
                max_attempts: step.max_attempts,
                input: Value::Object(step.settings.clone()),
                executor_key: kind.executor.into(),
                metadata: json!({"kind": step.kind}),
                priority: step.priority,
                input_ref: None,
                result_ref: None,
            })
        })
        .collect::<bilibi_database::Result<Vec<_>>>()?;
    Ok(ProcessDefinition {
        owner,
        key: document.key.clone(),
        version,
        subject,
        adapter,
        fingerprint,
        steps,
    })
}
