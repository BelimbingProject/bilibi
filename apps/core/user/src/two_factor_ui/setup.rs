//! Compact gate-ready 2FA enrollment cards (`/settings/two-factor/setup` and
//! `/portal/account/two-factor/setup`) floated inside `StepUpGate`.
use super::{canonical, fragment, return_to, ConfirmOutcome, Enrollment};
use crate::UserService;
use askama::Template;
use bilibi_database::{Db, Error};
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Button, ButtonVariant, Html, StatusKind,
};
use std::{collections::HashMap, sync::Arc};

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum SetupEvent {
    Start {
        #[serde(rename = "two_factor[password]", default)]
        password: String,
    },
    Confirm {
        #[serde(rename = "two_factor[code]", default)]
        code: String,
    },
    Cancel {},
    ClearFlash {
        #[serde(rename = "key")]
        _key: String,
    },
}

#[derive(Template)]
#[template(path = "two_factor_setup.html")]
struct SetupView<'a> {
    heading: &'static str,
    intro: &'static str,
    portal: bool,
    impersonating: bool,
    stage: &'static str,
    notice: &'a str,
    password: Html,
    qr: Html,
    key: &'a str,
    issuer: &'a str,
    account: &'a str,
    code: Html,
    continue_action: Html,
}

/// Compact gate-ready enrollment card (`/settings/two-factor/setup`).
pub struct SetupPrompt {
    enrollment: Enrollment,
    enabled: bool,
    impersonating: bool,
    continue_href: String,
}

impl SetupPrompt {
    pub async fn new(
        db: &Db,
        users: Arc<UserService>,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<Self, Error> {
        let portal = scope.actor().kind() == bilibi_tenancy::AccountKind::Customer;
        Self::build(db, users, scope, query, portal).await
    }

    async fn build(
        db: &Db,
        users: Arc<UserService>,
        scope: &Scope,
        query: &HashMap<String, String>,
        portal: bool,
    ) -> Result<Self, Error> {
        if query
            .get("method")
            .is_some_and(|id| id != crate::two_factor::METHOD.id)
        {
            return Err(Error::Invalid);
        }
        let return_to =
            return_to(query).filter(|path| !portal || crate::portal_return_path(path).is_some());
        let enabled = users.two_factor_status(db, scope).await?.enabled;
        let continue_href = Self::continue_destination(&users, scope, &return_to, portal).await;
        Ok(Self {
            enrollment: Enrollment::new(users, scope, return_to, portal),
            enabled,
            impersonating: scope.impersonator().is_some(),
            continue_href,
        })
    }

    async fn continue_destination(
        users: &UserService,
        scope: &Scope,
        return_to: &Option<String>,
        portal: bool,
    ) -> String {
        match return_to.as_deref() {
            Some(back) => users
                .step_up_destination(scope, back)
                .await
                .unwrap_or_else(|_| back.to_owned()),
            None if portal => crate::two_factor::PORTAL_SETTINGS_PATH.to_owned(),
            None => crate::two_factor::SETTINGS_PATH.to_owned(),
        }
    }

    async fn reload(&mut self, db: &Db, scope: &Scope) -> Result<(), Error> {
        self.enabled = self
            .enrollment
            .users
            .two_factor_status(db, scope)
            .await?
            .enabled;
        self.enrollment.reset();
        self.continue_href = Self::continue_destination(
            &self.enrollment.users,
            scope,
            &self.enrollment.return_to,
            self.enrollment.portal,
        )
        .await;
        Ok(())
    }

    fn default_destination(&self) -> String {
        self.enrollment.return_to.clone().unwrap_or_else(|| {
            if self.enrollment.portal {
                "/portal"
            } else {
                "/"
            }
            .into()
        })
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        event: SetupEvent,
    ) -> Result<Option<String>, Error> {
        match event {
            SetupEvent::Start { password } => {
                if self.enabled {
                    return Ok(Some(self.continue_href.clone()));
                }
                if self.enrollment.start(db, scope, &password).await? {
                    self.reload(db, scope).await?;
                }
            }
            SetupEvent::Confirm { code } => {
                match self.enrollment.confirm(db, scope, &code).await? {
                    ConfirmOutcome::Incomplete => {}
                    ConfirmOutcome::Enabled => {
                        self.enabled = true;
                        return Ok(Some(self.default_destination()));
                    }
                    ConfirmOutcome::AlreadyEnabled => {
                        self.reload(db, scope).await?;
                    }
                }
            }
            SetupEvent::Cancel {} => self.reload(db, scope).await?,
            SetupEvent::ClearFlash { .. } => {}
        }
        Ok(None)
    }

    fn render(&self) -> Result<String, Error> {
        let stage = if self.enabled {
            "on"
        } else {
            self.enrollment.stage_name()
        };
        let pending = self.enrollment.pending();
        let intro = if self.enabled {
            "Confirm access to continue where you left off."
        } else {
            "This action needs a 6-digit code from an authenticator app. Set one up now; you'll come back here."
        };
        let continue_action = if self.enabled {
            fragment(Html::render(&Button {
                id: "two-factor-continue",
                href: &self.continue_href,
                variant: ButtonVariant::Primary,
                class: "w-full",
                body: Html::text("Continue"),
                ..Button::default()
            }))?
        } else {
            Html::EMPTY
        };
        SetupView {
            heading: "Set up 2FA to continue",
            intro,
            portal: self.enrollment.portal,
            impersonating: self.impersonating,
            stage,
            notice: &self.enrollment.notice,
            password: self.enrollment.password_field()?,
            qr: pending.map(|e| e.qr.clone()).unwrap_or_default(),
            key: pending.map_or("", |e| e.key.as_str()),
            issuer: pending.map_or("", |e| e.issuer.as_str()),
            account: pending.map_or("", |e| e.account.as_str()),
            code: self.enrollment.code_field()?,
            continue_action,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for SetupPrompt {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            let mut enrolled_now = false;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    let event = serde_json::from_value::<SetupEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?;
                    let was_enabled = self.enabled;
                    redirect = self.handle(request.db, request.scope, event).await?;
                    enrolled_now = !was_enabled && self.enabled && redirect.is_some();
                }
            }
            let flash = enrolled_now.then(|| (StatusKind::Success, "2FA is on.".to_owned()));
            Ok(LiveBody {
                html: self.render()?,
                query: canonical(&self.enrollment.return_to),
                rows: 1,
                redirect,
                flash,
                ..LiveBody::default()
            })
        })
    }
}

/// A customer's compact enrollment card on the portal
/// (`/portal/account/two-factor/setup`), floated inside `StepUpGate` when a
/// protected portal page or action needs 2FA and none is set up yet.
pub struct PortalSetupPrompt(SetupPrompt);
impl PortalSetupPrompt {
    /// `title` is the portal's title, the authenticator entry's name.
    pub async fn new(
        db: &Db,
        users: Arc<UserService>,
        portal: &bilibi_tenancy::PortalScope,
        title: &str,
        query: &HashMap<String, String>,
    ) -> Result<Self, Error> {
        let mut prompt = SetupPrompt::build(db, users, portal.scope(), query, true).await?;
        prompt.enrollment.entry_name = Some(title.to_owned());
        Ok(Self(prompt))
    }
}

impl LiveState<bilibi_tenancy::PortalScope, Error> for PortalSetupPrompt {
    fn update<'a>(
        &'a mut self,
        request: LiveRequest<'a, bilibi_tenancy::PortalScope>,
    ) -> LiveFuture<'a, Error> {
        let LiveRequest {
            scope,
            credential,
            input,
            db,
        } = request;
        self.0.update(LiveRequest {
            db,
            scope: scope.scope(),
            credential,
            input,
        })
    }
}
