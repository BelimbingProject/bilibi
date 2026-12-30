//! The History of the labels page and of Company customisations.
use crate::{store::KIND, AuditKind, CustomisationSection, CUSTOMISATIONS, MANAGE, PAGES};
use bilibi_agent_api::SIGNED_IN;
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::{Db, Result};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::Value;
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "base/labels",
    PAGES,
    ["index"],
    Shows::Owner {
        owner: &Renames,
        query: &[],
    }
);
bilibi_authz::page_history!(
    "base/labels",
    CUSTOMISATIONS,
    ["index"],
    Shows::Owner {
        owner: &CompanyCustomisations,
        query: &[],
    }
);
bilibi_authz::page_history!(
    "base/labels",
    CUSTOMISATIONS,
    ["personal"],
    Shows::None("A person's own choices, which nobody else sees or changes.")
);

/// What the tenant renamed, for whoever may rename it.
struct Renames;
impl HistoryOwner for Renames {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            if reader == Reader::Editor && !holds_any(db, scope, &[MANAGE]).await? {
                return Ok(None);
            }
            Ok(Trail::sets(renames("")?))
        })
    }
}

/// Every rename, headed by `section` and the word it replaces. A word no
/// module has any more is named by its stable ID.
fn renames(section: &str) -> Result<Vec<TrailSet>> {
    let title = |word: &str| match section {
        "" => word.to_owned(),
        section => format!("{section} · {word}"),
    };
    let mut sets: Vec<TrailSet> = crate::operations::labels()?
        .subjects()?
        .into_iter()
        .map(|subject| {
            TrailSet::new(KIND, title(&subject.default), &[])
                .holding("kind", subject.kind.key())
                .holding("subject", subject.id)
        })
        .collect();
    sets.push(TrailSet::new(KIND, title("Label"), &["subject"]));
    Ok(sets.into_iter().map(TrailSet::replacing_default).collect())
}

/// The latest changes to every kind of customisation the page lists, each
/// headed by its section's title. An editor sees the sections they may change.
struct CompanyCustomisations;
impl HistoryOwner for CompanyCustomisations {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let mut sets = Vec::new();
            for section in crate::discovery::sections() {
                if section.personal {
                    continue;
                }
                let held = match reader {
                    Reader::Auditor => None,
                    Reader::Editor => match changes(db, scope, section).await? {
                        Some(held) => Some(held),
                        None => continue,
                    },
                };
                for audit in section.audit_kinds {
                    if audit.kind == KIND {
                        sets.extend(renames(section.title)?);
                        continue;
                    }
                    let set = set(section, audit);
                    match (held, audit.company) {
                        // A permission held for one company opens that company's changes.
                        (Some(Held::Company(id)), _) => {
                            if audit.filter.contains(&("scope", "company")) {
                                sets.push(set.holding("scope_id", id));
                            }
                        }
                        (Some(Held::Workspace(key)), Some(field)) => {
                            sets.push(set.clone().holding(field, Value::Null));
                            let companies = crate::discovery::reached(db, scope, key).await?;
                            sets.extend(
                                companies
                                    .into_iter()
                                    .map(|company| set.clone().holding(field, company)),
                            );
                        }
                        (None, _) | (Some(Held::Workspace(_)), None) => sets.push(set),
                    }
                }
            }
            Ok(Trail::sets(sets))
        })
    }
}

fn set(section: &CustomisationSection, audit: &AuditKind) -> TrailSet {
    audit.filter.iter().fold(
        TrailSet::new(audit.kind, section.title, audit.name),
        |set, (field, value)| set.holding(field, *value),
    )
}

/// Where the reader may change a section.
#[derive(Clone, Copy)]
pub(crate) enum Held {
    /// The whole workspace, by the permission named.
    Workspace(&'static str),
    /// The company they work in.
    Company(i64),
}

/// Where the reader may change `section`, as one of its writes asks. A write
/// anyone signed in may make proves nothing about other people's changes, so
/// it opens no History.
pub(crate) async fn changes(
    db: &Db,
    scope: &Scope,
    section: &CustomisationSection,
) -> Result<Option<Held>> {
    let undo = section.undo.as_ref().and_then(|undo| undo.action.as_ref());
    let mut operations: Vec<&'static str> =
        undo.map(|action| action.operation).into_iter().collect();
    if let Some(changes) = &section.changes {
        operations.extend(changes.change);
    }
    let mut company = None;
    for operation in operations {
        let Some(key) = crate::discovery::capability(operation).filter(|key| *key != SIGNED_IN)
        else {
            continue;
        };
        if !bilibi_authz::history::holds_any(db, scope, &[key]).await? {
            continue;
        }
        if !bilibi_authz::held_per_company(key)? {
            return Ok(Some(Held::Workspace(key)));
        }
        company = company.or(scope.current_company().map(|id| id.get()));
    }
    Ok(company.map(Held::Company))
}
