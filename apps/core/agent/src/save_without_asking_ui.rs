//! Shared Permissions dialog for the AI Connect page and status-bar panel.
use crate::{web::Pages, OAuthError};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_system::Instance;
use bilibi_tenancy::{AgentPermission, Scope};
use bilibi_ui::{Alert, Button, ButtonVariant, Choice, Html, RadioGroup, StatusKind};

#[derive(Clone, Debug)]
pub(crate) struct PendingPermission {
    pub id: i64,
    pub app: String,
    pub level: String,
    pub current: AgentPermission,
    pub error: Option<String>,
    pub working_available: bool,
    pub enabled: bool,
}
impl PendingPermission {
    pub(crate) fn open(
        id: i64,
        app: String,
        current: AgentPermission,
        working_available: bool,
        enabled: bool,
    ) -> Self {
        Self {
            id,
            app,
            level: current.code().to_owned(),
            current,
            error: None,
            working_available,
            enabled,
        }
    }
}

pub(crate) const UNAVAILABLE: &str = "AI cannot act in this tenant now. If access returns before the connection resets, the stored permission applies again unless you lower it.";

pub(crate) enum ConfirmOutcome {
    Applied,
    Confirm(String),
    Retry,
    Gone,
}

pub(crate) fn consequence(level: AgentPermission) -> &'static str {
    match level {
        AgentPermission::Review => "AI prepares each change for you to review before saving.",
        AgentPermission::SkipReview => "AI saves changes directly. Separate AI Connect 2FA prompts still apply.",
        AgentPermission::Full => "AI saves changes directly and does not add AI Connect 2FA prompts. Actions that require 2FA in Bilibi still require it through AI.",
    }
}

#[derive(Template)]
#[template(path = "save_without_asking_modal.html")]
struct ModalView<'a> {
    id: &'a str,
    form_id: &'a str,
    title: String,
    description: &'static str,
    error: Html,
    choices: Html,
    actions: Html,
}

pub(crate) fn render_modal(prefix: &str, pending: &PendingPermission) -> Result<Html> {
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
        format!("{prefix}-permission"),
        "level",
        [
            AgentPermission::Review,
            AgentPermission::SkipReview,
            AgentPermission::Full,
        ]
        .into_iter()
        .filter(|level| (pending.enabled && pending.working_available) || *level <= pending.current)
        .map(|level| Choice::new(level.label(), level.code()).detail(consequence(level)))
        .collect(),
    );
    group.label = "Permissions".into();
    group.value = pending.level.clone();
    let choices = Html::render(&group).map_err(|_| Error::Internal)?;
    let mut actions = Html::render(&Button {
        id: &format!("{prefix}-confirm"),
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Continue"),
        ..Button::default()
    })
    .map_err(|_| Error::Internal)?;
    actions.push(
        &Html::render(&Button {
            id: &format!("{prefix}-cancel"),
            button_type: "button",
            event: "cancel_permission",
            body: Html::text("Cancel"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?,
    );
    let id = format!("{prefix}-dialog");
    let form_id = format!("{prefix}-form");
    Html::render(&ModalView {
        id: &id,
        form_id: &form_id,
        title: format!("Permissions for {}", pending.app),
        description: if !pending.enabled { "AI cannot act while this connection is off. You can lower the stored permission now; switch the connection on before raising it." } else if !pending.working_available { UNAVAILABLE } else { "Raising the level opens a Bilibi page where you confirm once with 2FA. Lowering the level needs no 2FA. Actions that always need 2FA still ask for it." },
        error,
        choices,
        actions,
    }).map_err(|_| Error::Internal)
}

pub(crate) async fn confirm(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    pending: &mut PendingPermission,
    level: &str,
) -> Result<ConfirmOutcome> {
    let requested = match crate::permission_from_code(level) {
        Ok(level) => level,
        Err(_) => {
            pending.error = Some("Choose a permission level.".to_owned());
            return Ok(ConfirmOutcome::Retry);
        }
    };
    pending.level = requested.code().to_owned();
    match pages
        .access
        .change_permission(db, scope, pending.id, requested)
        .await
    {
        Ok(None) => Ok(ConfirmOutcome::Applied),
        Ok(Some(created)) => {
            let instance = {
                let client = db.get().await?;
                Instance::resolve(&pages.settings, &**client).await?
            };
            Ok(ConfirmOutcome::Confirm(format!(
                "{}/ai/confirm/{}",
                instance.origin.trim_end_matches('/'),
                created.id
            )))
        }
        Err(OAuthError::InvalidRequest) => {
            pending.error = Some("Switch this AI connection on first, then try again.".to_owned());
            Ok(ConfirmOutcome::Retry)
        }
        Err(OAuthError::NotFound) => Ok(ConfirmOutcome::Gone),
        Err(OAuthError::Other(error)) => Err(error),
        Err(_) => Err(Error::Forbidden),
    }
}
