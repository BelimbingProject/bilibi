//! Extra subline facts contributed for a searchable table another module owns
//! (`bilibi_search::contribute_subline!`). For example, `core/affiliation`
//! contributes a contact's current company and role to `persons` without
//! `core/person` depending on `core/affiliation` or `core/company`.
use crate::{model::MAX_SUBTITLE, Count, Hit, Kind};
use bilibi_database::Result;
use bilibi_module_registry::{Entry, Provenance, RegistryError};
use bilibi_records::{Records, Reference};
use bilibi_tenancy::Scope;
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    pin::Pin,
};

/// The registry consumer modules submit extra search hit sublines to.
pub const SUBLINES: &str = "base/search.sublines";
const MAX_SUBLINES: usize = 64;

/// One item a [`SublineProvider`] contributes to a search hit's subline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SublinePart {
    /// Plain text already authorized for this reader (such as a job title).
    /// Blank values are omitted.
    Text(String),
    /// A `base/records` reference; Search names it for this reader through
    /// `base/records` in the same snapshot and leaves it out when the reader
    /// may not view it.
    Record(Reference),
}

impl SublinePart {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }
    pub fn record(kind: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Record(Reference::new(kind, id))
    }
}

pub type SublineFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HashMap<String, Vec<SublinePart>>>> + Send + 'a>>;

/// Resolves extra subline facts for a batch of search hit keys in the caller's
/// `REPEATABLE READ` transaction.
///
/// The provider owns its own tables and authorization checks. When the reader
/// may not view the provider's data, return an empty map rather than
/// `Error::Forbidden` so the hit itself still appears with its fallback
/// subtitle. Any [`SublinePart::Record`] is named and authorized through
/// `base/records` before it reaches the subline.
pub trait SublineProvider: Send + Sync {
    fn resolve<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> SublineFuture<'a>;
}

/// Extra subline facts contributed for a searchable Grid table another module
/// owns (`bilibi_search::contribute_subline!`).
#[derive(Clone, Copy)]
pub struct Subline {
    /// The searchable Grid table id this enriches (for example `"persons"`).
    pub table: &'static str,
    /// Resolves per-hit subline parts for this reader.
    pub provider: &'static dyn SublineProvider,
}

impl Subline {
    pub const fn new(table: &'static str, provider: &'static dyn SublineProvider) -> Self {
        Self { table, provider }
    }
}

impl fmt::Debug for Subline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subline")
            .field("table", &self.table)
            .finish()
    }
}

fn invalid(provenance: &Provenance, why: impl fmt::Display) -> RegistryError {
    RegistryError::Contribution(format!(
        "search subline from {} ({}:{}): {why}",
        provenance.module, provenance.source, provenance.line
    ))
}

/// The registry validator for [`SUBLINES`]: each contribution names a valid
/// Grid table id. Whether that table is searchable is checked at boot.
pub(crate) fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    if entries.len() > MAX_SUBLINES {
        return Err(RegistryError::Contribution(format!(
            "more than {MAX_SUBLINES} search sublines"
        )));
    }
    for entry in entries {
        let decl = entry.get::<Subline>()?;
        if !bilibi_grid::id_valid(decl.table) {
            return Err(invalid(
                &entry.provenance,
                format!("invalid table id {}", decl.table),
            ));
        }
    }
    Ok(())
}

/// Enriches `hits` with any contributed [`Subline`]s and `related` references
/// inside the search's `REPEATABLE READ` transaction.
///
/// When a hit's contributed parts resolve to at least one visible item, they
/// replace its fallback `subtitle` (up to [`MAX_SUBTITLE`] items); otherwise
/// the hit keeps its own `subtitle`. Related record labels then lead the line.
/// Any hit that matched only through its related record (`!own_matched[i]`) is
/// dropped if `base/records` (including the target owner's `authorize_many`)
/// refuses to name that related record, preventing any existence oracle.
pub(crate) async fn apply(
    tx: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    records: &Records,
    hits: &mut Vec<Hit>,
    counts: &mut [Count],
    own_matched: &[bool],
    related: Vec<(usize, Reference)>,
) -> Result<()> {
    let mut by_kind: BTreeMap<&'static str, (&'static Kind, Vec<usize>)> = BTreeMap::new();
    for (index, hit) in hits.iter().enumerate() {
        if !hit.kind.sublines.is_empty() {
            by_kind
                .entry(hit.kind.id)
                .or_insert_with(|| (hit.kind, Vec::new()))
                .1
                .push(index);
        }
    }

    let mut contributed: BTreeMap<usize, Vec<SublinePart>> = BTreeMap::new();
    for (kind, indices) in by_kind.into_values() {
        let mut seen = HashMap::new();
        let mut ids = Vec::new();
        for &hit_index in &indices {
            let id = &hits[hit_index].id;
            if seen.insert(id.as_str(), ()).is_none() {
                ids.push(id.clone());
            }
        }
        for subline in &kind.sublines {
            let resolved = subline.provider.resolve(tx, scope, &ids).await?;
            for &hit_index in &indices {
                if let Some(parts) = resolved.get(&hits[hit_index].id) {
                    if !parts.is_empty() {
                        contributed
                            .entry(hit_index)
                            .or_default()
                            .extend(parts.iter().cloned());
                    }
                }
            }
        }
    }

    let mut references: Vec<Reference> = Vec::with_capacity(related.len());
    let mut related_slots: Vec<(usize, usize)> = Vec::with_capacity(related.len());
    for (hit_index, reference) in related {
        related_slots.push((hit_index, references.len()));
        references.push(reference);
    }

    enum Pending {
        Text(String),
        Record(usize),
    }
    let mut pending: Vec<(usize, Vec<Pending>)> = Vec::with_capacity(contributed.len());
    for (hit_index, parts) in contributed {
        let mut slots = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                SublinePart::Text(text) => slots.push(Pending::Text(text)),
                SublinePart::Record(reference) => {
                    slots.push(Pending::Record(references.len()));
                    references.push(reference);
                }
            }
        }
        pending.push((hit_index, slots));
    }

    let resolved = if references.is_empty() {
        Vec::new()
    } else {
        records.resolve_on(tx, scope, &references).await?
    };

    for (hit_index, slots) in pending {
        let mut detail = Vec::new();
        for slot in slots {
            if detail.len() >= MAX_SUBTITLE {
                break;
            }
            let value = match slot {
                Pending::Text(text) => Some(text),
                Pending::Record(at) => resolved[at].label.clone(),
            };
            if let Some(value) = value {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    detail.push(trimmed.to_owned());
                }
            }
        }
        if !detail.is_empty() {
            hits[hit_index].detail = detail;
        }
    }

    let mut keep: Vec<bool> = own_matched.to_vec();
    for (hit_index, at) in related_slots {
        if let Some(label) = &resolved[at].label {
            hits[hit_index].detail.insert(0, label.clone());
            if let Some(slot) = keep.get_mut(hit_index) {
                *slot = true;
            }
        }
    }
    if keep.iter().any(|kept| !*kept) {
        let mut dropped: HashMap<&'static str, u64> = HashMap::new();
        let mut index = 0;
        hits.retain(|hit| {
            let kept = keep.get(index).copied().unwrap_or(true);
            index += 1;
            if !kept {
                *dropped.entry(hit.kind.id).or_insert(0) += 1;
            }
            kept
        });
        for count in counts.iter_mut() {
            if let Some(removed) = dropped.get(count.kind.id) {
                count.matched = count.matched.saturating_sub(*removed);
            }
        }
    }

    Ok(())
}
