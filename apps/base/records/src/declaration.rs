//! Record kinds and reference holders, declared by their owners the way
//! capabilities and pick-lists are: one typed contribution each, validated at
//! boot, discovered with no central list. A module that is not mounted
//! declares nothing, so its kind's references show as unavailable.
use bilibi_module_registry::{Consumer, Entry, Module, RegistryError, Result};
use bilibi_tenancy::{PortalScope, ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::BTreeSet;

pub const KINDS: &str = "base/records.kinds";
pub const HOLDERS: &str = "base/records.holders";
pub const PORTAL_STEP_UP: &str = "base/records.portal_step_up";

/// What an owner answers for one record and one reader.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// A live record of the reader's tenant that the reader may view.
    Readable,
    /// No such record for this reader: missing, removed or another tenant's.
    NotFound,
    /// The record exists but the reader may not view it.
    Forbidden,
}

/// Implement on the owner's own type. Load the live record with the caller's
/// sealed scope and check the owner's own view capability; an id is a
/// request, never proof. Like Media's `SubjectOwner::authorize`.
///
/// Override [`RecordOwner::authorize_many`] (and [`RecordOwner::select_many`])
/// so list reads, Grid subject checks and picker searches run in a small fixed
/// number of queries per kind instead of checking one id at a time.
pub trait RecordOwner: Send + Sync {
    /// Check a new selection. Owners may refuse retired records here while
    /// keeping earlier references readable through `authorize`.
    fn select<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        self.authorize(client, scope, id)
    }
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access>;
    /// Batched `authorize`: return the subset of `ids` that `scope` may view,
    /// under the exact same rules as [`RecordOwner::authorize`], on the
    /// caller's connection. Returns an empty set without querying when `ids`
    /// is empty.
    ///
    /// The default checks each id through [`RecordOwner::authorize`]. Override
    /// it with one capability check and one set query (`id = ANY($...)`) per
    /// batch.
    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut readable = BTreeSet::new();
            for id in ids {
                if self.authorize(client, scope, id).await? == Access::Readable {
                    readable.insert(id.clone());
                }
            }
            Ok(readable)
        })
    }
    /// Batched `select`: return the subset of `ids` that `scope` may select as
    /// a new reference, under the exact same rules as [`RecordOwner::select`],
    /// on the caller's connection. Returns an empty set without querying when
    /// `ids` is empty.
    ///
    /// The default checks each id through [`RecordOwner::select`], so an owner
    /// that overrides `select` never silently bypasses it; an owner whose
    /// selection rule matches `authorize` should delegate `select_many` to
    /// `self.authorize_many(client, scope, ids)`.
    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut selectable = BTreeSet::new();
            for id in ids {
                if self.select(client, scope, id).await? == Access::Readable {
                    selectable.insert(id.clone());
                }
            }
            Ok(selectable)
        })
    }
}

/// Which records of one kind currently require the portal session to hold a
/// declared Base Step-up operation. The owner answers in one batch from its
/// own records; a holder such as Core Document never copies that decision.
pub trait PortalProtection: Send + Sync {
    fn protected<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        portal: &'a PortalScope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>>;
}

/// A record owner's portal step-up rule. When the session does not hold
/// `operation`, holders hide references to the ids `protection` returns.
pub struct PortalStepUp {
    pub kind: &'static str,
    pub operation: &'static str,
    pub protection: &'static dyn PortalProtection,
}
impl PortalStepUp {
    pub const fn new(
        kind: &'static str,
        operation: &'static str,
        protection: &'static dyn PortalProtection,
    ) -> Self {
        Self {
            kind,
            operation,
            protection,
        }
    }
}

/// One kind of record an owner lets other modules point at.
pub struct RecordKind {
    /// The audit kind the owner already writes in `Change.kind` (`person`,
    /// `company`, `finance.receivables.document`).
    pub key: &'static str,
    /// The owner's Grid table; it must claim `key` in `record_types` and
    /// name a `label_field`.
    pub table: &'static str,
    /// The record's page, a contributed GET page route with one `{id}`.
    pub path: Option<&'static str>,
    /// The lower-case singular noun people use for one record of this kind,
    /// when the Grid table's label does not derive it (`Records::kind_nouns`).
    pub singular: Option<&'static str>,
    /// Text fields of the Grid table, or Grid paths from it that read text, a
    /// picker search also matches beside the `label_field` (a contact's
    /// `email` and `work.work_email:list`). Hits are still named by the label.
    pub search_fields: &'static [&'static str],
    pub owner: &'static dyn RecordOwner,
}
impl RecordKind {
    pub const fn new(
        key: &'static str,
        table: &'static str,
        owner: &'static dyn RecordOwner,
    ) -> Self {
        Self {
            key,
            table,
            path: None,
            singular: None,
            search_fields: &[],
            owner,
        }
    }
    /// The record's page, such as `/contacts/{id}`.
    pub const fn page(self, path: &'static str) -> Self {
        Self {
            path: Some(path),
            ..self
        }
    }
    /// The lower-case singular noun for one record, such as
    /// `"defect or feature request"` for a table labelled "Defects and requests".
    /// Without it `Records::kind_nouns` strips the plural from the table's label,
    /// which only suits labels that are a plain plural ("Contacts").
    pub const fn singular(self, noun: &'static str) -> Self {
        Self {
            singular: Some(noun),
            ..self
        }
    }
    /// Text fields or text Grid paths a picker search matches beside the
    /// label, such as `&["email", "work.work_email:list"]`, so a person is
    /// found by any name or email they have. A field restricted or masked for
    /// the reader, or a path through a table they may not read, is not searched.
    pub const fn searches(self, fields: &'static [&'static str]) -> Self {
        Self {
            search_fields: fields,
            ..self
        }
    }
    /// The page of one record, when the kind has one.
    pub fn path_of(&self, id: &str) -> Option<String> {
        self.path.map(|path| path.replace("{id}", id))
    }
}

/// A holder's table of references: its Grid table and the two text fields
/// holding `(record_kind, record_id)`. `referrers` counts through it.
pub struct Holder {
    pub table: &'static str,
    pub kind_field: &'static str,
    pub id_field: &'static str,
}

pub const DELETION_GUARDS: &str = "base/records.deletion_guards";

pub struct DeletionGuard {
    pub is_used:
        for<'a> fn(&'a dyn ReadClient, &'a Scope, &'a str, &'a [String]) -> ProofFuture<'a, bool>,
}
inventory::submit! { bilibi_module_registry::Consumer::new::<DeletionGuard>(DELETION_GUARDS, "base/records", |_| Ok(())) }

/// Declares one record kind from module `$module`:
/// `bilibi_records::declare!("core/person", RecordKind::new("person", "persons", &OWNER).page("/contacts/{id}"));`
#[macro_export]
macro_rules! declare {
    ($module:literal, $kind:expr) => {
        $crate::inventory::submit! {{
            const KIND: $crate::RecordKind = $kind;
            $crate::Contribution::new(
                $crate::KINDS,
                KIND.key,
                $crate::Provenance { module: $module, source: file!(), line: line!() },
                &KIND,
            )
        }}
    };
}

/// Declares one table of references from module `$module`:
/// `bilibi_records::holder!("domain/notes", Holder { table: "notes", kind_field: "record_kind", id_field: "record_id" });`
#[macro_export]
macro_rules! holder {
    ($module:literal, $holder:expr) => {
        $crate::inventory::submit! {{
            const HOLDER: $crate::Holder = $holder;
            $crate::Contribution::new(
                $crate::HOLDERS,
                HOLDER.table,
                $crate::Provenance { module: $module, source: file!(), line: line!() },
                &HOLDER,
            )
        }}
    };
}

/// Declares the portal step-up rule for one record kind. The record owner and
/// the rule contributor must be the same module, so another module cannot
/// hide or relax its records.
#[macro_export]
macro_rules! portal_step_up {
    ($module:literal, $rule:expr) => {
        $crate::inventory::submit! {{
            const RULE: $crate::PortalStepUp = $rule;
            $crate::Contribution::new(
                $crate::PORTAL_STEP_UP,
                RULE.kind,
                $crate::Provenance { module: $module, source: file!(), line: line!() },
                &RULE,
            )
        }}
    };
}

/// A kind key: lower-case dotted words of letters, digits, `_` and `-`.
pub(crate) fn key_shaped(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 100
        && key.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        })
}

fn at(entry: &Entry) -> String {
    format!(
        "{} at {}:{}",
        entry.id, entry.provenance.source, entry.provenance.line
    )
}

/// The contributor must depend on `base/records`, so a stray registration
/// cannot borrow its trust.
pub(crate) fn depends(entry: &Entry) -> bool {
    entry.provenance.module == "base/records"
        || inventory::iter::<Module>
            .into_iter()
            .any(|m| m.id == entry.provenance.module && m.dependencies.contains(&"base/records"))
}

/// The checks that need nothing but the declarations. The Grid table, its
/// `record_types` and `label_field`, and the page route are checked by the
/// service factory, where those catalogs are ready.
fn validate_kinds(entries: &[Entry]) -> Result<()> {
    let mut keys = BTreeSet::new();
    for entry in entries {
        let kind = entry.get::<RecordKind>()?;
        let refuse = |reason: String| {
            Err(RegistryError::Contribution(format!(
                "record kind {} {reason}",
                at(entry)
            )))
        };
        if !key_shaped(kind.key) || entry.id != kind.key {
            return refuse("must be keyed by its audit kind, in lower case".into());
        }
        if !keys.insert(kind.key) {
            return refuse("is registered twice".into());
        }
        if !depends(entry) {
            return refuse(format!(
                "is contributed by {}, which does not depend on base/records",
                entry.provenance.module
            ));
        }
        if let Some(path) = kind.path {
            if !path.starts_with('/') || path.matches("{id}").count() != 1 || path.contains("?") {
                return refuse(format!("has page path {path}: it needs exactly one {{id}}"));
            }
        }
    }
    Ok(())
}

fn validate_holders(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let holder = entry.get::<Holder>()?;
        if entry.id != holder.table || holder.kind_field == holder.id_field {
            return Err(RegistryError::Contribution(format!(
                "record holder {} must be keyed by its Grid table and name two fields",
                at(entry)
            )));
        }
        if !depends(entry) {
            return Err(RegistryError::Contribution(format!(
                "record holder {} is contributed by {}, which does not depend on base/records",
                at(entry),
                entry.provenance.module
            )));
        }
    }
    Ok(())
}

fn validate_portal_step_up(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let rule = entry.get::<PortalStepUp>()?;
        if entry.id != rule.kind || !key_shaped(rule.kind) || rule.operation.is_empty() {
            return Err(RegistryError::Contribution(format!(
                "portal step-up rule {} must be keyed by a shaped record kind and name an operation",
                at(entry)
            )));
        }
        if !depends(entry) {
            return Err(RegistryError::Contribution(format!(
                "portal step-up rule {} is contributed by {}, which does not depend on base/records",
                at(entry),
                entry.provenance.module
            )));
        }
    }
    Ok(())
}

inventory::submit! { Consumer::new::<RecordKind>(KINDS, "base/records", validate_kinds) }
inventory::submit! { Consumer::new::<Holder>(HOLDERS, "base/records", validate_holders) }
inventory::submit! { Consumer::new::<PortalStepUp>(PORTAL_STEP_UP, "base/records", validate_portal_step_up) }
