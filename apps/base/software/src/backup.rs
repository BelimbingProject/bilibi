//! The nightly backup of the whole instance: its settings, and when the last
//! good one was taken. The backup itself is `scripts/lib/backup.py`,
//! run as root by a timer, so it also works while this program does not
//! (docs/backup-and-restore.md).
use crate::{transport::Paths, MANAGE};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, ValueType, DEFINITIONS};
use jiff::Timestamp;
use serde_json::{json, Value};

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

/// Two missed nights. One late night is a server that was off for a while.
const LATE_SECONDS: i64 = 48 * 3600;

/// What the backup command last wrote to `backup.json`, read from disk outside
/// any database checkout. `None` when this server has no nightly backup.
pub(crate) struct Record {
    facts: Value,
    /// When the file was written, for a server still waiting for its first one.
    written: Option<Timestamp>,
}

pub(crate) fn read(paths: &Paths) -> Option<Record> {
    let file = paths.dir.join("backup.json");
    let written = std::fs::metadata(&file).ok()?.modified().ok();
    Some(Record {
        facts: serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?,
        written: written.and_then(|at| Timestamp::try_from(at).ok()),
    })
}

/// The `nightly_backup` fact of `base.software.status`. `reason` names a file
/// or a disk of the server, so only accounts that manage software get it.
pub(crate) fn json(record: Option<&Record>, on: bool, can_manage: bool) -> Value {
    let Some(Record { facts, written }) = record else {
        return json!({"state": "not_set_up"});
    };
    let good = &facts["last_good"];
    let at = |value: &Value| {
        value["at"]
            .as_str()
            .and_then(|at| at.parse::<Timestamp>().ok())
    };
    let old = at(good)
        .or(*written)
        .is_none_or(|at| Timestamp::now().as_second() - at.as_second() > LATE_SECONDS);
    let failed = facts["last_try"]["ok"] == false;
    let state = match (on, failed, old, good.is_object()) {
        (false, ..) => "off",
        (_, true, ..) => "failed",
        (_, _, true, _) => "late",
        (.., true) => "good",
        _ => "first_soon",
    };
    let mut nightly = json!({
        "state": state,
        "last_good": good.is_object().then(|| json!({"at": good["at"], "bytes": good["bytes"], "files": good["files"]})),
        "last_try_at": facts["last_try"]["at"],
    });
    if can_manage && state == "failed" {
        nightly["reason"] = facts["last_try"]["message"].clone();
    }
    nightly
}
