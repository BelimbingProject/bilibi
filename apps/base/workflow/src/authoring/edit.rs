//! The editor's card actions on a document. The list is the order a person
//! reads; a path to the step listed next follows the list when cards move,
//! and a path to any other step keeps naming that step.
use super::{
    describe,
    document::{Document, DocumentDependency, DocumentStep, Kinds, WAIVED},
};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// Whatever step is listed after this one.
    Next,
    Step(String),
}

/// Where each outcome of one step goes. No target ends the process there.
pub(crate) type Paths = BTreeMap<String, Vec<Target>>;

#[derive(Clone)]
struct Card {
    step: DocumentStep,
    paths: Paths,
}

/// The paths of one step, read against the list order.
pub(crate) fn paths_of(document: &Document, kinds: &Kinds, key: &str) -> Paths {
    let Some(at) = document.steps.iter().position(|s| s.key == key) else {
        return Paths::new();
    };
    let next = document.steps.get(at + 1).map(|s| s.key.as_str());
    describe::outcomes(kinds, &document.steps[at])
        .into_iter()
        .map(|outcome| {
            let mut targets: Vec<Target> = describe::targets(document, key, &outcome.key)
                .into_iter()
                .map(|target| {
                    if Some(target) == next {
                        Target::Next
                    } else {
                        Target::Step(target.to_owned())
                    }
                })
                .collect();
            // The last step flows on to whatever is added after it.
            if targets.is_empty() && next.is_none() {
                targets.push(Target::Next);
            }
            (outcome.key, targets)
        })
        .collect()
}

fn cards(document: &Document, kinds: &Kinds) -> Vec<Card> {
    document
        .steps
        .iter()
        .map(|step| Card {
            paths: paths_of(document, kinds, &step.key),
            step: step.clone(),
        })
        .collect()
}

/// Writes the cards back: each path becomes a dependency of its target.
fn build(document: &Document, kinds: &Kinds, cards: Vec<Card>) -> Document {
    let keys: Vec<String> = cards.iter().map(|c| c.step.key.clone()).collect();
    let mut incoming: BTreeMap<String, Vec<DocumentDependency>> = BTreeMap::new();
    for (at, card) in cards.iter().enumerate() {
        // Only the outcomes the step still has, in its own order.
        for outcome in describe::outcomes(kinds, &card.step) {
            let next = [Target::Next];
            let targets = card
                .paths
                .get(&outcome.key)
                .map_or(&next[..], Vec::as_slice);
            for target in targets {
                let key = match target {
                    Target::Next => keys.get(at + 1),
                    Target::Step(key) => keys.iter().find(|k| *k == key),
                };
                let Some(key) = key.filter(|k| **k != card.step.key) else {
                    continue;
                };
                let dependencies = incoming.entry(key.clone()).or_default();
                match dependencies.iter_mut().find(|d| d.step == card.step.key) {
                    Some(dependency) => {
                        if !dependency.outcomes.contains(&outcome.key) {
                            dependency.outcomes.push(outcome.key.clone());
                        }
                    }
                    None => dependencies.push(DocumentDependency {
                        step: card.step.key.clone(),
                        outcomes: vec![outcome.key.clone()],
                    }),
                }
            }
        }
    }
    let steps: Vec<DocumentStep> = cards
        .into_iter()
        .map(|card| {
            let mut step = card.step;
            let old = std::mem::take(&mut step.depends_on);
            step.depends_on = incoming.remove(&step.key).unwrap_or_default();
            // A path that also took a waived step still does.
            for dependency in &mut step.depends_on {
                let waived = old
                    .iter()
                    .any(|d| d.step == dependency.step && d.outcomes.iter().any(|o| o == WAIVED));
                if waived {
                    dependency.outcomes.push(WAIVED.to_owned());
                }
            }
            step
        })
        .collect();
    Document {
        key: document.key.clone(),
        subject: document.subject.clone(),
        schema_version: document.schema_version,
        start: steps.first().map(|s| s.key.clone()).unwrap_or_default(),
        steps,
    }
}

/// The first `s<n>` no step has.
pub(crate) fn next_key(document: &Document) -> String {
    (1..)
        .map(|n| format!("s{n}"))
        .find(|key| document.step(key).is_none())
        .unwrap_or_default()
}

/// Adds `step` after the step `after`, or first. Paths that went to the next
/// step now go through the new one.
pub(crate) fn insert(
    document: &Document,
    kinds: &Kinds,
    after: Option<&str>,
    step: DocumentStep,
    paths: Paths,
) -> Document {
    let mut list = cards(document, kinds);
    let at = after
        .and_then(|key| list.iter().position(|c| c.step.key == key))
        .map_or(0, |at| at + 1);
    list.insert(at, Card { step, paths });
    build(document, kinds, list)
}

/// Replaces the label, settings, join and paths of one step.
pub(crate) fn update(
    document: &Document,
    kinds: &Kinds,
    step: DocumentStep,
    paths: Paths,
) -> Document {
    let mut list = cards(document, kinds);
    if let Some(card) = list.iter_mut().find(|c| c.step.key == step.key) {
        *card = Card { step, paths };
    }
    build(document, kinds, list)
}

/// Removes a step. Paths into it go where it went; a step that ended the
/// process leaves them going to the next step in the list.
pub(crate) fn remove(document: &Document, kinds: &Kinds, key: &str) -> Document {
    let mut list = cards(document, kinds);
    let Some(at) = list.iter().position(|c| c.step.key == key) else {
        return document.clone();
    };
    let removed = list.remove(at);
    let onward = describe::outcomes(kinds, &removed.step)
        .first()
        .and_then(|outcome| removed.paths.get(&outcome.key).cloned())
        .unwrap_or_else(|| vec![Target::Next]);
    for (index, card) in list.iter_mut().enumerate() {
        for targets in card.paths.values_mut() {
            let mut replaced = Vec::new();
            for target in targets.drain(..) {
                let into_removed = match &target {
                    Target::Next => index + 1 == at,
                    Target::Step(other) => other == key,
                };
                if into_removed {
                    replaced.extend(onward.clone());
                } else {
                    replaced.push(target);
                }
            }
            replaced.dedup();
            *targets = replaced;
        }
        card.step
            .settings
            .retain(|_, value| value.as_str() != Some(key));
    }
    build(document, kinds, list)
}

/// Moves a step one place up or down the list.
pub(crate) fn shift(document: &Document, kinds: &Kinds, key: &str, up: bool) -> Document {
    let mut list = cards(document, kinds);
    let Some(at) = list.iter().position(|c| c.step.key == key) else {
        return document.clone();
    };
    let other = if up {
        at.checked_sub(1)
    } else {
        Some(at + 1).filter(|o| *o < list.len())
    };
    if let Some(other) = other {
        list.swap(at, other);
    }
    build(document, kinds, list)
}
