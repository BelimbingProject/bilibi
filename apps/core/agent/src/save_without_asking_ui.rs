//! Shared UI helpers for the per-connection "Save without asking me" setting
//! on `/settings/ai-connections` and the status-bar AI panel (`#app-ai`).
//!
//! Both surfaces render the same modal dialog (duration choice + fresh 2FA
//! code) and the same active-state badge, using distinct DOM ID prefixes so
//! both can coexist on `/settings/ai-connections` without duplicate IDs.
use crate::{web::Pages, OAuthError};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Alert, Button, ButtonVariant, Choice, Html, ProofInput, ProofMethod, RadioGroup, StatusKind,
    StepUp,
};
use std::time::{Duration, SystemTime};

pub(crate) const DURATION_1H: &str = "1h";
pub(crate) const DURATION_TODAY: &str = "today";
pub(crate) const DURATION_UNTIL_OFF: &str = "until_off";
const RETURN_PATH: &str = "/settings/ai-connections";

/// State for an open "Turn on Save without asking me" confirmation dialog.
#[derive(Clone, Debug)]
pub(crate) struct PendingAutoSave {
    pub id: i64,
    pub app: String,
    pub duration: String,
    pub error: Option<String>,
}

impl PendingAutoSave {
    pub(crate) fn open(id: i64, app: String) -> Self {
        Self {
            id,
            app,
            duration: DURATION_1H.to_owned(),
            error: None,
        }
    }
}

pub(crate) enum ConfirmOutcome {
    /// Turned on and committed.
    Saved,
    /// Refused with a validation or 2FA message; dialog stays open with error.
    Retry,
    /// Connection was revoked or vanished before save; close dialog.
    Gone,
}

#[derive(Template)]
#[template(path = "save_without_asking_modal.html")]
struct ModalView<'a> {
    id: &'a str,
    form_id: &'a str,
    title: String,
    description: &'static str,
    error: Html,
    duration: Html,
    step_up: StepUp,
}

/// Renders the shared 2FA + duration modal for turning on "Save without asking me".
pub(crate) async fn render_modal(
    pages: &Pages,
    db: &Db,
    scope: &Scope,
    prefix: &str,
    pending: &PendingAutoSave,
) -> Result<Html> {
    let methods: Vec<ProofMethod> = pages
        .access
        .connection_enrolled_methods(db, scope, pending.id)
        .await?
        .into_iter()
        .map(|m| ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
        .collect();
    let code_id = format!("{prefix}-code");
    let code = Html::render(&ProofInput::new(&code_id, "code", methods.clone()))
        .map_err(|_| Error::Internal)?;
    let error = match &pending.error {
        Some(message) => Html::render(&Alert {
            kind: StatusKind::Error,
            id: &format!("{prefix}-error"),
            body: Html::text(message),
            ..Alert::default()
        })
        .map_err(|_| Error::Internal)?,
        None => Html::EMPTY,
    };
    let mut group = RadioGroup::new(
        format!("{prefix}-duration"),
        "duration",
        vec![
            Choice::new("For 1 hour", DURATION_1H),
            Choice::new("Until end of today", DURATION_TODAY),
            Choice::new("Until I turn it off", DURATION_UNTIL_OFF),
        ],
    );
    group.label = "How long".into();
    group.value = pending.duration.clone();
    let duration = Html::render(&group).map_err(|_| Error::Internal)?;
    let cancel_id = format!("{prefix}-cancel");
    let cancel = Html::render(&Button {
        id: &cancel_id,
        button_type: "button",
        event: "cancel_auto_save",
        body: Html::text("Cancel"),
        ..Button::default()
    })
    .map_err(|_| Error::Internal)?;
    let confirm_id = format!("{prefix}-confirm");
    let confirm = Html::render(&Button {
        id: &confirm_id,
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Checking…",
        body: Html::text("Turn on"),
        ..Button::default()
    })
    .map_err(|_| Error::Internal)?;
    let mut step_up = StepUp::new(!methods.is_empty(), RETURN_PATH);
    step_up.code = code;
    step_up.actions = confirm;
    step_up.secondary_actions = cancel;
    let id = format!("{prefix}-dialog");
    let form_id = format!("{prefix}-form");
    Html::render(&ModalView {
        id: &id,
        form_id: &form_id,
        title: format!("Allow {} to save without asking?", pending.app),
        description: "While this is on, this AI connection can save changes right after its dry run without showing a review card first. Actions that require 2FA still ask for your code, and Audit marks every change Saved without review.",
        error,
        duration,
        step_up,
    })
    .map_err(|_| Error::Internal)
}

/// Validates duration + 2FA code and enables "Save without asking me" on `pending.id`.
pub(crate) async fn confirm(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    pending: &mut PendingAutoSave,
    duration: &str,
    code: &str,
) -> Result<ConfirmOutcome> {
    let duration = match duration {
        DURATION_1H | DURATION_TODAY | DURATION_UNTIL_OFF => duration,
        _ => DURATION_1H,
    };
    pending.duration = duration.to_owned();
    let until = match duration {
        DURATION_1H => Some(SystemTime::now() + Duration::from_secs(3600)),
        DURATION_TODAY => {
            let display = {
                let client = db.get().await?;
                pages.display(&**client, scope).await?
            };
            end_of_today(&display)
        }
        DURATION_UNTIL_OFF => None,
        _ => None,
    };
    let presenting = scope.clone().presenting_step_up(code);
    match pages
        .access
        .set_save_without_asking(db, &presenting, pending.id, true, until)
        .await
    {
        Ok(()) => Ok(ConfirmOutcome::Saved),
        Err(OAuthError::Other(Error::StepUpRequired {
            reason: "not_enrolled",
            operation,
        })) => Err(Error::StepUpRequired {
            reason: "not_enrolled",
            operation,
        }),
        Err(OAuthError::Other(Error::StepUpRequired { reason, .. })) => {
            pending.error = Some(step_up_message(reason).to_owned());
            Ok(ConfirmOutcome::Retry)
        }
        Err(OAuthError::InvalidRequest) => {
            pending.error = Some(
                "Switch this AI connection on first, then turn on Save without asking me."
                    .to_owned(),
            );
            Ok(ConfirmOutcome::Retry)
        }
        Err(OAuthError::TenantUnavailable) => {
            pending.error = Some(
                "The tenant this AI connection is working in is no longer available. Wait for it to return to your own tenant, then try again."
                    .to_owned(),
            );
            Ok(ConfirmOutcome::Retry)
        }
        Err(OAuthError::NotFound) => Ok(ConfirmOutcome::Gone),
        Err(OAuthError::Other(error)) => Err(error),
        Err(_) => Err(Error::Forbidden),
    }
}

/// Turns "Save without asking me" off immediately (no 2FA required).
pub(crate) async fn turn_off(pages: &Pages, db: &mut Db, scope: &Scope, id: i64) -> Result<bool> {
    match pages
        .access
        .set_save_without_asking(db, scope, id, false, None)
        .await
    {
        Ok(()) => Ok(true),
        Err(OAuthError::NotFound) => Ok(false),
        Err(OAuthError::Other(error)) => Err(error),
        Err(_) => Err(Error::Forbidden),
    }
}

fn end_of_today(display: &DisplayContext) -> Option<SystemTime> {
    let tz = jiff::tz::TimeZone::get(&display.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let now = jiff::Timestamp::now().to_zoned(tz.clone());
    let tomorrow = now.date().tomorrow().ok()?;
    let midnight = tomorrow.at(0, 0, 0, 0).to_zoned(tz).ok()?;
    Some(SystemTime::from(midnight.timestamp()))
}

fn step_up_message(reason: &str) -> &'static str {
    match reason {
        "invalid_code" => {
            "That code was not accepted. Enter the current code from your authenticator app."
        }
        "locked" => "Too many wrong codes. Wait a while, then try again with a fresh code.",
        "impersonating" => {
            "Save without asking me cannot be turned on while viewing as someone else."
        }
        "unavailable" => "No authenticator is set up on this server.",
        _ => "Enter the current 6-digit code from your authenticator app.",
    }
}
