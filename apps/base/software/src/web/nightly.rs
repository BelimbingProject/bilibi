//! The last good nightly backup on the Software page, and what to do when
//! there is none lately.
use super::{instant, render, text, InstantCell};
use crate::{
    release_files::TerminalCommand,
    transport::{human, Paths},
};
use bilibi_database::Result;
use bilibi_datetime::DisplayContext;
use bilibi_ui::{ActionLink, Alert, Html, StatusKind};
use serde_json::Value;

const GUIDE: &str = "https://github.com/BelimbingProject/bilibi/blob/main/docs/server-install.md#backup-and-restore";

/// The value of "Last good backup", or `None` on a development run.
pub(super) fn last(display: &DisplayContext, status: &Value) -> Result<Option<Html>> {
    let nightly = &status["nightly_backup"];
    if nightly.is_null() {
        return Ok(None);
    }
    let good = &nightly["last_good"];
    let mut value = match good["at"].as_str().and_then(|at| instant(display, at)) {
        Some(i) => {
            let mut value = render(InstantCell {
                id: "software-last-backup-at".into(),
                i,
            })?;
            value.push(&Html::text(&format!(
                " ({})",
                human(good["bytes"].as_u64().unwrap_or_default())
            )));
            value
        }
        None if nightly["state"] == "first_soon" => {
            Html::text("None yet. The first one runs within the hour.")
        }
        None => Html::text("None yet."),
    };
    if nightly["state"] == "off" {
        value.push(&Html::text(" Nightly backup is off."));
    }
    Ok(Some(value))
}

/// Shown on both tabs: a server without a recent backup loses data for good
/// when its disk or database fails.
pub(super) fn problem(status: &Value, paths: Option<&Paths>, can_manage: bool) -> Result<Html> {
    let nightly = &status["nightly_backup"];
    let what = match text(&nightly["state"]) {
        "not_set_up" => "This server has no nightly backup.",
        "failed" => "The last backup failed.",
        "late" => "This server has no backup from the last two days.",
        _ => return Ok(Html::EMPTY),
    };
    let mut body = Html::text(what);
    let mut command = Html::EMPTY;
    if !can_manage {
        body.push(&Html::text(" Tell the server owner."));
    } else if nightly["state"] == "not_set_up" {
        body.push(&Html::text(" "));
        body.push(&render(ActionLink {
            id: "software-backup-setup",
            href: GUIDE,
            title: "Set up nightly backup",
            body: Html::text("Set up nightly backup"),
            ..ActionLink::default()
        })?);
    } else {
        if let Some(reason) = nightly["reason"].as_str() {
            body.push(&Html::text(&format!(" {reason}")));
        }
        let name = paths.map_or("production", |paths| paths.name.as_str());
        command = render(TerminalCommand {
            id: "software-backup-now",
            command: &format!("sudo bilibi backup {name}"),
        })?;
    }
    let mut problem = render(Alert {
        kind: StatusKind::Warning,
        id: "software-backup-problem",
        body,
        ..Alert::default()
    })?;
    problem.push(&command);
    Ok(problem)
}
