//! Which changes a History panel lists, decided again on every read.
use super::shown::{RecordSet, SETTINGS};
use crate::extensions::Extensions;
use bilibi_audit::TrailPart;
use bilibi_authz::history::{PageHistory, Reader};
use bilibi_database::{Db, Error, Result};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

const MAX_KINDS: usize = 16;
const MAX_RECORDS: usize = 8192;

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
    /// The page's one record: the kinds read under its id, and the id.
    pub record: Option<(Vec<String>, String)>,
    /// Kinds read whole.
    pub kinds: Vec<String>,
    /// The sets of records the page lists, and other modules' beside them.
    pub sets: Vec<RecordSet>,
    /// The page's own kinds, which `hidden` applies to.
    pub own: Vec<String>,
    /// Fields of the page's own kinds it does not show this reader.
    pub hidden: Vec<String>,
}

fn checked(kinds: &[String]) -> Result<()> {
    if kinds.is_empty()
        || kinds.len() > MAX_KINDS
        || kinds.iter().any(|kind| kind.is_empty() || kind.len() > 255)
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

impl Listed {
    pub(super) fn parts(&self) -> Vec<TrailPart> {
        let part = |kind: &String, id: Option<&String>, holding: Value| TrailPart {
            kind: kind.clone(),
            id: id.cloned(),
            holding,
        };
        let all = || Value::Object(Default::default());
        let record = self
            .record
            .iter()
            .flat_map(|(kinds, id)| kinds.iter().map(|kind| part(kind, Some(id), all())));
        let sets = self.sets.iter().map(|set| {
            part(
                &set.kind,
                set.id.as_ref(),
                Value::Object(set.filter.clone()),
            )
        });
        let whole = self
            .kinds
            .iter()
            .filter(|kind| !self.sets.iter().any(|set| set.kind == **kind))
            .map(|kind| part(kind, None, all()));
        record.chain(sets).chain(whole).collect()
    }

    /// The records this listing shows by id, as other modules' rows join them.
    fn records(&self) -> Vec<(String, String)> {
        let mut records: Vec<(String, String)> = self
            .record
            .iter()
            .flat_map(|(kinds, id)| kinds.iter().map(|kind| (kind.clone(), id.clone())))
            .chain(
                self.sets
                    .iter()
                    .filter_map(|set| Some((set.kind.clone(), set.id.clone()?))),
            )
            .collect();
        records.sort();
        records.dedup();
        records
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
        checked(&kinds)?;
        let own = kinds.clone();
        let (record, kinds) = match record {
            Some(id) => (Some((kinds, id)), Vec::new()),
            None => (None, kinds),
        };
        Ok(Self::Named(Listed {
            record,
            kinds,
            sets,
            own,
            hidden: Vec::new(),
        }))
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
        let reader = if auditor {
            Reader::Auditor
        } else {
            Reader::Editor
        };
        let mut listed = match self {
            Self::Named(listed) if auditor => listed.clone(),
            Self::Named(_) => return Err(Error::Forbidden),
            Self::Page { page, address } => {
                let trail = page
                    .trail(db, scope, address, reader)
                    .await?
                    .ok_or(Error::Forbidden)?;
                let sets: Vec<RecordSet> = trail.sets.into_iter().map(RecordSet::from).collect();
                let mut own = trail.kinds.clone();
                own.extend(sets.iter().map(|set| set.kind.clone()));
                let record = match trail.record {
                    Some(id) => {
                        checked(&trail.kinds)?;
                        Some((trail.kinds, id))
                    }
                    None => None,
                };
                Listed {
                    record,
                    kinds: Vec::new(),
                    sets,
                    own,
                    hidden: trail.hidden,
                }
            }
        };
        for (kind, id) in listed.records() {
            for owner in extensions.parts.get(kind.as_str()).into_iter().flatten() {
                let sets = owner.sets(db, scope, &id, reader).await?;
                listed.sets.extend(sets.into_iter().map(|set| RecordSet {
                    own: false,
                    ..RecordSet::from(set)
                }));
            }
        }
        if !auditor {
            let named = !listed.sets.is_empty();
            listed.sets = settings_seen(db, scope, settings, listed.sets).await?;
            // Every setting the page lists opens to somebody else.
            if named && listed.sets.is_empty() && listed.record.is_none() {
                return Err(Error::Forbidden);
            }
        }
        // The kinds other modules write beside a record, under its id, join
        // its trail for whoever may read them. A page of whole sets has no such
        // id, so it lists its own sets only.
        let kinds = match &mut listed.record {
            Some((kinds, _)) => kinds,
            None => &mut listed.kinds,
        };
        let mut extra: Vec<&'static str> = kinds
            .iter()
            .filter_map(|kind| extensions.kinds.get(kind.as_str()))
            .flatten()
            .copied()
            .collect();
        extra.retain(|kind| !kinds.iter().any(|own| own == kind));
        extra.sort_unstable();
        extra.dedup();
        for kind in extra {
            if auditor || reads_kind(db, scope, kind).await? {
                kinds.push(kind.to_owned());
            }
        }
        if kinds.len() > MAX_KINDS {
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
        let named = |field: &str| set.filter.get(field);
        if set.kind != SETTINGS || named("key").is_some() {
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
            set.filter.insert("key".into(), owned.pattern.into());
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
                Value::Null => Some(Default::default()),
                Value::Object(fields)
                    if !fields.is_empty() && fields.values().all(Value::is_string) =>
                {
                    Some(fields.clone())
                }
                _ => None,
            };
            Some(RecordSet {
                kind: kind?.to_owned(),
                title: title?.to_owned(),
                name: name?,
                overrides: kind == Some(SETTINGS),
                replaces_default: kind == Some(SETTINGS),
                own: true,
                id: None,
                filter: filter?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(Error::Invalid)
}
