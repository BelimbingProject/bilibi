//! What to do when an account cannot be sent a recovery email, or a request is refused.
use super::render;
use crate::Account;
use crate::AccountError;
use bilibi_agent_api::Error as ContractError;
use bilibi_database::{Error, Result};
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

/// Why a refused recovery request was refused and what to do next, from what
/// the reader already sees: the account's name and their own access. It never
/// states what the account holds, so the same words serve every reader.
pub(super) fn refusal(name: &str, error: &ContractError) -> String {
    let cause = match error {
        ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
            return bilibi_ui::forbidden("send recovery emails");
        }
        ContractError::Backend(Error::Refused(reason))
            if *reason == AccountError::Outranked.to_string() =>
        {
            "Your access does not cover this account. Ask an owner of this workspace to send it."
        }
        ContractError::Backend(Error::Refused(reason))
            if *reason == AccountError::Impersonating.to_string() =>
        {
            "You are viewing as someone else. Stop viewing as them, then try again."
        }
        ContractError::InvalidInput(_)
        | ContractError::Backend(Error::Invalid | Error::NotFound | Error::Conflict) => {
            "Their account cannot receive one right now. Reload the page to see its current state."
        }
        _ => "Try again in a moment. If it keeps failing, ask your administrator.",
    };
    format!("Recovery email was not sent to {name}. {cause}")
}
