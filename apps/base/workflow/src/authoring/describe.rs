//! A definition in words: the settings and paths on a step card, and the
//! changes a publication would make. The page, the diff operation and the
//! review card read the same sentences.
use super::{
    catalogue::{weighted_paths, StepField, StepFieldKind, StepKind, StepOutcome},
    document::{Document, DocumentStep, Kinds},
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Names of the records a definition refers to, by `(source, id)`.
pub(crate) type Names = BTreeMap<(&'static str, i64), String>;

/// The record ids the documents refer to, by source.
pub(crate) fn record_ids<'a>(
    documents: impl Iterator<Item = &'a Document>,
    kinds: &Kinds,
) -> BTreeMap<&'static str, Vec<i64>> {
    let mut ids: BTreeMap<&'static str, Vec<i64>> = BTreeMap::new();
    for step in documents.flat_map(|document| &document.steps) {
        let Some(kind) = kinds.get(step.kind.as_str()) else {
            continue;
        };
        for field in kind.fields {
            if let StepFieldKind::Record { source } = field.kind {
                if let Some(id) = step.settings.get(field.key).and_then(Value::as_i64) {
                    let list = ids.entry(source).or_default();
                    if !list.contains(&id) {
                        list.push(id);
                    }
                }
            }
        }
    }
    ids
}

/// A length of time in its largest whole unit.
pub(crate) fn duration(minutes: i64) -> String {
    let (count, unit) = duration_parts(minutes);
    format!("{count} {}{}", unit, if count == 1 { "" } else { "s" })
}

pub(crate) fn duration_parts(minutes: i64) -> (i64, &'static str) {
    if minutes != 0 && minutes % 1440 == 0 {
        (minutes / 1440, "day")
    } else if minutes != 0 && minutes % 60 == 0 {
        (minutes / 60, "hour")
    } else {
        (minutes, "minute")
    }
}

/// One saved setting as a person reads it.
pub(crate) fn setting(
    document: &Document,
    field: &StepField,
    value: &Value,
    names: &Names,
) -> String {
    match field.kind {
        StepFieldKind::Duration { .. } => value.as_i64().map(duration),
        StepFieldKind::Choice(options) => value.as_str().and_then(|v| {
            options
                .iter()
                .find(|(option, _)| *option == v)
                .map(|(_, label)| (*label).to_owned())
        }),
        StepFieldKind::Record { source } => value.as_i64().map(|id| {
            names
                .get(&(source, id))
                .cloned()
                .unwrap_or_else(|| "A record you cannot read".into())
        }),
        StepFieldKind::Step { .. } => value.as_str().map(|key| match document.step(key) {
            Some(step) => document.name(&step.key),
            None => "A removed step".into(),
        }),
        StepFieldKind::Weighted { .. } => weighted_paths(value).map(|paths| {
            paths
                .iter()
                .map(|path| format!("{} {}%", path.name, path.weight))
                .collect::<Vec<_>>()
                .join(", ")
        }),
        StepFieldKind::Text { .. } | StepFieldKind::Number { .. } => None,
    }
    .unwrap_or_else(|| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

/// The settings a card shows, in the kind's field order.
pub(crate) fn settings(
    document: &Document,
    kind: &StepKind,
    step: &DocumentStep,
    names: &Names,
) -> Vec<(&'static str, String)> {
    kind.fields
        .iter()
        .filter_map(|field| {
            let value = step
                .settings
                .get(field.key)
                .filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()))?;
            Some((field.label, setting(document, field, value, names)))
        })
        .collect()
}

/// What the engine holds back or repeats a step for, when it is set.
pub(crate) fn run_rules(step: &DocumentStep) -> Vec<(&'static str, String)> {
    let mut rules = Vec::new();
    if step.delay_seconds > 0 {
        let seconds = i64::from(step.delay_seconds);
        rules.push((
            "Starts after",
            if seconds % 60 == 0 {
                duration(seconds / 60)
            } else {
                format!("{seconds} seconds")
            },
        ));
    }
    if let Some(signal) = &step.required_signal {
        rules.push(("Waits for signal", signal.clone()));
    }
    if step.max_attempts > 1 {
        rules.push(("Attempts", step.max_attempts.to_string()));
    }
    rules
}

/// The keys each outcome of a step leads to, in list order.
pub(crate) fn targets<'a>(document: &'a Document, from: &str, outcome: &str) -> Vec<&'a str> {
    document
        .steps
        .iter()
        .filter(|step| {
            step.depends_on
                .iter()
                .any(|d| d.step == from && d.outcomes.iter().any(|o| o == outcome))
        })
        .map(|step| step.key.as_str())
        .collect()
}

pub(crate) fn outcomes(kinds: &Kinds, step: &DocumentStep) -> Vec<StepOutcome> {
    kinds
        .get(step.kind.as_str())
        .map(|kind| kind.rules.outcomes(&step.settings))
        .unwrap_or_default()
}

fn join_numbers(numbers: &[usize]) -> String {
    match numbers {
        [] => "end".into(),
        [one] => format!("go to step {one}"),
        [rest @ .., last] => format!(
            "go to steps {} and {last}",
            rest.iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Each outgoing path in words: ("If opened", "go to step 5").
pub(crate) fn paths(
    document: &Document,
    kinds: &Kinds,
    step: &DocumentStep,
) -> Vec<(String, String)> {
    let outcomes = outcomes(kinds, step);
    if outcomes.is_empty() {
        return vec![("Then".into(), "end".into())];
    }
    outcomes
        .into_iter()
        .map(|outcome| {
            let numbers: Vec<usize> = targets(document, &step.key, &outcome.key)
                .into_iter()
                .filter_map(|key| document.number(key))
                .collect();
            (outcome.lead, join_numbers(&numbers))
        })
        .collect()
}

fn path_sentence(document: &Document, kinds: &Kinds, step: &DocumentStep) -> String {
    paths(document, kinds, step)
        .into_iter()
        .enumerate()
        .map(|(at, (lead, path))| {
            if at == 0 {
                format!("{lead}, {path}")
            } else {
                format!("{}, {path}", lead.to_lowercase())
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Each outcome's target keys, to compare paths across renumbering.
fn path_keys(document: &Document, kinds: &Kinds, step: &DocumentStep) -> Vec<Vec<String>> {
    outcomes(kinds, step)
        .into_iter()
        .map(|outcome| {
            targets(document, &step.key, &outcome.key)
                .into_iter()
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

/// The keys that keep their relative order: everything else has moved.
fn unmoved<'a>(before: &[&'a str], after: &[&'a str]) -> Vec<&'a str> {
    let mut best = vec![vec![0usize; after.len() + 1]; before.len() + 1];
    for i in (0..before.len()).rev() {
        for j in (0..after.len()).rev() {
            best[i][j] = if before[i] == after[j] {
                best[i + 1][j + 1] + 1
            } else {
                best[i + 1][j].max(best[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut kept) = (0, 0, Vec::new());
    while i < before.len() && j < after.len() {
        if before[i] == after[j] {
            kept.push(before[i]);
            i += 1;
            j += 1;
        } else if best[i + 1][j] >= best[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    kept
}

/// What `after` changes from `before`, one plain sentence each.
pub(crate) fn changes(
    before: &Document,
    after: &Document,
    kinds: &Kinds,
    names: &Names,
) -> Vec<String> {
    let mut changes = Vec::new();
    for step in &before.steps {
        if after.step(&step.key).is_none() {
            changes.push(format!("Removed {}.", lower_first(&before.name(&step.key))));
        }
    }
    let common = |document: &Document, other: &Document| -> Vec<String> {
        document
            .steps
            .iter()
            .filter(|s| other.step(&s.key).is_some())
            .map(|s| s.key.clone())
            .collect()
    };
    let (old_order, new_order) = (common(before, after), common(after, before));
    let old_order: Vec<&str> = old_order.iter().map(String::as_str).collect();
    let new_order: Vec<&str> = new_order.iter().map(String::as_str).collect();
    let kept = unmoved(&old_order, &new_order);
    for step in &after.steps {
        let name = after.name(&step.key);
        let Some(old) = before.step(&step.key) else {
            let detail = kinds
                .get(step.kind.as_str())
                .map(|kind| settings(after, kind, step, names))
                .unwrap_or_default()
                .into_iter()
                .map(|(label, value)| format!("{label}: {value}"))
                .chain(std::iter::once(path_sentence(after, kinds, step)))
                .collect::<Vec<_>>()
                .join(". ");
            changes.push(format!("Added {}. {detail}.", lower_first(&name)));
            continue;
        };
        if !kept.contains(&step.key.as_str()) {
            changes.push(format!(
                "Moved {} from place {}.",
                lower_first(&name),
                before.number(&step.key).unwrap_or(0)
            ));
        }
        if old.label != step.label {
            changes.push(format!(
                "{name}: the label was \u{201c}{}\u{201d}.",
                old.label
            ));
        }
        if let Some(kind) = kinds.get(step.kind.as_str()) {
            for field in kind.fields {
                let (was, is) = (old.settings.get(field.key), step.settings.get(field.key));
                if was == is {
                    continue;
                }
                let text = |document: &Document, value: Option<&Value>| {
                    value.map_or_else(
                        || "not set".to_owned(),
                        |v| setting(document, field, v, names),
                    )
                };
                changes.push(format!(
                    "{name}: {} changes from {} to {}.",
                    field.label,
                    text(before, was),
                    text(after, is)
                ));
            }
        }
        if path_keys(before, kinds, old) != path_keys(after, kinds, step) {
            changes.push(format!(
                "{name}: paths change to \u{201c}{}\u{201d}.",
                path_sentence(after, kinds, step)
            ));
        }
        if old.mode != step.mode && step.depends_on.len() > 1 {
            changes.push(format!(
                "{name}: now waits for {} of its paths.",
                step.mode.as_str()
            ));
        }
        if run_rules(old) != run_rules(step) || old.priority != step.priority {
            changes.push(format!("{name}: the run rules change."));
        }
    }
    changes
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}
