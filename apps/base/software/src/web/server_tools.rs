//! The one-time notice on a server whose own tools are from before updates
//! brought newer ones.
use super::render;
use crate::transport::Paths;
use bilibi_database::Result;
use bilibi_ui::{ActionLink, Alert, Html, StatusKind};

const GUIDE: &str = "https://github.com/BelimbingProject/bilibi/blob/main/docs/server-install.md#the-installer-service";

pub(super) fn notice(paths: Option<&Paths>, can_manage: bool) -> Result<Html> {
    if !can_manage || paths.is_none_or(Paths::takes_server_tools) {
        return Ok(Html::EMPTY);
    }
    let mut body = Html::text(
        "Updates do not change this server's service file and backup job yet. Update the server tools once in a terminal, and every later update includes them. ",
    );
    body.push(&render(ActionLink {
        id: "software-server-tools-guide",
        href: GUIDE,
        title: "Update server tools",
        body: Html::text("Update server tools"),
        ..ActionLink::default()
    })?);
    render(Alert {
        kind: StatusKind::Info,
        id: "software-server-tools",
        body,
        ..Alert::default()
    })
}
