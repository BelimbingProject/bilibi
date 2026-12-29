//! The nightly backup of the whole instance: its settings. The backup itself
//! is `scripts/lib/backup.py`, run as root by a timer, so it also works while
//! this program does not (docs/backup-and-restore.md).
use crate::MANAGE;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, ValueType, DEFINITIONS};
use serde_json::json;

// backup.py reads these from the database; keep its defaults (`SETTINGS`
// there) equal to these.
pub(crate) const NIGHTLY: &str = "software.nightly_backup";

macro_rules! setting {
    ($key:expr, $type:ident, $default:expr, $min:expr, $max:expr, $label:literal, $help:literal) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, Provenance {
            module: "base/software", source: file!(), line: line!(),
        }, &Setting::Definition(Definition {
            value_type: ValueType::$type, scopes: &[ScopeKind::Global], default: || json!($default),
            nullable: false, encrypted: false,
            minimum: $min, maximum: $max, validator: None,
            editor: Some(Editor { group: "Software", label: $label, help: $help, capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
        })) }
    };
}
setting!(
    NIGHTLY,
    Boolean,
    true,
    None,
    None,
    "Nightly backup",
    "Back up the database, uploaded files and keys on this server every night (server owner only)."
);
setting!(
    "software.backup_hour",
    Integer,
    2,
    Some(0.0),
    Some(23.0),
    "Backup hour (0 to 23)",
    "The hour when the nightly backup starts, in your business's timezone (server owner only)."
);
setting!(
    "software.backup_keep_days",
    Integer,
    14,
    Some(1.0),
    Some(365.0),
    "Days to keep backups",
    "Older backups are deleted, but never the last good one (server owner only)."
);
