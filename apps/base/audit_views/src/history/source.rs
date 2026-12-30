//! Which changes a History panel lists, decided again on every read.
use super::RecordSet;
use bilibi_authz::history::{PageHistory, Reader};
use bilibi_database::{Db, Error, Result};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

const MAX_KINDS: usize = 16;
const MAX_RECORDS: usize = 8192;

/// The kinds other modules add to a record kind (`HISTORY_KINDS`).
pub(super) type Extensions = BTreeMap<&'static str, Vec<&'static str>>;

/// Where a panel's changes come from.
pub(super) enum Source {
    /// The page's owner declared who may see what
    /// (`bilibi_authz::history::PAGE_HISTORY`).
    Page {
        page: &'static PageHistory,
        address: BTreeMap<String, String>,
    },
    /// A host named the kinds itself; only the audit permission opens it.
    Named(Listed),
}

/// The changes one reader sees.
#[derive(Clone, Default)]
pub(super) struct Listed {
    pub kinds: Vec<String>,
    /// How many of `kinds` are the record's own; the rest are other modules'.
    pub own: usize,
    /// `None` reads every record under `kinds`.
    pub record: Option<String>,
    /// What the kinds hold; empty for one record.
    pub sets: Vec<RecordSet>,
    /// Fields of the record's own kinds the page does not show this reader.
    pub hidden: Vec<String>,
}

impl Listed {
    fn checked(kinds: Vec<String>, record: Option<String>, sets: Vec<RecordSet>) -> Result<Self> {
        if kinds.is_empty()
            || kinds.len() > MAX_KINDS
            || kinds.iter().any(|kind| kind.is_empty() || kind.len() > 255)
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            own: kinds.len(),
            kinds,
            record,
            sets,
            hidden: Vec::new(),
        })
    }
}

impl Source {
    /// The panel's source from the path and query its host mounted it with.
    pub(super) fn mounted(
        pages: &BTreeMap<(&'static str, &'static str), &'static PageHistory>,
        operation: &str,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        if operation == "page" {
            let named = |name: &str| path.get(name).map(String::as_str).ok_or(Error::Invalid);
            return Ok(Self::Page {
                page: pages
                    .get(&(named("service")?, named("operation")?))
                    .ok_or(Error::NotFound)?,
                address: serde_json::from_str(named("address")?).map_err(|_| Error::Invalid)?,
            });
        }
        let kinds: Vec<String> = path
            .get("kinds")
            .map(|kinds| kinds.split(',').map(str::trim).map(str::to_owned).collect())
            .unwrap_or_default();
        let record = match path.get("id") {
            Some(id) if !id.is_empty() && id.len() <= 128 => Some(id.clone()),
            Some(_) => return Err(Error::Invalid),
            None => None,
        };
        let sets = match query.get("records") {
            Some(text) if record.is_none() => sets(text, &kinds)?,
            Some(_) => return Err(Error::Invalid),
            None => Vec::new(),
        };
        if path.len() != 2 + usize::from(record.is_some())
            || query.keys().any(|key| key != "title" && key != "records")
        {
            return Err(Error::Invalid);
        }
        Ok(Self::Named(Listed::checked(kinds, record, sets)?))
    }

    /// The changes this reader sees now. Everything else is refused, so a
    /// grant that goes closes an open panel on its next read.
    pub(super) async fn listed(
        &self,
        db: &Db,
        scope: &Scope,
        settings: &Settings,
        extensions: &Extensions,
    ) -> Result<Listed> {
        let auditor = bilibi_authz::history::holds_any(db, scope, &[crate::LIST]).await?;
        let mut listed = match self {
            Self::Named(listed) if auditor => listed.clone(),
            Self::Named(_) => return Err(Error::Forbidden),
            Self::Page { page, address } => {
                let reader = if auditor {
                    Reader::Auditor
                } else {
                    Reader::Editor
                };
                let trail = page
                    .trail(db, scope, address, reader)
                    .await?
                    .ok_or(Error::Forbidden)?;
                let mut kinds = trail.kinds;
                let sets: Vec<RecordSet> = trail.sets.into_iter().map(RecordSet::from).collect();
                for set in &sets {
                    if !kinds.contains(&set.kind) {
                        kinds.push(set.kind.clone());
                    }
                }
                let mut listed = Listed::checked(kinds, trail.record, sets)?;
                listed.hidden = trail.hidden;
                listed
            }
        };
        if !auditor {
            listed.sets = settings_seen(db, scope, settings, listed.sets).await?;
            if listed.record.is_none() {
                listed
                    .kinds
                    .retain(|kind| listed.sets.iter().any(|set| set.kind == *kind));
                if listed.kinds.is_empty() {
                    return Err(Error::Forbidden);
                }
            }
        }
        // The kinds other modules write beside a record, under its id, join
        // its trail for whoever may read them. A page of whole sets has no such
        // id, so it lists its own sets only.
        if listed.record.is_none() && matches!(self, Self::Page { .. }) {
            return Ok(listed);
        }
        let mut extra: Vec<&'static str> = listed
            .kinds
            .iter()
            .filter_map(|kind| extensions.get(kind.as_str()))
            .flatten()
            .copied()
            .collect();
        extra.retain(|kind| !listed.kinds.iter().any(|own| own == kind));
        extra.sort_unstable();
        extra.dedup();
        for kind in extra {
            if auditor || reads_kind(db, scope, kind).await? {
                listed.kinds.push(kind.to_owned());
            }
        }
        if listed.kinds.len() > MAX_KINDS {
            return Err(Error::Invalid);
        }
        Ok(listed)
    }
}

/// Every setting of the workspace is written under one kind, and some open to
/// their own permission only. A set that names no setting becomes one set for
/// each setting its settings page shows this reader.
async fn settings_seen(
    db: &Db,
    scope: &Scope,
    settings: &Settings,
    sets: Vec<RecordSet>,
) -> Result<Vec<RecordSet>> {
    let mut seen = Vec::with_capacity(sets.len());
    for set in sets {
        let named = |field: &str| set.filter.as_ref().and_then(|filter| filter.get(field));
        if set.kind != super::SETTINGS || named("key").is_some() {
            seen.push(set);
            continue;
        }
        let level = named("scope").and_then(Value::as_str).map(str::to_owned);
        for owned in settings.definitions().all() {
            let Some((definition, editor)) = owned
                .setting
                .definition()
                .and_then(|definition| Some((definition, definition.editor.as_ref()?)))
            else {
                continue;
            };
            if owned.pattern.contains('*')
                || !definition
                    .scopes
                    .iter()
                    .any(|kind| Some(kind.as_str()) == level.as_deref())
            {
                continue;
            }
            if let Some(capability) = editor.capability {
                if !bilibi_authz::history::holds_any(db, scope, &[capability]).await? {
                    continue;
                }
            }
            let mut set = set.clone();
            set.filter
                .get_or_insert_default()
                .insert("key".into(), owned.pattern.into());
            seen.push(set);
        }
    }
    Ok(seen)
}

/// Whether a reader without the audit permission sees another module's rows
/// of `kind`: the Grid table that owns the kind says which capabilities read
/// it, and the reader holds them all with full reach. A kind no table claims
/// stays with the audit permission.
async fn reads_kind(db: &Db, scope: &Scope, kind: &str) -> Result<bool> {
    let Some(needed) = bilibi_grid::installed().ok().and_then(|installed| {
        let table = installed
            .tables()
            .find(|table| table.record_kinds().any(|claimed| claimed == kind))?;
        Some(table.required_capabilities().collect::<Vec<_>>())
    }) else {
        return Ok(false);
    };
    let client = db.get().await?;
    for key in needed {
        if bilibi_authz::reach_proof(&**client, scope, key).await? != Some(bilibi_authz::Reach::All)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The `records` query: each set names one of the panel's kinds, a title, the
/// fields that name a record and an optional filter of text values.
fn sets(text: &str, kinds: &[String]) -> Result<Vec<RecordSet>> {
    if text.len() > MAX_RECORDS {
        return Err(Error::Invalid);
    }
    let Ok(Value::Array(sets)) = serde_json::from_str(text) else {
        return Err(Error::Invalid);
    };
    sets.iter()
        .map(|set| {
            let kind = set["kind"]
                .as_str()
                .filter(|kind| kinds.iter().any(|k| k == kind));
            let title = set["title"].as_str().filter(|title| !title.is_empty());
            let name = set["name"].as_array().and_then(|fields| {
                fields
                    .iter()
                    .map(|field| field.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            });
            let filter = match &set["filter"] {
                Value::Null => Some(None),
                Value::Object(fields)
                    if !fields.is_empty() && fields.values().all(Value::is_string) =>
                {
                    Some(Some(fields.clone()))
                }
                _ => None,
            };
            Some(RecordSet {
                kind: kind?.to_owned(),
                title: title?.to_owned(),
                name: name?,
                overrides: kind == Some(super::SETTINGS),
                id: None,
                filter: filter?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(Error::Invalid)
}
