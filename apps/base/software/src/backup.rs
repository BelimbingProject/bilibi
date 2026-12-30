//! The nightly backup of the whole instance: its settings, and when the last
//! good one was taken. The backup itself is `scripts/lib/backup.py`,
//! run as root by a timer, so it also works while this program does not
//! (docs/backup-and-restore.md). A failed or late one is a server problem, so
//! `base/monitor` tells the owner.
use crate::{transport::Paths, MANAGE};
use bilibi_database::Error;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_monitor::{Check, CheckFuture, CheckService, Problem, ServerCheck, CHECKS};
use bilibi_settings::{
    Definition, Editor, ScopeKind, Setting, Settings, Validator, ValueType, DEFINITIONS,
};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::sync::Arc;

// backup.py reads these from the database; keep its defaults (`SETTINGS`
// there) equal to these.
pub(crate) const NIGHTLY: &str = "software.nightly_backup";
pub(crate) const COPY_FOLDER: &str = "software.backup_copy_folder";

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

inventory::submit! { Contribution::new(DEFINITIONS, COPY_FOLDER, Provenance {
    module: "base/software", source: file!(), line: line!(),
}, &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Global], default: || json!(""),
    nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator {
        accepts: |value: &Value| value.as_str().is_some_and(|path| path.is_empty() ||
            (path.starts_with('/') && path.len() <= 4096 && !path.chars().any(char::is_control))),
        message: "Enter an absolute folder path, or leave it blank.",
    }),
    editor: Some(Editor { group: "Software", label: "Second backup folder",
        help: "Enter a folder on another disk, or leave blank.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }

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
pub(crate) fn json(
    record: Option<&Record>,
    on: bool,
    copy_configured: bool,
    can_manage: bool,
) -> Value {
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
    let attempt = &facts["last_try"];
    let pending_too_long = attempt["pending"] == true
        && at(attempt)
            .is_none_or(|at| Timestamp::now().as_second() - at.as_second() > LATE_SECONDS);
    let copy_failed = attempt["copy_failed"] == true && copy_configured;
    let failed = (attempt["ok"] == false && (attempt["copy_failed"] != true || copy_configured))
        || (pending_too_long && copy_configured);
    let copy_unsupported = copy_configured && facts["copy_supported"] != true;
    let state = match (on, failed, old, good.is_object()) {
        (false, ..) => "off",
        _ if copy_unsupported => "copy_unavailable",
        (_, true, ..) => "failed",
        (_, _, true, _) => "late",
        (.., true) => "good",
        _ => "first_soon",
    };
    let mut nightly = json!({
        "state": state,
        "last_good": good.is_object().then(|| json!({"at": good["at"], "bytes": good["bytes"], "files": good["files"]})),
        "last_try_at": facts["last_try"]["at"],
        "copy_failed": copy_failed,
    });
    if can_manage && state == "failed" {
        nightly["reason"] = facts["last_try"]["message"].clone();
    }
    nightly
}

/// The monitor's `backup` check, built by the `base/software.backup-check`
/// service.
struct Watched {
    settings: Arc<Settings>,
    paths: Option<Paths>,
}
impl Check for Watched {
    fn check<'a>(&'a self, db: &'a mut bilibi_database::Db, _open: bool) -> CheckFuture<'a> {
        Box::pin(async move {
            let Some(paths) = &self.paths else {
                return Ok(None);
            };
            let (on, copy_configured) = {
                let client = db.get().await?;
                let on = self
                    .settings
                    .get_global(&**client, NIGHTLY)
                    .await
                    .map_err(|_| Error::Internal)?
                    != false;
                let folder = self
                    .settings
                    .get_global(&**client, COPY_FOLDER)
                    .await
                    .map_err(|_| Error::Internal)?;
                (on, folder.as_str().is_some_and(|value| !value.is_empty()))
            };
            // The Software page's judgement, so the two never disagree.
            let state = json(read(paths).as_ref(), on, copy_configured, true);
            let title = match state["state"].as_str() {
                Some("copy_unavailable") => "The second backup copy is not active",
                Some("failed") if state["copy_failed"] == true => "The second backup copy failed",
                Some("failed") => "The last backup failed",
                Some("late") => "No backup in the last two days",
                _ => return Ok(None),
            };
            Ok(Some(Problem {
                title: title.into(),
                body: if state["state"] == "copy_unavailable" {
                    "Update the server tools to start the second backup copy.".into()
                } else if state["copy_failed"] == true {
                    format!(
                        "{} On the server, run: sudo bilibi backup {}",
                        state["reason"]
                            .as_str()
                            .unwrap_or("Check the second backup folder."),
                        paths.name
                    )
                } else {
                    format!("On the server, run: sudo bilibi backup {}", paths.name)
                },
            }))
        })
    }
}

pub(crate) fn check_service(settings: Arc<Settings>) -> CheckService {
    CheckService(Arc::new(Watched {
        settings,
        paths: Paths::from_env(),
    }))
}
pub(crate) const CHECK: &str = "base/software.backup-check";
inventory::submit! { Contribution::new(CHECKS, "backup", Provenance {
    module: "base/software", source: file!(), line: line!(),
}, &ServerCheck { service: CHECK }) }
