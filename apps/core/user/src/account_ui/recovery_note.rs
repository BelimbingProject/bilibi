//! What to do when a company account cannot be sent a recovery email.
use super::render;
use crate::Account;
use bilibi_database::Result;
use bilibi_security::Scope;
use bilibi_ui::{Alert, Html, StatusKind};

/// `details`, preceded by the next step when `account` has no recovery address.
pub(super) fn prepend(
    details: Html,
    account: &Account,
    can_edit: bool,
    scope: &Scope,
) -> Result<Html> {
    let Some(sign_in) = account.company_sign_in.as_deref() else {
        return Ok(details);
    };
    if !can_edit
        || scope.impersonator().is_some()
        || account.status != "active"
        || !account.identity_active
        || account.recoverable()
    {
        return Ok(details);
    }
    let next = if account.company_sign_in_pending {
        "Ask them to sign in with company sign-in once to set up recovery email"
    } else {
        "Invite them at a different email"
    };
    let note = Alert {
        kind: StatusKind::Info,
        id: "user-recovery-unavailable",
        class: "",
        body: Html::text(&format!(
            "Recovery email is unavailable. {next}, or ask the server owner to recover sign-in {sign_in}."
        )),
    };
    let mut noted = render(&note)?;
    noted.push(&details);
    Ok(noted)
}
