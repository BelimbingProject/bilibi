//! The authenticator pages over `crate::two_factor`:
//! - `/settings/two-factor` (setup and management, inside the settings shell),
//! - `/settings/two-factor/setup` (compact enrollment card for `StepUpGate`),
//! - `/settings/two-factor/confirm` (the step-up prompt).
//!
//! All are live: the setup key and QR code exist only in the socket's state
//! after the request that produced them and are dropped with it, so a reload
//! never shows them again. Typed values are never echoed back. A customer has
//! the matching pages on the portal ([`PortalTwoFactor`], [`PortalSetupPrompt`],
//! [`PortalConfirm`]), mounted by Core Portal.
mod setup;
pub use setup::{PortalSetupPrompt, SetupPrompt};

use crate::{
    two_factor::{Enrollment as PendingEnrollment, TwoFactorError, TwoFactorStatus},
    UserService,
};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Attrs, Button, ButtonVariant, CodeInput, FlashGroup, FlashMap, Header, Html, SecretInput,
    StatusKind,
};
use std::{collections::HashMap, sync::Arc};

/// Field errors are sentences that say what to do, in the words the
/// password page and every step-up prompt already use.
const BLANK_PASSWORD: &str = "Current password can't be blank.";
const BLANK_CODE: &str = "Enter the current code from your authenticator app.";
const INCORRECT_PASSWORD: &str = "Current password is incorrect.";
const INVALID_CODE: &str =
    "That code was not accepted. Enter the current code from your authenticator app.";

/// A failure that is the page's to show, as the sentence its field shows;
/// anything else ends the page as every other owner's infrastructure
/// failure does.
fn field_error(error: TwoFactorError) -> Result<String, Error> {
    match error {
        TwoFactorError::Other(error) => Err(error),
        TwoFactorError::IncorrectPassword => Ok(INCORRECT_PASSWORD.into()),
        TwoFactorError::InvalidCode => Ok(INVALID_CODE.into()),
        refusal => Ok(refusal.to_string()),
    }
}

fn fragment(rendered: askama::Result<Html>) -> Result<Html, Error> {
    rendered.map_err(|_| Error::Internal)
}

fn code_field(id: &str, errors: &[String]) -> Result<Html, Error> {
    fragment(Html::render(
        &CodeInput::new(id, "two_factor[code]", "Authentication code", 6)
            .numeric()
            .errors(errors.to_vec()),
    ))
}

fn confirm_code_field(id: &str, errors: &[String]) -> Result<Html, Error> {
    fragment(Html::render(
        &CodeInput::new(id, "two_factor[code]", "Authentication code", 6)
            .numeric()
            .hidden_label()
            .without_hint()
            .errors(errors.to_vec()),
    ))
}

/// The browser's return address from the query, kept only when it is a
/// local path ([`crate::safe_return`]).
fn return_to(query: &HashMap<String, String>) -> Option<String> {
    query
        .get("return")
        .and_then(|path| crate::safe_return(path))
}

/// The canonical query: the return address the page was opened with, so
/// the live transport keeps it in the address bar and a reload still knows
/// where to go back to.
fn canonical(return_to: &Option<String>) -> HashMap<String, String> {
    let mut query: HashMap<String, String> = return_to
        .iter()
        .map(|path| ("return".to_owned(), path.clone()))
        .collect();
    query.insert("method".into(), crate::two_factor::METHOD.id.into());
    query
}

enum EnrollmentStage {
    Off,
    Setup(PendingEnrollment),
}

enum ConfirmOutcome {
    Incomplete,
    Enabled,
    AlreadyEnabled,
}

/// Shared Off -> Setup state machine driven by both [`TwoFactorPage`] and [`SetupPrompt`].
struct Enrollment {
    users: Arc<UserService>,
    stage: EnrollmentStage,
    return_to: Option<String>,
    errors: Vec<String>,
    notice: String,
    portal: bool,
    /// The authenticator entry name a customer's portal gives its keys
    /// (the portal's title); `None` keeps the staff host.
    entry_name: Option<String>,
}

impl Enrollment {
    fn new(
        users: Arc<UserService>,
        scope: &Scope,
        return_to: Option<String>,
        portal: bool,
    ) -> Self {
        Self {
            users,
            stage: EnrollmentStage::Off,
            return_to,
            errors: Vec::new(),
            notice: if scope.impersonator().is_some() {
                TwoFactorError::Impersonating.to_string()
            } else {
                String::new()
            },
            portal,
            entry_name: None,
        }
    }

    /// A new key as this page shows it: under the portal's name on the
    /// portal, the staff host otherwise.
    fn named(&self, pending: PendingEnrollment) -> Result<PendingEnrollment, Error> {
        match &self.entry_name {
            Some(name) => pending.named(name),
            None => Ok(pending),
        }
    }

    fn reset(&mut self) {
        self.stage = EnrollmentStage::Off;
        self.errors.clear();
    }

    fn pending(&self) -> Option<&PendingEnrollment> {
        match &self.stage {
            EnrollmentStage::Off => None,
            EnrollmentStage::Setup(pending) => Some(pending),
        }
    }

    fn stage_name(&self) -> &'static str {
        match &self.stage {
            EnrollmentStage::Off => "off",
            EnrollmentStage::Setup(_) => "setup",
        }
    }

    /// Starts enrollment after verifying the password. Returns `Ok(true)` when
    /// another session already enabled 2FA concurrently.
    async fn start(&mut self, db: &mut Db, scope: &Scope, password: &str) -> Result<bool, Error> {
        self.errors.clear();
        if password.is_empty() {
            self.errors.push(BLANK_PASSWORD.into());
            return Ok(false);
        }
        match self.users.begin_two_factor(db, scope, password).await {
            Ok(pending) => {
                self.notice.clear();
                self.stage = EnrollmentStage::Setup(self.named(pending)?);
                Ok(false)
            }
            Err(TwoFactorError::AlreadyEnabled) => {
                self.stage = EnrollmentStage::Off;
                Ok(true)
            }
            Err(error) => {
                self.errors.push(field_error(error)?);
                Ok(false)
            }
        }
    }

    async fn confirm(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        code: &str,
    ) -> Result<ConfirmOutcome, Error> {
        if !matches!(self.stage, EnrollmentStage::Setup(_)) {
            return Err(Error::Invalid);
        }
        self.errors.clear();
        if code.trim().is_empty() {
            self.errors.push(BLANK_CODE.into());
            return Ok(ConfirmOutcome::Incomplete);
        }
        match self.users.confirm_two_factor(db, scope, code).await {
            Ok(()) => {
                self.stage = EnrollmentStage::Off;
                Ok(ConfirmOutcome::Enabled)
            }
            Err(TwoFactorError::AlreadyEnabled) => {
                self.stage = EnrollmentStage::Off;
                Ok(ConfirmOutcome::AlreadyEnabled)
            }
            Err(TwoFactorError::NoPendingEnrollment) => {
                self.stage = EnrollmentStage::Off;
                self.notice = TwoFactorError::NoPendingEnrollment.to_string();
                Ok(ConfirmOutcome::Incomplete)
            }
            Err(error) => {
                self.errors.push(field_error(error)?);
                Ok(ConfirmOutcome::Incomplete)
            }
        }
    }

    fn password_field(&self) -> Result<Html, Error> {
        fragment(Html::render(
            &SecretInput::in_form("two_factor", "password", "password")
                .label(if self.portal {
                    "Confirm your password"
                } else {
                    "Current password"
                })
                .errors(if matches!(self.stage, EnrollmentStage::Off) {
                    self.errors.clone()
                } else {
                    Vec::new()
                })
                .attrs(Attrs {
                    autocomplete: Some("current-password".into()),
                    ..Attrs::default()
                }),
        ))
    }

    fn code_field(&self) -> Result<Html, Error> {
        code_field(
            "two_factor_code",
            &if matches!(self.stage, EnrollmentStage::Setup(_)) {
                self.errors.clone()
            } else {
                Vec::new()
            },
        )
    }
}

/// `/settings/two-factor`.
pub struct TwoFactorPage {
    enrollment: Enrollment,
    status: TwoFactorStatus,
    moving: Option<PendingEnrollment>,
    move_errors: Vec<String>,
    recovery_hint: String,
    success: &'static str,
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum TwoFactorEvent {
    Start {
        #[serde(rename = "two_factor[password]", default)]
        password: String,
    },
    Confirm {
        #[serde(rename = "two_factor[code]", default)]
        code: String,
    },
    Cancel {},
    /// A current code from the old phone, to get a QR code for the new one.
    Move {
        #[serde(rename = "two_factor[code]", default)]
        code: String,
    },
    /// The flash's Dismiss; the message is gone after any intent anyway.
    ClearFlash {
        #[serde(rename = "key")]
        _key: String,
    },
}

#[derive(Template)]
#[template(path = "two_factor.html")]
struct TwoFactorView<'a> {
    flash: Html,
    header: Html,
    current: bilibi_ui::SettingsTab,
    portal: bool,
    heading: &'static str,
    description: Html,
    stage: &'static str,
    notice: &'a str,
    recovery_hint: &'a str,
    password: Html,
    qr: Html,
    key: &'a str,
    issuer: &'a str,
    account: &'a str,
    code: Html,
    move_code: Html,
    /// A refused move keeps its card open, so the error is never hidden.
    move_open: bool,
}

impl TwoFactorPage {
    pub async fn new(
        db: &Db,
        users: Arc<UserService>,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<Self, Error> {
        let status = users.two_factor_status(db, scope).await?;
        Ok(Self {
            enrollment: Enrollment::new(users, scope, return_to(query), false),
            status,
            moving: None,
            move_errors: Vec::new(),
            recovery_hint: "2FA stays on once set up. Lost your phone? Your company administrator or the server owner can reset it.".to_owned(),
            success: "",
        })
    }

    async fn reload(&mut self, db: &Db, scope: &Scope) -> Result<(), Error> {
        self.status = self.enrollment.users.two_factor_status(db, scope).await?;
        self.enrollment.reset();
        self.moving = None;
        self.move_errors.clear();
        Ok(())
    }

    /// Runs one intent; returns a redirect when the page hands the browser
    /// back to where the step-up guard found it.
    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        event: TwoFactorEvent,
    ) -> Result<Option<String>, Error> {
        self.move_errors.clear();
        self.success = "";
        match event {
            TwoFactorEvent::Start { password } => {
                if self.status.enabled {
                    self.enrollment
                        .errors
                        .push(TwoFactorError::AlreadyEnabled.to_string());
                    return Ok(None);
                }
                if self.enrollment.start(db, scope, &password).await? {
                    self.reload(db, scope).await?;
                    self.enrollment.notice = TwoFactorError::AlreadyEnabled.to_string();
                }
            }
            TwoFactorEvent::Confirm { code } if self.moving.is_some() => {
                if code.trim().is_empty() {
                    self.move_errors.push(BLANK_CODE.into());
                    return Ok(None);
                }
                let Some(to) = &self.moving else {
                    return Err(Error::Invalid);
                };
                match self
                    .enrollment
                    .users
                    .confirm_move(db, scope, to, &code)
                    .await
                {
                    Ok(()) => {
                        self.reload(db, scope).await?;
                        self.success = if self.enrollment.portal {
                            "Your new phone is set up. The old phone no longer works."
                        } else {
                            "Your new phone is set up. You can no longer use the old phone."
                        };
                    }
                    Err(TwoFactorError::NotEnabled) => {
                        self.reload(db, scope).await?;
                        self.enrollment.notice = TwoFactorError::NotEnabled.to_string();
                    }
                    Err(error) => self.move_errors.push(field_error(error)?),
                }
            }
            TwoFactorEvent::Confirm { code } => {
                match self.enrollment.confirm(db, scope, &code).await? {
                    ConfirmOutcome::Incomplete => {}
                    ConfirmOutcome::Enabled => {
                        self.reload(db, scope).await?;
                        self.success = "2FA is on.";
                        if self.enrollment.return_to.is_some() {
                            return Ok(self.enrollment.return_to.clone());
                        }
                    }
                    ConfirmOutcome::AlreadyEnabled => {
                        self.reload(db, scope).await?;
                        self.enrollment.notice = TwoFactorError::AlreadyEnabled.to_string();
                    }
                }
            }
            TwoFactorEvent::Cancel {} => self.reload(db, scope).await?,
            TwoFactorEvent::Move { code } if code.trim().is_empty() => {
                self.move_errors.push(BLANK_CODE.into());
            }
            TwoFactorEvent::Move { code } => {
                if !self.status.enabled || self.moving.is_some() {
                    return Err(Error::Invalid);
                }
                match self.enrollment.users.begin_move(db, scope, &code).await {
                    Ok(enrollment) => self.moving = Some(self.enrollment.named(enrollment)?),
                    Err(error) => self.move_errors.push(field_error(error)?),
                }
            }
            TwoFactorEvent::ClearFlash { .. } => {}
        }
        Ok(None)
    }

    fn render(&self) -> Result<String, Error> {
        let portal = self.enrollment.portal;
        let (stage, pending) = if let Some(moving) = &self.moving {
            ("move", Some(moving))
        } else if self.status.enabled {
            ("on", None)
        } else {
            (self.enrollment.stage_name(), self.enrollment.pending())
        };
        let (heading, first) = match (stage, portal) {
            ("off" | "setup", true) => (
                "Set up your authenticator app",
                "Link an authenticator app, such as Google Authenticator or Microsoft Authenticator. Some actions require its 6-digit code.",
            ),
            ("off" | "setup", false) => (
                "Set up an authenticator app",
                "Connect an app such as Google Authenticator or Microsoft Authenticator. Some actions require a 6-digit code from the authenticator app.",
            ),
            ("move", true) => (
                "Move to a new phone",
                "Link the authenticator app on your new phone. Once its first code is confirmed, the old phone stops working.",
            ),
            ("move", false) => (
                "Move to a new phone",
                "Connect the app on your new phone. Once you confirm the first code from that app, you can no longer use the old phone.",
            ),
            (_, true) => (
                "Authenticator app",
                "Your authenticator app is set up. Some actions require its 6-digit code.",
            ),
            (_, false) => (
                "Authenticator app",
                "Your app is set up. Some actions require a 6-digit code from the authenticator app.",
            ),
        };
        let code = if self.moving.is_some() {
            code_field("two_factor_code", &self.move_errors)?
        } else {
            self.enrollment.code_field()?
        };
        let move_code = code_field(
            "two_factor_move_code",
            &if stage == "on" {
                self.move_errors.clone()
            } else {
                Vec::new()
            },
        )?;
        let view = TwoFactorView {
            flash: fragment(Html::render(&FlashGroup {
                id: "flash-group",
                flash: FlashMap {
                    success: self.success,
                    ..FlashMap::default()
                },
            }))?,
            header: fragment(Html::render(&Header {
                title: Html::text(if portal {
                    "Authenticator app"
                } else {
                    "My settings"
                }),
                subtitle: "",
                title_actions: Html::EMPTY,
                actions: Html::EMPTY,
            }))?,
            current: bilibi_ui::SettingsTab::TwoFactor,
            portal,
            heading,
            description: Html::text(first),
            stage,
            notice: &self.enrollment.notice,
            recovery_hint: &self.recovery_hint,
            password: self.enrollment.password_field()?,
            qr: pending.map(|e| e.qr.clone()).unwrap_or_default(),
            key: pending.map_or("", |e| e.key.as_str()),
            issuer: pending.map_or("", |e| e.issuer.as_str()),
            account: pending.map_or("", |e| e.account.as_str()),
            code,
            move_code,
            move_open: stage == "on" && !self.move_errors.is_empty(),
        };
        view.render().map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for TwoFactorPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    let event = serde_json::from_value::<TwoFactorEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?;
                    redirect = self.handle(request.db, request.scope, event).await?;
                }
            }
            let flash = redirect.as_ref().and_then(|_| {
                if self.success.is_empty() {
                    None
                } else {
                    Some((StatusKind::Success, self.success.to_owned()))
                }
            });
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

/// `/settings/two-factor/confirm`.
pub struct ConfirmPage {
    users: Arc<UserService>,
    enabled: bool,
    impersonating: bool,
    setup_href: String,
    return_to: Option<String>,
    errors: Vec<String>,
    /// Drawn for a customer on the portal: plain words and back to the portal.
    portal: bool,
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum ConfirmEvent {
    Verify {
        #[serde(rename = "two_factor[code]", default)]
        code: String,
    },
}

#[derive(Template)]
#[template(path = "confirm_access.html")]
struct ConfirmView {
    header: Html,
    step_up: Html,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::header(subtitle=subtitle, title_actions=bilibi_ui::Html::EMPTY, actions=bilibi_ui::Html::EMPTY, pin=false) %}{{ title }}{% endcall %}"#,
    ext = "html"
)]
struct ConfirmHeader<'a> {
    title: &'a str,
    subtitle: &'a str,
}

impl ConfirmPage {
    pub async fn new(
        db: &Db,
        users: Arc<UserService>,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<Self, Error> {
        let portal = scope.actor().kind() == bilibi_tenancy::AccountKind::Customer;
        let return_to =
            return_to(query).filter(|path| !portal || crate::portal_return_path(path).is_some());
        let enabled = users.two_factor_status(db, scope).await?.enabled;
        let impersonating = scope.impersonator().is_some();
        let setup_href = if enabled || impersonating {
            String::new()
        } else {
            users
                .step_up
                .prompt(scope, return_to.as_deref().unwrap_or_default())
                .await
                .unwrap_or_default()
        };
        Ok(Self {
            users,
            enabled,
            impersonating,
            setup_href,
            return_to,
            errors: Vec::new(),
            portal,
        })
    }

    fn step(&self) -> Result<Html, Error> {
        let mut step = bilibi_ui::StepUp::new(self.enabled, &self.setup_href)
            .impersonating(self.impersonating);
        step.reason = "to continue.".into();
        step.code = confirm_code_field("two_factor_code", &self.errors)?;
        step.actions = fragment(Html::render(&Button {
            id: "confirm-access-verify",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Verifying…",
            body: Html::text("Verify"),
            ..Button::default()
        }))?;
        fragment(Html::render(&step))
    }

    fn render(&self) -> Result<String, Error> {
        ConfirmView {
            header: fragment(Html::render(&ConfirmHeader {
                title: if self.portal {
                    "Confirm it is you"
                } else {
                    "Security check"
                },
                subtitle: if self.enabled && !self.impersonating {
                    "Enter the 6-digit code from your authenticator app."
                } else {
                    ""
                },
            }))?,
            step_up: self.step()?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for ConfirmPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    let event = serde_json::from_value::<ConfirmEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?;
                    self.errors.clear();
                    match event {
                        ConfirmEvent::Verify { code } => {
                            if code.trim().is_empty() {
                                self.errors.push(BLANK_CODE.into());
                            } else {
                                match self.users.step_up(request.db, request.scope, &code).await {
                                    Ok(()) => {
                                        return Ok(LiveBody {
                                            html: self.render()?,
                                            rows: 1,
                                            redirect: Some(self.return_to.clone().unwrap_or_else(
                                                || if self.portal { "/portal" } else { "/" }.into(),
                                            )),
                                            flash: Some((
                                                StatusKind::Success,
                                                "Access confirmed.".into(),
                                            )),
                                            ..LiveBody::default()
                                        });
                                    }
                                    Err(TwoFactorError::NotEnabled) => {
                                        self.enabled = false;
                                        if !self.impersonating {
                                            self.setup_href = self
                                                .users
                                                .step_up
                                                .prompt(
                                                    request.scope,
                                                    self.return_to.as_deref().unwrap_or_default(),
                                                )
                                                .await
                                                .unwrap_or_default();
                                        }
                                    }
                                    Err(error) => self.errors.push(field_error(error)?),
                                }
                            }
                        }
                    }
                }
            }
            Ok(LiveBody {
                html: self.render()?,
                query: canonical(&self.return_to),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}

/// A customer's authenticator page on the portal (`/portal/account/two-factor`):
/// the staff page's stages and commands over the customer's own sealed scope,
/// drawn without the settings shell. Enrolling is what lets a tenant that asks
/// for a second sign-in step admit the customer.
pub struct PortalTwoFactor(TwoFactorPage);
impl PortalTwoFactor {
    /// `query` carries the portal address a step-up sent the customer from
    /// (`return`); a finished setup goes back there. `title` is the portal's
    /// title, as its top bar shows it: the authenticator entry's name.
    pub async fn new(
        db: &Db,
        users: Arc<UserService>,
        portal: &bilibi_tenancy::PortalScope,
        title: &str,
        query: &HashMap<String, String>,
    ) -> Result<Self, Error> {
        let mut page = TwoFactorPage::new(db, users, portal.scope(), query).await?;
        page.enrollment.return_to = page
            .enrollment
            .return_to
            .filter(|path| crate::portal_return_path(path).is_some());
        page.enrollment.portal = true;
        page.enrollment.entry_name = Some(title.to_owned());
        let client = db.get().await?;
        let company = client.query_opt(
            "SELECT c.name FROM tenant_primary_companies p JOIN companies c ON c.tenant_id=p.tenant_id AND c.id=p.company_id AND c.deleted_at IS NULL WHERE p.tenant_id=$1",
            &[&portal.scope().tenant()],
        ).await?.map(|row| row.get::<_, String>(0));
        page.recovery_hint = match company.filter(|name| !name.trim().is_empty()) {
            Some(name) => format!("2FA stays on once set up. Lost your phone? Contact {name}."),
            None => "2FA stays on once set up. Lost your phone? Contact the company.".to_owned(),
        };
        Ok(Self(page))
    }
}

/// A customer's step-up prompt on the portal
/// (`/portal/account/two-factor/confirm`): the staff prompt over the
/// customer's own sealed scope, in the portal's words. A current code opens
/// the portal session's window and returns to `return`, a portal address.
pub struct PortalConfirm(Box<dyn LiveState<Scope, Error>>);
impl PortalConfirm {
    pub async fn new(
        db: &Db,
        users: Arc<UserService>,
        portal: &bilibi_tenancy::PortalScope,
        query: &HashMap<String, String>,
    ) -> Result<Self, Error> {
        Ok(Self(
            crate::factor_choice::state(db, users, portal.scope(), query, true).await?,
        ))
    }
}
impl LiveState<bilibi_tenancy::PortalScope, Error> for PortalConfirm {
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
impl LiveState<bilibi_tenancy::PortalScope, Error> for PortalTwoFactor {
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
