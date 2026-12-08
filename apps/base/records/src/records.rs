//! The `Records` facade: one way for any module to point at a record another
//! module owns. A holder stores `(record_kind, record_id)` as text; this
//! facade checks a new reference with the owner (`check`), names references
//! through the owner's Grid source and its own access check (`resolve`),
//! finds records for a picker (`search`), repoints merged records
//! (`redirect`), supplies survivor membership for holder reads (`matching`)
//! and counts who points at a record (`referrers`). It reads no
//! owner table directly and the owner never learns its holders. Every method
//! runs on the caller's unit of work (ADR 38).
use crate::declaration::{Access, DeletionGuard, Holder, PortalStepUp, RecordKind};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_grid::{
    query::text_search_sql, FieldType, Filter, QueryError, SummarySpec, Test, BOUNDS, MAX_CHOICES,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{ReadClient, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

/// The most ids named for one kind in one Grid projection.
pub const MAX_PER_KIND: usize = 100;
/// The most kinds one search may name.
pub const MAX_SEARCH_KINDS: usize = 20;
/// The tenant setting for how many picker hits each kind returns.
pub const PICKER_HITS: &str = "records.picker_hits";
/// The most a search reads of what a person typed.
const MAX_TEXT: usize = 100;
/// Matches a search reads per page, and at most per kind, while it gathers
/// distinct records: merged records collapse into their survivor and records
/// the owner refuses are skipped, so a kind may need more than one page.
const SEARCH_PAGE: i64 = 50;
const SEARCH_SCAN: i64 = 500;

/// A stored reference: the owner's kind key and the record's id, both text.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference {
    pub kind: String,
    pub id: String,
}
impl Reference {
    pub fn new(kind: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            id: id.into(),
        }
    }
}

/// How a reference reads for one reader.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Resolved {
    /// The reference as the holder stored it.
    pub reference: Reference,
    /// The record it points at now when it is named: the id's one spelling,
    /// or the survivor of a merge. Otherwise the stored id.
    pub id: String,
    /// The record's name, `None` when the reader cannot see it, it was
    /// removed, or its kind is not mounted. Show those as unavailable.
    pub label: Option<String>,
    /// The record's page, when the kind has one and the record is named.
    pub path: Option<String>,
    /// The module that registered the kind, for workspace selection.
    pub module: Option<&'static str>,
}

impl Resolved {
    /// The shared pill for this reference: its name and page, or unavailable.
    /// `framed` is whether the page is in a workspace tile.
    pub fn pill(&self, dom_id: impl Into<String>, framed: bool) -> bilibi_ui::RelatedRecord {
        let state = match &self.label {
            Some(label) => bilibi_ui::RecordState::Named {
                label: label.clone(),
                href: self.path.clone(),
            },
            None => bilibi_ui::RecordState::Unavailable,
        };
        bilibi_ui::RelatedRecord::new(dom_id, self.module.unwrap_or_default(), &self.id, state)
            .workspace(framed)
    }
}

/// One picker hit.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Hit {
    pub kind: String,
    pub id: String,
    pub label: String,
    pub path: Option<String>,
}

/// How many references one holder table has to a record, for this reader.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Referrers {
    pub table: &'static str,
    pub count: i64,
}

/// Why `check` refuses a reference. The holder reports it on its own field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    UnknownKind,
    MalformedId,
    NotFound,
    Forbidden,
}
impl Refusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::UnknownKind => "is not a kind of record that can be linked",
            Self::MalformedId => "is not a valid record id",
            Self::NotFound => "does not exist",
            Self::Forbidden => "is not a record you may select",
        }
    }
}

/// The registry service `base/records.records`.
pub struct Records {
    pub(crate) settings: Arc<Settings>,
    pub(crate) kinds: BTreeMap<&'static str, (&'static RecordKind, &'static str)>,
    pub(crate) holders: Vec<&'static Holder>,
    pub(crate) deletion_guards: Vec<&'static DeletionGuard>,
    pub(crate) drop_targets: Vec<&'static crate::DropTarget>,
    pub(crate) portal_step_up: BTreeMap<&'static str, &'static PortalStepUp>,
    pub(crate) step_up: Arc<bilibi_step_up::StepUp>,
}

impl Records {
    /// Portal record rules whose step-up operation this session does not hold.
    /// Call before taking a pooled connection; checking a browser session may
    /// read the session store. A holder then asks each returned owner, in one
    /// batch, which of its referenced records currently need that operation.
    pub async fn unverified_portal_rules(
        &self,
        portal: &bilibi_tenancy::PortalScope,
    ) -> Result<Vec<&'static PortalStepUp>> {
        let mut rules = Vec::new();
        for rule in self.portal_step_up.values() {
            if !self.step_up.holds(portal.scope(), rule.operation).await? {
                rules.push(*rule);
            }
        }
        Ok(rules)
    }

    /// The mounted kinds.
    pub fn kinds(&self) -> impl Iterator<Item = &'static RecordKind> + '_ {
        self.kinds.values().map(|(kind, _)| *kind)
    }
    pub fn kind(&self, key: &str) -> Option<&'static RecordKind> {
        self.kinds.get(key).map(|(kind, _)| *kind)
    }
    /// The kind's name for people: its Grid table's label ("Contacts").
    pub fn kind_label(&self, key: &str) -> &'static str {
        self.kind(key)
            .and_then(|kind| {
                bilibi_grid::installed()
                    .ok()
                    .and_then(|installed| installed.table(kind.table))
            })
            .map_or("Record", |table| table.label())
    }
    /// The kind of record an agent operation acts on, from its registry key
    /// (`core.company.get` acts on `company`), or `None` when no mounted kind
    /// owns it. Keys are `<module id with dots>.<verb>` or
    /// `<module id with dots>.<kind>.<verb>`: the module's single kind answers
    /// the first shape; the kind's own name answers the second, so
    /// `core.address.company.list` is a list of addresses and
    /// `core.company.relationship.list` is not a list of companies.
    pub fn kind_of_operation(&self, operation: &str) -> Option<&'static RecordKind> {
        self.kinds.values().find_map(|(kind, module)| {
            let module = module.replace('/', ".");
            let rest = operation.strip_prefix(&module)?.strip_prefix('.')?;
            let segments: Vec<&str> = rest.split('.').collect();
            let own = self
                .kinds
                .values()
                .filter(|(_, other)| other.replace('/', ".") == module)
                .count();
            let name = kind
                .key
                .strip_prefix(&module)
                .and_then(|name| name.strip_prefix('.'))
                .unwrap_or(kind.key);
            match segments.as_slice() {
                [_verb] => (own == 1).then_some(*kind),
                [noun, _verb] => (*noun == name).then_some(*kind),
                _ => None,
            }
        })
    }
    /// The singular and plural lower-case nouns people use for a kind, from
    /// its Grid table's label ("Contacts": "contact", "contacts").
    pub fn kind_nouns(&self, key: &str) -> (String, String) {
        let plural = self.kind_label(key).to_lowercase();
        let singular = if let Some(stem) = plural.strip_suffix("ies") {
            format!("{stem}y")
        } else if let Some(stem) = ["sses", "xes", "ches", "shes"]
            .iter()
            .find_map(|end| plural.strip_suffix(end).map(|stem| (stem, *end)))
        {
            format!("{}{}", stem.0, &stem.1[..stem.1.len() - 2])
        } else {
            plural.strip_suffix('s').unwrap_or(&plural).to_owned()
        };
        (singular, plural)
    }
    /// Picker rows for `hits`, each raising `kind:id`.
    pub fn picker_hits(&self, hits: &[Hit]) -> Vec<bilibi_ui::PickerHit> {
        let multiple_kinds = hits.iter().any(|hit| hit.kind != hits[0].kind);
        hits.iter()
            .map(|hit| bilibi_ui::PickerHit {
                value: format!("{}:{}", hit.kind, hit.id),
                label: hit.label.clone(),
                instant: None,
                kind_label: if multiple_kinds {
                    let noun = self.kind_nouns(&hit.kind).0;
                    let mut chars = noun.chars();
                    chars
                        .next()
                        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                        .unwrap_or_default()
                } else {
                    String::new()
                },
            })
            .collect()
    }
    /// The module that registered `key`, the workspace kind of its records.
    pub fn module(&self, key: &str) -> Option<&'static str> {
        self.kinds.get(key).map(|(_, module)| *module)
    }

    /// The one spelling of `id` as a key of `kind`'s Grid table, or `None`
    /// when it cannot be one: one path segment of at most 64 bytes, and for a
    /// number key the number in plain decimal (`01` and `+1` are `1`). A
    /// stored reference, a redirect and a referrer count then name the row
    /// Grid returns, and a malformed id never reaches the owner's source as a
    /// cast error.
    pub(crate) fn canonical(kind: &RecordKind, id: &str) -> Option<String> {
        if !bilibi_ui::workspace::record_id(id) {
            return None;
        }
        if Self::integer_key(kind) {
            id.parse::<i64>().ok().map(|id| id.to_string())
        } else {
            Some(id.to_owned())
        }
    }

    pub(crate) fn integer_key(kind: &RecordKind) -> bool {
        bilibi_grid::installed()
            .ok()
            .and_then(|installed| installed.table(kind.table))
            .is_some_and(|table| table.key_field().ty == FieldType::Integer)
    }

    /// The survivors of merged records, by stored id.
    pub(crate) async fn redirected(
        client: &dyn ReadClient,
        tenant: i64,
        kind: &str,
        ids: &[String],
    ) -> Result<HashMap<String, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(client
            .query(
                "SELECT from_id, to_id FROM base_records_redirects WHERE tenant_id=$1 AND kind=$2 AND from_id=ANY($3)",
                &[&tenant, &kind, &ids],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    /// Whether a holder may store a reference to `(kind, id)`: the kind must
    /// be mounted, the id well formed, and the owner must answer `Readable`
    /// for this reader. Pass the connection the caller already holds: the
    /// holder's own transaction when writing (`tx.sql()`), and in a preview
    /// the client the plan hands it (`OperationClient`). A plan holds a
    /// pooled transaction while it previews, so taking another connection
    /// there can exhaust the pool. The returned reference is what the holder
    /// stores: the id's one spelling (`01` is `1`), and for a merged record
    /// its survivor, which is what is checked. The owner is not written to
    /// and is not told.
    pub async fn check(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        kind: &str,
        id: &str,
    ) -> Result<std::result::Result<Reference, Refusal>> {
        let Some(record) = self.kind(kind) else {
            return Ok(Err(Refusal::UnknownKind));
        };
        let Some(id) = Self::canonical(record, id) else {
            return Ok(Err(Refusal::MalformedId));
        };
        let id = Self::redirected(client, scope.tenant(), kind, std::slice::from_ref(&id))
            .await?
            .remove(&id)
            .unwrap_or(id);
        Ok(match record.owner.select(client, scope, &id).await? {
            Access::Readable => Ok(Reference::new(kind, id)),
            Access::NotFound => Err(Refusal::NotFound),
            Access::Forbidden => Err(Refusal::Forbidden),
        })
    }

    pub async fn check_for_write(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        record: &Reference,
    ) -> Result<std::result::Result<Reference, Refusal>> {
        let checked = self.check(tx, scope, &record.kind, &record.id).await?;
        let Ok(record) = checked else {
            return Ok(checked);
        };
        Self::lock_record(tx, scope, &record.kind, &record.id).await?;
        match self.check(tx, scope, &record.kind, &record.id).await? {
            Ok(current) if current != record => Err(Error::Conflict),
            checked => Ok(checked),
        }
    }

    /// The name of a record `check_for_write` just accepted, for a holder
    /// that keeps a copy to search by. `None` when the writer cannot read it.
    pub async fn label_for_write(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        record: &Reference,
    ) -> Result<Option<String>> {
        let named = self.named(tx, scope, std::slice::from_ref(record)).await?;
        Ok(named.into_iter().next().and_then(|resolved| resolved.label))
    }

    async fn lock_record(
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        kind: &str,
        id: &str,
    ) -> Result<()> {
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('base-records-use-' || $1::bigint::text || ':' || $2::text || ':' || $3::text, 0))",
            &[&scope.tenant(), &kind, &id],
        ).await?;
        Ok(())
    }

    pub async fn check_deletion(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        kind: &str,
        id: &str,
    ) -> Result<()> {
        let ids: Vec<String> = client
            .query(
                crate::matching::MEMBERSHIP_SQL,
                &[&scope.tenant(), &kind, &id],
            )
            .await?
            .iter()
            .map(|row| row.get("record_id"))
            .collect();
        for guard in &self.deletion_guards {
            if (guard.is_used)(client, scope, kind, &ids).await? {
                return Err(Error::refused(
                    "Another record links to this record, so it was left alone.",
                ));
            }
        }
        Ok(())
    }

    pub async fn guard_deletion(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        kind: &str,
        id: &str,
    ) -> Result<()> {
        Self::lock_record(tx, scope, kind, id).await?;
        self.check_deletion(tx, scope, kind, id).await
    }

    /// Names a page of references with the reader's own permissions, in the
    /// order given: each kind's ids are projected through the owner's Grid
    /// source with its `label_field`, at most 100 per kind, and each named
    /// record is then put to the owner's own access check, the one `check`
    /// asks on save. A row the reader cannot see, a record the owner refuses,
    /// a removed record, an unknown or unmounted kind and a malformed id all
    /// come back unnamed, never as an error. It runs one `REPEATABLE READ`
    /// transaction on the unit's connection; a caller already inside a
    /// transaction uses [`Records::resolve_on`].
    pub async fn resolve(
        &self,
        db: &mut Db,
        scope: &Scope,
        references: &[Reference],
    ) -> Result<Vec<Resolved>> {
        let client = db.get_mut().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let resolved = self.resolve_on(&tx, scope, references).await?;
        tx.commit().await?;
        Ok(resolved)
    }

    /// [`Records::resolve`] on the caller's transaction, for a page or read
    /// already inside one: it starts, commits or rolls back nothing. The transaction must be
    /// `REPEATABLE READ` or `SERIALIZABLE` (`Error::Invalid` otherwise), so
    /// each Grid projection reads the reader's grants and the rows in one
    /// snapshot, and must allow writes: owners record their access decisions
    /// on it. Each projection runs in a savepoint that is rolled back, so
    /// Grid's statement limits do not outlive it and a failed projection
    /// leaves the transaction usable.
    pub async fn resolve_on(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        references: &[Reference],
    ) -> Result<Vec<Resolved>> {
        let isolation: String = tx
            .query_one("SHOW transaction_isolation", &[])
            .await?
            .get(0);
        if !matches!(isolation.as_str(), "repeatable read" | "serializable") {
            return Err(Error::Invalid);
        }
        self.named(tx, scope, references).await
    }

    async fn named(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        references: &[Reference],
    ) -> Result<Vec<Resolved>> {
        let mut by_kind: BTreeMap<&str, Vec<&Reference>> = BTreeMap::new();
        for reference in references {
            by_kind
                .entry(reference.kind.as_str())
                .or_default()
                .push(reference);
        }
        // The record each reference points at now, and the reader's name for it.
        let mut targets: HashMap<&Reference, String> = HashMap::new();
        let mut names: HashMap<(&str, String), String> = HashMap::new();
        for (key, stored) in by_kind {
            let Some(kind) = self.kind(key) else {
                continue;
            };
            let ids: Vec<(&Reference, String)> = stored
                .into_iter()
                .filter_map(|reference| {
                    Self::canonical(kind, &reference.id).map(|id| (reference, id))
                })
                .collect();
            let wanted: Vec<String> = ids
                .iter()
                .map(|(_, id)| id.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let moved = Self::redirected(tx, scope.tenant(), key, &wanted).await?;
            let mut projected = BTreeSet::new();
            for (reference, id) in ids {
                let target = moved.get(&id).cloned().unwrap_or(id);
                projected.insert(target.clone());
                targets.insert(reference, target);
            }
            let Some(label_field) = bilibi_grid::installed()
                .ok()
                .and_then(|installed| installed.table(kind.table))
                .and_then(|table| table.decl.label_field)
            else {
                continue;
            };
            let projected: Vec<Value> = projected.into_iter().map(Value::String).collect();
            for chunk in projected.chunks(MAX_PER_KIND) {
                let projection =
                    match Self::project(tx, scope, kind.table, chunk, label_field).await? {
                        Ok(projection) => projection,
                        // The reader may not read the table or its label.
                        Err(QueryError::ForbiddenRoot | QueryError::Column(_, _)) => continue,
                        Err(error) => return Err(error.into()),
                    };
                for row in projection.rows {
                    let id = match &row.key {
                        Value::String(id) => id.clone(),
                        other => other.to_string(),
                    };
                    if let Some(label) = row.cells.get(label_field).and_then(Value::as_str) {
                        names.insert((key, id), label.to_owned());
                    }
                }
            }
            // Grid names what the reader may list; the owner decides what
            // they may view, as on save, outside the savepoint so the
            // decisions it records stay with the caller's transaction.
            let named: Vec<String> = names
                .keys()
                .filter(|(named_kind, _)| *named_kind == key)
                .map(|(_, id)| id.clone())
                .collect();
            let readable = Self::authorize_chunked(kind, tx, scope, &named).await?;
            for id in named {
                if !readable.contains(&id) {
                    names.remove(&(key, id));
                }
            }
        }
        Ok(references
            .iter()
            .map(|reference| {
                let target = targets.get(reference);
                let label = target
                    .and_then(|id| names.get(&(reference.kind.as_str(), id.clone())))
                    .cloned();
                let named = target.filter(|_| label.is_some());
                Resolved {
                    reference: reference.clone(),
                    id: named.map_or_else(|| reference.id.clone(), Clone::clone),
                    path: named.and_then(|id| {
                        self.kind(&reference.kind).and_then(|kind| kind.path_of(id))
                    }),
                    label,
                    module: self.module(&reference.kind),
                }
            })
            .collect())
    }

    /// One Grid projection of `ids`' labels on the caller's transaction, in a
    /// savepoint that is always rolled back: Grid's `SET LOCAL` limits end
    /// with it, and a failed statement does not abort the transaction. The
    /// outer `Result` is the savepoint's own failure.
    async fn project(
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        table: &str,
        ids: &[Value],
        label_field: &str,
    ) -> Result<std::result::Result<bilibi_grid::Projection, QueryError>> {
        tx.batch_execute("SAVEPOINT records_resolve").await?;
        let projection = bilibi_grid::project_on(tx, scope, table, ids, &[label_field]).await;
        tx.batch_execute(
            "ROLLBACK TO SAVEPOINT records_resolve; RELEASE SAVEPOINT records_resolve",
        )
        .await?;
        Ok(projection)
    }

    /// Records whose name contains `text`, for a picker: each allowed kind's
    /// `label_field` is matched inside the owner's own source (Grid's
    /// `text_search_sql`), so the tenant predicate, soft delete and the
    /// reader's permissions apply. Matches are read in key order and named
    /// as `resolve` names them, so a merged record is its survivor, once, and
    /// a record the owner refuses is skipped. Each kind gathers up to the
    /// tenant's `records.picker_hits` distinct records, reading at most 500
    /// matches; a kind named twice or not mounted is searched once or not at
    /// all. A hit is still `check`ed on save.
    pub async fn search(
        &self,
        db: &mut Db,
        scope: &Scope,
        kinds: &[&str],
        text: &str,
    ) -> Result<Vec<Hit>> {
        let client = db.get_mut().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let hits = self.search_on(&tx, scope, kinds, text).await?;
        tx.commit().await?;
        Ok(hits)
    }

    /// [`Records::search`] on the caller's `REPEATABLE READ` transaction, as
    /// [`Records::resolve_on`] requires; each page of matches is read in a
    /// savepoint under the picker's statement bounds.
    pub async fn search_on(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        kinds: &[&str],
        text: &str,
    ) -> Result<Vec<Hit>> {
        let needle: String = text
            .trim()
            .chars()
            .take(MAX_TEXT)
            .collect::<String>()
            .to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let limit = {
            self.settings
                .get(tx, scope, Target::Tenant, PICKER_HITS)
                .await?
                .value
                .as_i64()
                .unwrap_or(8)
                .clamp(1, 50) as usize
        };
        // Each mounted kind once: a repeated or unknown kind adds no work.
        let kinds: BTreeSet<&str> = kinds
            .iter()
            .copied()
            .filter(|key| self.kinds.contains_key(key))
            .collect();
        let mut hits = Vec::new();
        for key in kinds {
            let Some(kind) = self.kind(key) else {
                continue;
            };
            let Some(label_field) = bilibi_grid::installed()
                .ok()
                .and_then(|installed| installed.table(kind.table))
                .and_then(|table| table.decl.label_field)
            else {
                continue;
            };
            let mut seen = BTreeSet::new();
            let mut offset = 0;
            while seen.len() < limit && offset < SEARCH_SCAN {
                // Fetch just the requested hits first. If some are filtered
                // out, scan the remaining candidates in full batches.
                let batch = if offset == 0 {
                    limit as i64
                } else {
                    SEARCH_PAGE
                };
                let page_size = batch.min(SEARCH_SCAN - offset);
                let Some(page) = self
                    .matches_on(
                        tx,
                        scope,
                        kind.table,
                        label_field,
                        &needle,
                        (offset, page_size),
                    )
                    .await?
                else {
                    break;
                };
                let last = (page.len() as i64) < page_size;
                offset += page_size;
                let page: Vec<Reference> =
                    page.into_iter().map(|id| Reference::new(key, id)).collect();
                let resolved = self.resolve_on(tx, scope, &page).await?;
                let candidates: Vec<String> = resolved
                    .iter()
                    .filter(|item| item.label.is_some() && !seen.contains(&item.id))
                    .map(|item| item.id.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let selectable = Self::select_chunked(kind, tx, scope, &candidates).await?;
                for item in resolved {
                    if seen.len() == limit {
                        break;
                    }
                    let Some(label) = item.label else {
                        continue;
                    };
                    if selectable.contains(&item.id) && seen.insert(item.id.clone()) {
                        hits.push(Hit {
                            label,
                            path: item.path,
                            kind: item.reference.kind,
                            id: item.id,
                        });
                    }
                }
                if last {
                    break;
                }
            }
        }
        hits.sort_by(|a, b| {
            (a.label.to_lowercase(), &a.kind, &a.id).cmp(&(b.label.to_lowercase(), &b.kind, &b.id))
        });
        Ok(hits)
    }

    /// One page of keys whose label contains `needle`, read in a savepoint
    /// so the picker's statement bounds end with it.
    async fn matches_on(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        table: &str,
        label_field: &str,
        needle: &str,
        (offset, page_size): (i64, i64),
    ) -> Result<Option<Vec<String>>> {
        tx.batch_execute("SAVEPOINT records_matches").await?;
        let page = async {
            tx.batch_execute(BOUNDS).await?;
            let sql = match text_search_sql(tx, scope, table, &[label_field]).await {
                Ok(sql) => sql,
                Err(QueryError::ForbiddenRoot) => return Ok(None),
                Err(error) => return Err(Error::from(error)),
            };
            let page = tx
                .query(
                    &format!("SELECT k::text FROM ({sql}) AS s(k) ORDER BY k LIMIT $5 OFFSET $6"),
                    &[
                        &scope.tenant(),
                        &scope.user(),
                        &scope.current_company().map(|company| company.get()),
                        &needle,
                        &page_size,
                        &offset,
                    ],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            Ok(Some(page))
        }
        .await;
        tx.batch_execute(
            "ROLLBACK TO SAVEPOINT records_matches; RELEASE SAVEPOINT records_matches",
        )
        .await?;
        page
    }

    /// Points `(kind, from)` at `(kind, to)` after the owner merged the two
    /// records, inside the owner's own merge transaction. Chains collapse on
    /// write: anything that pointed at `from` now points at `to`, and `to`
    /// itself is never redirected. Ids are taken in their one spelling.
    /// Merges of one kind in one tenant run one at a time, so overlapping
    /// merges commit no chain. The merge transaction must read at READ
    /// COMMITTED (the `MutationBoundary` default); any other isolation is
    /// refused with `Error::Invalid` before anything is locked or written,
    /// since an older snapshot would miss a just-committed redirect and
    /// commit a chain. Holders repoint on read; no holder row is
    /// rewritten. One audited `Change` on `record_redirect` per row.
    pub async fn redirect(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        kind: &str,
        from: &str,
        to: &str,
    ) -> Result<()> {
        let Some(record) = self.kind(kind) else {
            return Err(Error::Invalid);
        };
        let (Some(from), Some(to)) = (Self::canonical(record, from), Self::canonical(record, to))
        else {
            return Err(Error::Invalid);
        };
        if from == to {
            return Err(Error::Invalid);
        }
        let isolation: String = tx
            .sql()
            .query_one("SHOW transaction_isolation", &[])
            .await?
            .get(0);
        if isolation != "read committed" {
            return Err(Error::Invalid);
        }
        let tenant = scope.tenant();
        // One merge of this kind at a time: a second waits here until the
        // first commits. The mutation transaction reads at READ COMMITTED, so
        // what follows then sees the first merge's redirects and repoints them.
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('base-records-redirect-' || $1::text || ':' || $2, 0))",
                &[&tenant.to_string(), &kind],
            )
            .await?;
        let to = Self::redirected(tx.sql(), tenant, kind, std::slice::from_ref(&to))
            .await?
            .remove(&to)
            .unwrap_or(to);
        if to == from {
            return Err(Error::Invalid);
        }
        let kind = kind.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                let row = |row: &tokio_postgres::Row| {
                    json!({"kind": row.get::<_, String>("kind"), "from_id": row.get::<_, String>("from_id"), "to_id": row.get::<_, String>("to_id")})
                };
                // Rows that pointed at `from` move on to the survivor.
                for moved in sql
                    .query(
                        "UPDATE base_records_redirects r SET to_id=$4, updated_at=now() FROM (SELECT id, to_id AS old FROM base_records_redirects WHERE tenant_id=$1 AND kind=$2 AND to_id=$3 FOR UPDATE) o WHERE r.id=o.id AND r.tenant_id=$1 RETURNING r.id, r.kind, r.from_id, r.to_id, o.old",
                        &[&tenant, &kind, &from, &to],
                    )
                    .await?
                {
                    let mut old = row(&moved);
                    old["to_id"] = json!(moved.get::<_, String>("old"));
                    changes.push(Change { kind: "record_redirect".into(), id: moved.get("id"), old, new: row(&moved) });
                }
                let before = sql
                    .query_opt(
                        "SELECT id, kind, from_id, to_id FROM base_records_redirects WHERE tenant_id=$1 AND kind=$2 AND from_id=$3 FOR UPDATE",
                        &[&tenant, &kind, &from],
                    )
                    .await?;
                let saved = sql
                    .query_one(
                        "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES($1,$2,$3,$4) ON CONFLICT ON CONSTRAINT base_records_redirects_from_key DO UPDATE SET to_id=EXCLUDED.to_id, updated_at=now() RETURNING id, kind, from_id, to_id",
                        &[&tenant, &kind, &from, &to],
                    )
                    .await?;
                changes.push(Change {
                    kind: "record_redirect".into(),
                    id: saved.get("id"),
                    // An empty `old` records a new redirect.
                    old: before.as_ref().map_or_else(|| json!({}), row),
                    new: row(&saved),
                });
                Ok(((), changes))
            })
        })
        .await
    }

    /// How many references each holder table has to `(kind, id)`, for this
    /// reader: only tables the reader may read, each counted by Grid's own
    /// bounded summary over the holder's table (its scoped catalog, field
    /// restrictions, cost admission and timeouts). References to records
    /// merged into `id` count too. A mounted kind's id is read in its one
    /// spelling and a malformed one is refused; an unmounted kind's is taken
    /// as given. The owner never learns its holders.
    pub async fn referrers(
        &self,
        db: &mut Db,
        scope: &Scope,
        kind: &str,
        id: &str,
    ) -> Result<Vec<Referrers>> {
        let id = match self.kind(kind) {
            Some(record) => Self::canonical(record, id).ok_or(Error::Invalid)?,
            None => id.to_owned(),
        };
        // Count for the survivor: a merged id names the record it moved to,
        // and every id merged into that record counts with it.
        let client = db.get().await?;
        let id = Self::redirected(&**client, scope.tenant(), kind, std::slice::from_ref(&id))
            .await?
            .remove(&id)
            .unwrap_or(id);
        let ids: Vec<String> = client
            .query(
                crate::matching::MEMBERSHIP_SQL,
                &[&scope.tenant(), &kind, &id],
            )
            .await?
            .iter()
            .map(|row| row.get("record_id"))
            .collect();
        db.release();
        let mut counts = Vec::new();
        'holders: for holder in &self.holders {
            let mut count = 0;
            for chunk in ids.chunks(MAX_CHOICES) {
                let spec = SummarySpec {
                    bounds: bilibi_grid::Bounds::default(),
                    filters: vec![
                        Filter {
                            column: holder.kind_field.into(),
                            test: Test::Equals(json!(kind)),
                        },
                        Filter {
                            column: holder.id_field.into(),
                            test: Test::OneOf(chunk.iter().map(|id| json!(id)).collect()),
                        },
                    ],
                    groupings: Vec::new(),
                    measures: Vec::new(),
                    min_count: None,
                    timezone: "UTC".into(),
                    max_groups: 1,
                };
                match bilibi_grid::summarize(db, scope, holder.table, &spec).await {
                    Ok(summary) => count += summary.total.rows,
                    // The reader may not read the table or one of its fields.
                    Err(QueryError::ForbiddenRoot | QueryError::Column(_, _)) => continue 'holders,
                    Err(error) => return Err(error.into()),
                }
            }
            counts.push(Referrers {
                table: holder.table,
                count,
            });
        }
        Ok(counts)
    }
}
