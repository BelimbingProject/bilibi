//! Batched record visibility checks on the caller's connection: one owner call
//! per [`MAX_PER_KIND`] distinct records of each kind, used by `resolve_on`,
//! `search_on`, Grid's report-subject proofs, and Domains checking visibility
//! on their own lists.
use crate::{
    declaration::RecordKind,
    records::{Records, Reference, MAX_PER_KIND},
};
use bilibi_database::Result;
use bilibi_tenancy::{ProofFuture, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};

impl Records {
    /// Authorizes `ids` (already canonical survivor ids) against `record`'s
    /// owner in chunks of [`MAX_PER_KIND`], returning only ids present in `ids`.
    pub(crate) async fn authorize_chunked(
        record: &RecordKind,
        client: &dyn ReadClient,
        scope: &Scope,
        ids: &[String],
    ) -> Result<BTreeSet<String>> {
        let mut readable = BTreeSet::new();
        for chunk in ids.chunks(MAX_PER_KIND) {
            let allowed = record.owner.authorize_many(client, scope, chunk).await?;
            for id in chunk {
                if allowed.contains(id) {
                    readable.insert(id.clone());
                }
            }
        }
        Ok(readable)
    }

    /// Checks selection eligibility for `ids` (already canonical survivor ids)
    /// against `record`'s owner in chunks of [`MAX_PER_KIND`].
    pub(crate) async fn select_chunked(
        record: &RecordKind,
        client: &dyn ReadClient,
        scope: &Scope,
        ids: &[String],
    ) -> Result<BTreeSet<String>> {
        let mut selectable = BTreeSet::new();
        for chunk in ids.chunks(MAX_PER_KIND) {
            let allowed = record.owner.select_many(client, scope, chunk).await?;
            for id in chunk {
                if allowed.contains(id) {
                    selectable.insert(id.clone());
                }
            }
        }
        Ok(selectable)
    }

    /// Which of `ids` of `kind` this reader may view, checked in batches of
    /// [`MAX_PER_KIND`] on the caller's connection (no pool checkout, no
    /// transaction control). Uses the owner's read rule without the Grid
    /// projection that [`Records::resolve`] also applies: unknown or unmounted
    /// kinds, malformed ids, removed or other-tenant records, and records the
    /// owner refuses are omitted, never errors. Merged records follow
    /// redirects to their survivor; each readable input id is returned in the
    /// spelling passed in `ids`, so a list can test membership directly.
    pub async fn readable_many<S: AsRef<str>>(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        kind: &str,
        ids: &[S],
    ) -> Result<BTreeSet<String>> {
        if ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let Some(record) = self.kind(kind) else {
            return Ok(BTreeSet::new());
        };
        let pairs: Vec<(&str, String)> = ids
            .iter()
            .filter_map(|raw| {
                let raw = raw.as_ref();
                Self::canonical(record, raw).map(|canonical| (raw, canonical))
            })
            .collect();
        if pairs.is_empty() {
            return Ok(BTreeSet::new());
        }
        let wanted: Vec<String> = pairs
            .iter()
            .map(|(_, id)| id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let moved = Self::redirected(client, scope.tenant(), kind, &wanted).await?;
        let mut by_target: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for (raw, canonical) in pairs {
            let target = moved.get(&canonical).cloned().unwrap_or(canonical);
            by_target.entry(target).or_default().push(raw);
        }
        let targets: Vec<String> = by_target.keys().cloned().collect();
        let allowed = Self::authorize_chunked(record, client, scope, &targets).await?;
        let mut readable = BTreeSet::new();
        for target in allowed {
            if let Some(raws) = by_target.get(&target) {
                readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
            }
        }
        Ok(readable)
    }

    /// Batched visibility check for mixed `(kind, id)` references on the
    /// caller's connection: groups by kind and calls [`Records::readable_many`]
    /// once per kind, returning the subset of `references` that `scope` may
    /// view.
    pub async fn readable_references(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        references: &[Reference],
    ) -> Result<BTreeSet<Reference>> {
        let mut by_kind: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for reference in references {
            by_kind
                .entry(reference.kind.as_str())
                .or_default()
                .push(reference.id.as_str());
        }
        let mut readable = BTreeSet::new();
        for (kind, ids) in by_kind {
            for id in self.readable_many(client, scope, kind, &ids).await? {
                readable.insert(Reference::new(kind, id));
            }
        }
        Ok(readable)
    }
}

impl bilibi_grid::SubjectAccess for Records {
    fn integer_key(&self, kind: &str) -> bool {
        self.kind(kind).is_some_and(Self::integer_key)
    }

    fn readable_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        kind: &'a str,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let Some(record) = self.kind(kind) else {
                return Ok(BTreeSet::new());
            };
            // Grid already canonicalized and resolved merge survivors in SQL,
            // so authorize the valid ids directly without re-querying redirects.
            let mut by_canonical: BTreeMap<String, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Some(canonical) = Self::canonical(record, raw) {
                    by_canonical
                        .entry(canonical)
                        .or_default()
                        .push(raw.as_str());
                }
            }
            if by_canonical.is_empty() {
                return Ok(BTreeSet::new());
            }
            let wanted: Vec<String> = by_canonical.keys().cloned().collect();
            let allowed = Self::authorize_chunked(record, client, scope, &wanted).await?;
            let mut readable = BTreeSet::new();
            for canonical in allowed {
                if let Some(raws) = by_canonical.get(&canonical) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
        })
    }
}
