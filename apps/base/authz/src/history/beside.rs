//! What a module adds to the History of pages without touching the page: the
//! names behind the ids its audit values store, and the rows it keeps beside
//! another module's record.
use super::{shaped, Reader, TrailSet};
use bilibi_database::Db;
use bilibi_module_registry::{Consumer, Entry, RegistryError};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeSet;

pub const HISTORY_NAMES: &str = "base/authz.history_names";
pub const HISTORY_PARTS: &str = "base/authz.history_parts";

/// Which table's records the ids in the audit values of `kinds` point at, by
/// field. A field of a list or a nested object is named by its own key alone.
/// Contributed by the module that writes the kinds, with
/// [`crate::history_names!`]. The table's owner says how a record is named and
/// to whom (`bilibi_table_columns::OwnedTable::named`), and a reader who may
/// not know the name sees the number.
pub struct HistoryNames {
    pub kinds: &'static [&'static str],
    pub fields: &'static [(&'static str, &'static str)],
}

/// Rows a module keeps beside another module's `record` under ids of their
/// own. They join the History of every page that shows that record.
/// Contributed with [`crate::history_part!`].
pub struct HistoryPart {
    /// The audit kind of the record, as its page declares it (`product`).
    pub record: &'static str,
    pub owner: &'static dyn PartOwner,
}

/// The live answer of a [`HistoryPart`]'s owner.
pub trait PartOwner: Send + Sync {
    /// The owner's own rows that belong to the record `id` and that this
    /// person may see now; none is an empty list. The page has already
    /// admitted the person to the record. For [`Reader::Auditor`] the owner
    /// leaves out only its own permission. `id` may be request input.
    fn sets<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        id: &'a str,
        reader: Reader,
    ) -> ProofFuture<'a, Vec<TrailSet>>;
}

/// Names the records the ids of some audit kinds point at ([`HistoryNames`]):
/// the module, its audit kinds and each field with the table it points at.
#[macro_export]
macro_rules! history_names {
    ($module:literal, [$($kind:expr),+ $(,)?], [$($field:expr),+ $(,)?] $(,)?) => {
        $crate::inventory::submit! {
            $crate::Contribution::new(
                $crate::history::HISTORY_NAMES,
                concat!($module, ".names@", file!(), ":", line!()),
                $crate::Provenance { module: $module, source: file!(), line: line!() },
                &$crate::history::HistoryNames { kinds: &[$($kind),+], fields: &[$($field),+] },
            )
        }
    };
}

/// Adds a module's rows to the History of another module's record
/// ([`HistoryPart`]): the module, the record's audit kind and the owner.
#[macro_export]
macro_rules! history_part {
    ($module:literal, $record:expr, $owner:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::Contribution::new(
                $crate::history::HISTORY_PARTS,
                concat!($module, ".part@", file!(), ":", line!()),
                $crate::Provenance { module: $module, source: file!(), line: line!() },
                &$crate::history::HistoryPart { record: $record, owner: $owner },
            )
        }
    };
}

fn fault(entry: &Entry, reason: impl std::fmt::Display) -> RegistryError {
    RegistryError::Contribution(format!(
        "{} at {}:{} {reason}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

fn validate_names(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    let mut seen = BTreeSet::new();
    for entry in entries {
        let names = entry.get::<HistoryNames>()?;
        if names.kinds.is_empty() || !names.kinds.iter().all(|kind| shaped(kind)) {
            return Err(fault(entry, "needs the audit kinds it speaks for"));
        }
        for (field, table) in names.fields {
            if field.is_empty() || field.contains('.') || table.is_empty() {
                return Err(fault(
                    entry,
                    format!("needs a key without '.' and a table for {field:?}"),
                ));
            }
            for kind in names.kinds {
                if !seen.insert((*kind, *field)) {
                    return Err(fault(entry, format!("names {field} of {kind} twice")));
                }
            }
        }
    }
    Ok(())
}
fn validate_parts(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        if !shaped(entry.get::<HistoryPart>()?.record) {
            return Err(fault(
                entry,
                "needs the audit kind of the record it extends",
            ));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<HistoryNames>(HISTORY_NAMES, "base/authz", validate_names) }
inventory::submit! { Consumer::new::<HistoryPart>(HISTORY_PARTS, "base/authz", validate_parts) }
