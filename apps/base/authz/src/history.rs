//! Who may see the history of what a page edits.
//!
//! **A person who may edit a record may see its history.** The owner of an
//! editable page declares once ([`PAGE_HISTORY`]) which audit kinds the page
//! edits and who may edit them. The host puts the History control on the
//! page's title row, and `base/audit_views` reads the trail after asking this
//! declaration again. Neither takes a kind, a record or a permission from the
//! browser. Holding `admin.audit.log.list` opens the same trail without the
//! edit permission.
//!
//! The type is Authz's, because every module with a page depends on Authz and
//! `base/audit_views` sits above most of them.
mod beside;
pub use beside::{HistoryNames, HistoryPart, PartOwner, HISTORY_NAMES, HISTORY_PARTS};

use bilibi_database::{Db, Result};
use bilibi_module_registry::{
    contributions::{Access, Method, PageWrites, Route, PAGE_WRITES, ROUTES},
    Catalog, Consumer, Entry, RegistryError,
};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const PAGE_HISTORY: &str = "base/authz.page_history";

/// What the History of a page's operations shows, contributed by the page's
/// owner under a key of its own.
pub struct PageHistory {
    /// The page service and the route operations it draws this way.
    pub service: &'static str,
    pub operations: &'static [&'static str],
    pub shows: Shows,
    /// Fields of the page's own kinds its History leaves out for everyone, as
    /// [`Trail::hiding`] does for one reader.
    pub hidden: &'static [&'static str],
}

/// What one page's History lists.
pub enum Shows {
    /// One record: the audit `kinds` written under its id, which is the route
    /// parameter named `id`.
    Record {
        kinds: &'static [&'static str],
        id: &'static str,
        editors: Editors,
    },
    /// Whole sets of records, each to the people who may edit that set.
    Sets(&'static [HistorySet]),
    /// What the owner works out for the reader. `query` names the values of
    /// the page's address, beside its route parameters, that choose what the
    /// page edits (the settings page's company).
    Owner {
        owner: &'static dyn HistoryOwner,
        query: &'static [&'static str],
    },
    /// No History, and why. The page edits no saved record, or each of its
    /// rows opens a page with History of its own.
    None(&'static str),
}

/// Who may edit a record.
pub enum Editors {
    /// Whoever holds one of `keys` may edit every row of `table` in the
    /// tenant (its `tenant_id` and `id`). Each key is what one of the page's
    /// own writes needs, and none is held for one company or with a reach:
    /// those are [`Editors::Owner`]. A row that is gone has no page.
    AnyOf {
        keys: &'static [&'static str],
        table: &'static str,
    },
    /// The owner decides for each record: a company the reader does not
    /// reach, somebody else's report, a record its page no longer opens.
    Owner(&'static dyn RecordEditors),
}

/// One set of records a page edits in place: the changes of `kind` whose
/// values before or after hold every `filter` pair, each headed by `title`
/// and its values of the `name` fields. Whoever holds one of `editors` sees
/// it, under the rule of [`Editors::AnyOf`].
pub struct HistorySet {
    pub kind: &'static str,
    pub title: &'static str,
    pub name: &'static [&'static str],
    pub filter: &'static [(&'static str, &'static str)],
    pub editors: &'static [&'static str],
    /// Whether an added row is opened; see [`HistorySet::overriding`].
    pub overrides: bool,
}

/// Declares the History of a page's operations: the module, the page service,
/// the operations and what they show ([`Shows`]). `hiding: ["request_id"]` at
/// the end leaves those fields out of it. An owner of several histories on one
/// service declares each with operations of its own.
#[macro_export]
macro_rules! page_history {
    ($module:literal, $service:expr, [$first:literal $(, $rest:literal)* $(,)?], $shows:expr $(,)?) => {
        $crate::page_history!($module, $service, [$first $(, $rest)*], $shows, hiding: []);
    };
    ($module:literal, $service:expr, [$first:literal $(, $rest:literal)* $(,)?], $shows:expr, hiding: [$($hidden:expr),* $(,)?] $(,)?) => {
        $crate::inventory::submit! {
            $crate::Contribution::new(
                $crate::history::PAGE_HISTORY,
                concat!($module, ".", $first, "@", file!(), ":", line!()),
                $crate::Provenance { module: $module, source: file!(), line: line!() },
                &$crate::history::PageHistory {
                    service: $service,
                    operations: &[$first $(, $rest)*],
                    shows: $shows,
                    hidden: &[$($hidden),*],
                },
            )
        }
    };
}

/// The owner's live answer to "may this person edit this record now", as its
/// write would decide it. It refuses a record of another tenant or company,
/// and one that does not exist, with `false`.
pub trait RecordEditors: Send + Sync {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool>;
}

/// The owner's live answer to "which changes may this person see here".
pub trait HistoryOwner: Send + Sync {
    /// `address` holds the route parameters and the declared query values:
    /// request input, so the owner checks each before using it. `None` shows
    /// no History. For [`Reader::Auditor`] the owner leaves out only its edit
    /// permission, never what `address` may name.
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>>;
}

/// Why a reader may see a trail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reader {
    /// Holds the audit permission.
    Auditor,
    /// Sees only what it may edit.
    Editor,
}

/// The changes one reader may see on one page.
#[derive(Debug, Default)]
pub struct Trail {
    /// The audit kinds of the record `record`, or none when `sets` says them.
    pub kinds: Vec<String>,
    pub record: Option<String>,
    pub sets: Vec<TrailSet>,
    /// Fields of the page's own kinds that the page does not show this reader.
    pub hidden: Vec<String>,
}
/// A [`HistorySet`] the reader may see.
#[derive(Clone, Debug)]
pub struct TrailSet {
    pub kind: String,
    pub title: String,
    pub name: Vec<String>,
    /// The one record of the kind, where its values do not name it.
    pub id: Option<String>,
    pub filter: Map<String, Value>,
    /// Whether an added row is opened; see [`TrailSet::overriding`].
    pub overrides: bool,
    /// Whether each row replaces a default; see [`TrailSet::replacing_default`].
    pub replaces_default: bool,
}
impl Trail {
    /// One record's trail.
    pub fn record(kinds: &[&str], id: impl Into<String>) -> Self {
        Self {
            kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            record: Some(id.into()),
            ..Self::default()
        }
    }
    /// Leaves out what the page does not show this reader: a change to these
    /// fields alone is no change here. A set still finds its rows by a hidden
    /// field, and its title stays.
    pub fn hiding(mut self, fields: &[&str]) -> Self {
        self.hidden = fields.iter().map(|field| (*field).to_owned()).collect();
        self
    }
    /// The trail of whole sets; `None` when the reader may see none of them.
    pub fn sets(sets: Vec<TrailSet>) -> Option<Self> {
        (!sets.is_empty()).then(|| Self::listing(sets))
    }
    /// The trail of whole sets on a page this reader may edit, also while it
    /// holds no record yet: the History is there and empty.
    pub fn listing(sets: Vec<TrailSet>) -> Self {
        Self {
            sets,
            ..Self::default()
        }
    }
}
impl TrailSet {
    pub fn new(kind: &str, title: impl Into<String>, name: &[&str]) -> Self {
        Self {
            kind: kind.to_owned(),
            title: title.into(),
            name: name.iter().map(|field| (*field).to_owned()).collect(),
            id: None,
            filter: Map::new(),
            overrides: false,
            replaces_default: false,
        }
    }
    /// Adding a row is itself the change people look for, as a dated price is:
    /// it reads **Added** and shows its values open.
    pub fn overriding(mut self) -> Self {
        self.overrides = true;
        self
    }
    /// Each row replaces a default, as a renamed label does: the first one
    /// reads **Set**. A setting (`base/settings`) always is one.
    pub fn replacing_default(mut self) -> Self {
        self.replaces_default = true;
        self.overriding()
    }
    /// Only the changes to the record `id`. An owner that lists its live rows
    /// this way loses the History of a removed one: add a last set that finds
    /// them by the parent their values hold ([`TrailSet::holding`]).
    pub fn of(mut self, id: impl ToString) -> Self {
        self.id = Some(id.to_string());
        self
    }
    /// Only the changes whose values before or after hold `value` in `field`.
    pub fn holding(mut self, field: &str, value: impl Into<Value>) -> Self {
        self.filter.insert(field.to_owned(), value.into());
        self
    }
}

impl Editors {
    async fn admit(&self, db: &Db, scope: &Scope, id: &str) -> Result<bool> {
        match self {
            Self::AnyOf { keys, table } => {
                if !holds_any(db, scope, keys).await? {
                    return Ok(false);
                }
                let client = db.get().await?;
                Ok(client
                    .query_opt(
                        &format!("SELECT 1 FROM {table} WHERE tenant_id=$1 AND id::text=$2"),
                        &[&scope.tenant(), &id],
                    )
                    .await?
                    .is_some())
            }
            Self::Owner(owner) => owner.may_edit(db, scope, id).await,
        }
    }
}

/// Whether the reader holds one of `keys` now, unlogged: a refusal only
/// leaves a control out.
pub async fn holds_any(db: &Db, scope: &Scope, keys: &[&str]) -> Result<bool> {
    let client = db.get().await?;
    for key in keys {
        if crate::holds(&**client, scope, key).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl PageHistory {
    /// Whether the page has a History control at all.
    pub fn is_shown(&self) -> bool {
        !matches!(self.shows, Shows::None(_))
    }

    /// The values of the page's address its History reads, out of its route
    /// parameters and its query.
    pub fn address(
        &self,
        params: &HashMap<String, String>,
        query: &HashMap<String, String>,
    ) -> BTreeMap<String, String> {
        let named = |names: &[&str], values: &HashMap<String, String>| {
            names
                .iter()
                .filter_map(|name| Some(((*name).to_owned(), values.get(*name)?.clone())))
                .collect::<BTreeMap<_, _>>()
        };
        match &self.shows {
            Shows::Record { id, .. } => named(&[*id], params),
            Shows::Owner { query: names, .. } => {
                let mut address = named(names, query);
                address.extend(params.clone());
                address
            }
            Shows::Sets(_) | Shows::None(_) => BTreeMap::new(),
        }
    }

    /// The changes `reader` may see at `address` now, asked again for every
    /// read. `None` is a refusal.
    pub async fn trail(
        &self,
        db: &Db,
        scope: &Scope,
        address: &BTreeMap<String, String>,
        reader: Reader,
    ) -> Result<Option<Trail>> {
        let mut trail = self.shown(db, scope, address, reader).await?;
        if let Some(trail) = &mut trail {
            trail
                .hidden
                .extend(self.hidden.iter().map(|field| (*field).to_owned()));
        }
        Ok(trail)
    }

    async fn shown(
        &self,
        db: &Db,
        scope: &Scope,
        address: &BTreeMap<String, String>,
        reader: Reader,
    ) -> Result<Option<Trail>> {
        match &self.shows {
            Shows::None(_) => Ok(None),
            Shows::Record { kinds, id, editors } => {
                let Some(id) = address.get(*id).filter(|id| {
                    !id.is_empty() && id.len() <= 128 && !id.contains(char::is_control)
                }) else {
                    return Ok(None);
                };
                let admitted = reader == Reader::Auditor || editors.admit(db, scope, id).await?;
                Ok(admitted.then(|| Trail::record(kinds, id)))
            }
            Shows::Sets(sets) => {
                let mut seen = Vec::new();
                for set in *sets {
                    if reader == Reader::Auditor || holds_any(db, scope, set.editors).await? {
                        seen.push(set.seen());
                    }
                }
                Ok(Trail::sets(seen))
            }
            Shows::Owner { owner, .. } => owner.trail(db, scope, address, reader).await,
        }
    }
}

impl HistorySet {
    pub const fn new(
        kind: &'static str,
        title: &'static str,
        name: &'static [&'static str],
        editors: &'static [&'static str],
    ) -> Self {
        Self {
            kind,
            title,
            name,
            filter: &[],
            editors,
            overrides: false,
        }
    }
    /// [`TrailSet::overriding`].
    pub const fn overriding(self) -> Self {
        Self {
            overrides: true,
            ..self
        }
    }
    /// Only the changes whose values before or after hold these.
    pub const fn holding(self, filter: &'static [(&'static str, &'static str)]) -> Self {
        Self { filter, ..self }
    }
    fn seen(&self) -> TrailSet {
        let mut set = self.filter.iter().fold(
            TrailSet::new(self.kind, self.title, self.name),
            |set, (field, value)| set.holding(field, *value),
        );
        set.overrides = self.overrides;
        set
    }
}

/// Every declared page by its service and operation.
pub fn pages(
    catalog: &Catalog,
) -> bilibi_module_registry::Result<BTreeMap<(&'static str, &'static str), &'static PageHistory>> {
    let mut pages = BTreeMap::new();
    for entry in catalog.entries::<PageHistory>(PAGE_HISTORY)? {
        let page = entry.get::<PageHistory>()?;
        for operation in page.operations {
            pages.insert((page.service, *operation), page);
        }
    }
    Ok(pages)
}

/// The declaration of one page, if its owner made one.
pub fn of(catalog: &Catalog, service: &str, operation: &str) -> Option<&'static PageHistory> {
    catalog
        .entries::<PageHistory>(PAGE_HISTORY)
        .ok()?
        .iter()
        .filter_map(|entry| entry.get::<PageHistory>().ok())
        .find(|page| page.service == service && page.operations.contains(&operation))
}

fn invalid(entry: &Entry, reason: impl std::fmt::Display) -> RegistryError {
    RegistryError::Contribution(format!(
        "page history {} at {}:{} {reason}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

fn shaped(kind: &str) -> bool {
    !kind.trim().is_empty() && kind.len() <= 255 && !kind.contains(',')
}

fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    let mut seen = BTreeSet::new();
    for entry in entries {
        let page = entry.get::<PageHistory>()?;
        if !page
            .service
            .starts_with(&format!("{}.", entry.provenance.module))
        {
            return Err(invalid(entry, "names a service of another module"));
        }
        if page.operations.is_empty() {
            return Err(invalid(entry, "names no page"));
        }
        for operation in page.operations {
            if !seen.insert((page.service, *operation)) {
                return Err(invalid(entry, format!("declares {operation} twice")));
            }
        }
        let fault = match &page.shows {
            Shows::Record { kinds, id, .. }
                if kinds.is_empty() || !kinds.iter().all(|kind| shaped(kind)) || id.is_empty() =>
            {
                Some(
                    "needs audit kinds of at most 255 characters without ',' and a route parameter",
                )
            }
            Shows::Record {
                editors: Editors::AnyOf { table, .. },
                ..
            } if table.is_empty()
                || !table
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_') =>
            {
                Some("needs the table that holds its records")
            }
            Shows::Sets(sets)
                if sets.is_empty()
                    || sets.iter().any(|set| {
                        !shaped(set.kind) || set.title.is_empty() || set.editors.is_empty()
                    }) =>
            {
                Some("needs sets with an audit kind, a title and the capabilities that edit them")
            }
            _ if page.hidden.iter().any(|field| field.is_empty()) => {
                Some("hides a field without a name")
            }
            Shows::None(reason) if !(10..=200).contains(&reason.trim().chars().count()) => {
                Some("needs a one-line reason of 10 to 200 characters")
            }
            _ => None,
        };
        if let Some(fault) = fault {
            return Err(invalid(entry, fault));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<PageHistory>(PAGE_HISTORY, "base/authz", validate) }

/// Checks the declarations against the pages: each names a real page and its
/// route parameter, and grants History only for a capability one of the page's
/// writes needs. Every Platform page whose service writes (`PageWrites`) has a
/// declaration. `capability` answers which capability a contract needs;
/// `families` are the services other modules bind their writes to.
pub fn check_pages(
    catalog: &Catalog,
    families: &[&str],
    capability: impl Fn(&str) -> Option<&'static str>,
) -> bilibi_module_registry::Result<()> {
    let mut pages: BTreeMap<(&str, &str), Vec<&Entry>> = BTreeMap::new();
    for entry in catalog.entries::<Route>(ROUTES)? {
        let route = entry.get::<Route>()?;
        if route.method == Method::Get && !on_portal(route.access) {
            pages
                .entry((route.service, route.operation))
                .or_default()
                .push(entry);
        }
    }
    let mut writes = BTreeMap::new();
    for entry in catalog.entries::<PageWrites>(PAGE_WRITES)? {
        let page = entry.get::<PageWrites>()?;
        writes.insert(page.service, page);
    }
    let vocabulary = crate::Vocabulary::from_catalog(catalog)?;
    let mut declared = BTreeSet::new();
    let mut faults = Vec::new();
    for entry in catalog.entries::<PageHistory>(PAGE_HISTORY)? {
        let page = entry.get::<PageHistory>()?;
        let mut fault = |reason: String| faults.push(invalid(entry, reason).to_string());
        for operation in page.operations {
            let Some(routes) = pages.get(&(page.service, *operation)) else {
                fault(format!("names no page {operation}"));
                continue;
            };
            if let Shows::Record { id, .. } = &page.shows {
                for route in routes {
                    let path = route.get::<Route>()?.path;
                    if !path.split('/').any(|part| part == format!("{{{id}}}")) {
                        fault(format!("{path} has no {{{id}}}"));
                    }
                }
            }
            declared.insert((page.service, *operation));
        }
        let editors: Vec<&[&str]> = match &page.shows {
            Shows::Record {
                editors: Editors::AnyOf { keys, .. },
                ..
            } => vec![keys],
            Shows::Sets(sets) => sets.iter().map(|set| set.editors).collect(),
            Shows::Record { .. } | Shows::Owner { .. } | Shows::None(_) => Vec::new(),
        };
        let needed: BTreeSet<&str> = writes
            .get(page.service)
            .into_iter()
            .flat_map(|page| page.contracts)
            .filter_map(|(_, contract)| capability(contract))
            .collect();
        for keys in editors {
            if keys.is_empty() {
                fault("names no capability".into());
            }
            for key in keys {
                if !needed.contains(key) {
                    fault(format!(
                        "opens History to {key}, which none of the page's writes needs"
                    ));
                }
                if vocabulary
                    .capabilities
                    .get(*key)
                    .is_none_or(|known| known.definition.company_scoped || known.definition.reach)
                {
                    fault(format!(
                        "{key} may be held for some records only: use Editors::Owner"
                    ));
                }
            }
        }
    }
    let mut missing = Vec::new();
    for (service, page) in writes {
        let edits = families.contains(&service)
            || !page.pending.entries().is_empty()
            || page
                .contracts
                .iter()
                .any(|(_, contract)| !contract.starts_with("base.grid.view."));
        if !edits {
            continue;
        }
        for ((owner, operation), routes) in &pages {
            let platform = routes.iter().any(|route| {
                let module = route.provenance.module;
                module.starts_with("base/") || module.starts_with("core/")
            });
            if platform && *owner == service && !declared.contains(&(*owner, *operation)) {
                missing.push(format!("{service} {operation}"));
            }
        }
    }
    if !missing.is_empty() {
        faults.push(format!(
            "these pages edit records but declare no History; contribute a bilibi_authz::history::PageHistory \
             for each (apps/base/authz/README.md, History of a page): {}",
            missing.join(", ")
        ));
    }
    if faults.is_empty() {
        return Ok(());
    }
    Err(RegistryError::Contribution(faults.join("\n")))
}

fn on_portal(access: Access) -> bool {
    match access {
        Access::Portal(_) => true,
        Access::StepUp { inner, .. } => on_portal(*inner),
        _ => false,
    }
}
