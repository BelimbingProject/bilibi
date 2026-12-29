//! The signed-in account's self-service pages: the
//! shared settings shell in `base/ui/templates/settings.html` and `/settings/password`
//! (`PasswordLive`; `/settings/appearance` is `appearance.rs`). The password
//! form posts to its own page. The state keeps the field
//! errors of the last attempt, and a success or failure shows in the page's
//! flash group until dismissed. No capability applies: the session proves
//! who, and the current password proves the holder inside the service.
//! [`PortalPassword`] is the same page for a customer on the portal
//! (`/portal/account/password`), drawn without the settings shell.
use crate::{
    appearance::{self, AppearancePage, Stored},
    password::check_policy,
    CredentialError, UserService,
};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_security::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    Attrs, BackLink, Button, ButtonVariant, FlashGroup, FlashMap, Header, Html, SecretInput,
};
use std::sync::Arc;

const BLANK: &str = "can't be blank";
const INCORRECT: &str = "is incorrect";
const CONFIRMATION_MISMATCH: &str = "does not match password";
const UPDATED: &str = "Password changed. Your AI bots have been disconnected.";
const NOT_UPDATED: &str = "Your password was not changed. Try again.";
/// A customer has no AI bots; the change ends every other session of the
/// sign-in, in each of its memberships.
const PORTAL_UPDATED: &str = "Password changed. You are signed out everywhere else.";
/// The portal's My account, where a customer's password page goes back to.
/// Core Portal mounts it and re-exports the path.
pub const PORTAL_ACCOUNT_PATH: &str = "/portal/account";
/// A customer's password page ([`PortalPassword`]), mounted by Core Portal.
pub const PORTAL_PASSWORD_PATH: &str = "/portal/account/password";

/// The field errors of the last attempt; values are never echoed back.
#[derive(Clone, Debug, Default)]
struct PasswordForm {
    current_errors: Vec<String>,
    password_errors: Vec<String>,
    confirmation_errors: Vec<String>,
}

#[derive(Template)]
#[template(path = "password.html")]
struct PasswordView {
    flash: Html,
    header: Html,
    current: bilibi_ui::SettingsTab,
    show_ownership: bool,
    /// Drawn for a customer on the portal: no settings shell.
    portal: bool,
    heading: &'static str,
    subheading: &'static str,
    current_password: Html,
    password: Html,
    password_confirmation: Html,
    save: Html,
    /// Session token for the form post. The include in `password.html` reads it.
    csrf: String,
}

impl PasswordView {
    fn render_page(
        form: &PasswordForm,
        flash: FlashMap<'_>,
        portal: bool,
        show_ownership: bool,
        csrf: &str,
    ) -> Result<String, Error> {
        let secret = |key: &str, label: &str, autocomplete: &str, errors: &[String]| {
            Html::render(
                &SecretInput::in_form("password_change", key, "password")
                    .label(label)
                    .errors(
                        errors
                            .iter()
                            .map(|message| {
                                let error_label = if label == "Confirm new password" {
                                    "Confirm password"
                                } else {
                                    label
                                };
                                bilibi_ui::error_sentence(error_label, message)
                            })
                            .collect(),
                    )
                    .attrs(Attrs {
                        autocomplete: Some(autocomplete.into()),
                        ..Attrs::default()
                    }),
            )
            .map_err(|_| Error::Internal)
        };
        let fragment = |rendered: askama::Result<Html>| rendered.map_err(|_| Error::Internal);
        let view = PasswordView {
            flash: fragment(Html::render(&FlashGroup {
                id: "flash-group",
                flash,
            }))?,
            header: fragment(Html::render(&Header {
                title: Html::text(if portal {
                    "Change my password"
                } else {
                    "My settings"
                }),
                subtitle: "",
                title_actions: Html::EMPTY,
                actions: if portal {
                    fragment(Html::render(&BackLink {
                        href: PORTAL_ACCOUNT_PATH,
                        id: "password-back",
                        title: "Back to My account",
                        ..BackLink::default()
                    }))?
                } else {
                    Html::EMPTY
                },
            }))?,
            current: bilibi_ui::SettingsTab::Password,
            show_ownership,
            portal,
            heading: if portal {
                "Choose a new password"
            } else {
                "Update password"
            },
            subheading: if portal {
                "At least 8 characters. You stay signed in here and are signed out everywhere else."
            } else {
                "At least 8 characters. Changing password will disconnect AI bots."
            },
            current_password: secret(
                "current_password",
                "Current password",
                "current-password",
                &form.current_errors,
            )?,
            password: secret(
                "password",
                "New password",
                "new-password",
                &form.password_errors,
            )?,
            password_confirmation: secret(
                "password_confirmation",
                "Confirm new password",
                "new-password",
                &form.confirmation_errors,
            )?,
            save: fragment(Html::render(&Button {
                variant: ButtonVariant::Primary,
                id: "password-save",
                button_type: "submit",
                body: Html::text("Save"),
                ..Button::default()
            }))?,
            csrf: csrf.to_owned(),
        };
        view.render().map_err(|_| Error::Internal)
    }
}

/// HTTP page ownership stays with User; the host knows only `PageService`.
/// `notifications` is the `/notifications` page and `bell` the shell's
/// `shell.notifications` embed, both in `crate::inbox`.
#[derive(Clone)]
pub struct Pages {
    pub users: Arc<UserService>,
    /// Where each account's arrangement of a list is kept.
    pub views: Arc<bilibi_grid::PageViews>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub grants: Arc<bilibi_authz::grants::Grants>,
    pub contracts: Arc<bilibi_agent_api::page::PageContracts>,
    pub records: Arc<bilibi_records::Records>,
    pub labels: Arc<bilibi_labels::Labels>,
    pub appearance_panels: Vec<appearance::AppearancePanel>,
}

impl Pages {
    /// The account administration, profile and two-factor pages
    /// (`account_ui`, `two_factor_ui`), whose first render is their mounted
    /// state's refresh, as Person's pages do.
    async fn account_state(
        &self,
        db: &Db,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Option<Box<dyn LiveState<Scope, Error>>>, Error> {
        Ok(Some(match request.operation {
            "invite" => Box::new(crate::account_ui::Invite::new(self.clone(), request.query)?),
            "detail" => Box::new(crate::account_ui::Detail::new(
                self.clone(),
                crate::account_ui::record_id(request.path)?,
                request.framed,
            )?),
            "profile" => Box::new(crate::account_ui::Profile::new(self.clone())),
            "ownership" => Box::new(crate::account_ui::Ownership::new(self.clone())),
            "notification_settings" => {
                Box::new(crate::alert_settings::ChannelsPage::new(self.clone()))
            }
            "setup_two_factor" => Box::new(
                crate::two_factor_ui::SetupPrompt::new(
                    db,
                    self.users.clone(),
                    request.scope.ok_or(Error::Unauthorized)?,
                    request.query,
                )
                .await?,
            ),
            "two_factor" | "confirm_access" => {
                crate::factor_choice::state(
                    db,
                    self.users.clone(),
                    request.scope.ok_or(Error::Unauthorized)?,
                    request.query,
                    request.operation == "confirm_access",
                )
                .await?
            }
            _ => return Ok(None),
        }))
    }
    /// The panels other owners' pages mount by embed id (`crate::panels`).
    fn panel_state(
        &self,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Option<Box<dyn LiveState<Scope, Error>>>, Error> {
        Ok(Some(match request.operation {
            "company_desks" | "user_desks" => {
                Box::new(crate::panels::Desks::new(self.clone(), request)?)
            }
            "company_sso" => Box::new(crate::panels::CompanySso::new(self.clone(), request)?),
            "person_accounts" => {
                Box::new(crate::panels::PersonAccounts::new(self.clone(), request)?)
            }
            "dashboard_missing_desks" => Box::new(crate::panels::MissingDesks::new(request)?),
            "dashboard_users" => Box::new(crate::panels::Stats::new(self.clone(), request)?),
            "dashboard_people" => Box::new(crate::panels::People::new(self.clone(), request)?),
            _ => return Ok(None),
        }))
    }
}

impl Page<Scope, Error> for Pages {
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "password" => &["change password", "reset password"],
            "two_factor" => &["set up 2fa", "two factor", "authenticator", "mfa"],
            "appearance" => &[
                "dark mode",
                "light mode",
                "appearance",
                "language",
                "time zone",
                "timezone",
            ],
            "notification_settings" => &["alerts", "email notifications", "notify me"],
            "invite" | "create" => &["add user", "new user", "invite staff", "team member"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "create" => Some("Create user"),
            "invite" => Some("Invite user"),
            "detail" => Some("User"),
            "profile" => Some("Profile"),
            "ownership" => Some("Installation ownership"),
            "notifications" => Some("Notifications"),
            "notification_settings" => Some("Notification settings"),
            // The password and appearance pages carry no name.
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if let Some(mut state) = self.account_state(request.db, &request).await? {
                let body = state
                    .update(LiveRequest {
                        db: request.db,
                        scope,
                        credential: "",
                        input: LiveInput::Refresh,
                    })
                    .await?;
                // The account page is titled by the account it shows.
                // The page title is the user's name.
                let title = if request.operation == "detail" {
                    let id = crate::account_ui::record_id(request.path)?;
                    Some(self.users.account(request.db, scope, id).await?.name)
                } else {
                    None
                };
                return Ok(PageBody {
                    html: body.html,
                    live: true,
                    title,
                });
            }
            match request.operation {
                "password" if request.query.is_empty() => {
                    let show_ownership = {
                        let client = request.db.get().await?;
                        bilibi_tenancy::ownership_visible(&**client, scope).await?
                    };
                    Ok(PageBody {
                        html: PasswordView::render_page(
                            &PasswordForm::default(),
                            FlashMap::default(),
                            false,
                            show_ownership,
                            &scope.csrf,
                        )?,
                        live: true,
                        title: None,
                    })
                }
                "appearance" if request.query.is_empty() => {
                    let stored =
                        Stored::load(request.db, &self.users, scope, &self.appearance_panels)
                            .await?;
                    Ok(PageBody {
                        html: appearance::render(&stored, FlashMap::default())?,
                        live: true,
                        title: None,
                    })
                }
                "notifications" => {
                    crate::inbox::render_page(request.db, self, scope, request.query).await
                }
                "bell" => crate::inbox::render_bell(request.db, self, scope).await,
                _ => Err(Error::NotFound),
            }
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if let Some(state) = self.account_state(request.db, &request).await? {
                request.scope.ok_or(Error::Unauthorized)?;
                return Ok(Some(state));
            }
            if let Some(state) = self.panel_state(&request)? {
                request.scope.ok_or(Error::Unauthorized)?;
                return Ok(Some(state));
            }
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "password" if request.query.is_empty() => {
                    Box::new(PasswordPage::new(self.users.clone(), false))
                }
                "appearance" if request.query.is_empty() => {
                    let scope = request.scope.ok_or(Error::Unauthorized)?;
                    let stored =
                        Stored::load(request.db, &self.users, scope, &self.appearance_panels)
                            .await?;
                    Box::new(AppearancePage::new(
                        self.users.clone(),
                        self.appearance_panels.clone(),
                        stored,
                        scope,
                    ))
                }
                "notifications" => crate::inbox::mount_page(self, request.query)?,
                "bell" => crate::inbox::mount_bell(self),
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}

struct PasswordPage {
    users: Arc<UserService>,
    form: PasswordForm,
    success: bool,
    failure: bool,
    portal: bool,
    csrf: String,
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum PasswordEvent {
    ChangePassword {
        #[serde(rename = "password_change[current_password]", default)]
        current_password: String,
        #[serde(rename = "password_change[password]", default)]
        password: String,
        #[serde(rename = "password_change[password_confirmation]", default)]
        password_confirmation: String,
    },
    ClearFlash {
        key: String,
    },
}

impl PasswordPage {
    fn new(users: Arc<UserService>, portal: bool) -> Self {
        Self {
            users,
            form: PasswordForm::default(),
            success: false,
            failure: false,
            portal,
            csrf: String::new(),
        }
    }
    async fn change(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        current: &str,
        password: &str,
        confirmation: &str,
    ) -> Result<(), Error> {
        let mut form = PasswordForm::default();
        if current.is_empty() {
            form.current_errors.push(BLANK.into());
        }
        if password.is_empty() {
            form.password_errors.push(BLANK.into());
        } else if let Err(violation) = check_policy(password) {
            form.password_errors.push(violation.to_string());
        }
        if confirmation.is_empty() {
            form.confirmation_errors.push(BLANK.into());
        } else if confirmation != password {
            form.confirmation_errors.push(CONFIRMATION_MISMATCH.into());
        }
        self.success = false;
        self.failure = false;
        if !(form.current_errors.is_empty()
            && form.password_errors.is_empty()
            && form.confirmation_errors.is_empty())
        {
            self.form = form;
            return Ok(());
        }
        let (token, csrf) = (request.credential, &request.scope.csrf);
        let changed = if self.portal {
            self.users
                .change_portal_password(request.db, token, csrf, current, password)
                .await
        } else {
            self.users
                .change_password(request.db, token, csrf, current, password)
                .await
        };
        match changed {
            Ok(()) => self.success = true,
            Err(CredentialError::IncorrectPassword) => form.current_errors.push(INCORRECT.into()),
            Err(CredentialError::Policy(violation)) => {
                form.password_errors.push(violation.to_string())
            }
            // The session itself is what the host must re-check; anything
            // infrastructural is fatal to the page, as everywhere else.
            Err(CredentialError::Other(
                error @ (Error::Unauthorized
                | Error::Forbidden
                | Error::Database(_)
                | Error::Pool(_)
                | Error::Internal),
            )) => return Err(error),
            Err(_) => self.failure = true,
        }
        self.form = form;
        Ok(())
    }
}

impl LiveState<Scope, Error> for PasswordPage {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.csrf = request.scope.csrf.clone();
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    match serde_json::from_value::<PasswordEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        PasswordEvent::ChangePassword {
                            current_password,
                            password,
                            password_confirmation,
                        } => {
                            self.change(
                                &mut request,
                                &current_password,
                                &password,
                                &password_confirmation,
                            )
                            .await?
                        }
                        PasswordEvent::ClearFlash { key } => match key.as_str() {
                            "success" => self.success = false,
                            "error" => self.failure = false,
                            _ => {}
                        },
                    }
                }
            }
            let updated = if self.portal { PORTAL_UPDATED } else { UPDATED };
            let flash = FlashMap {
                success: if self.success { updated } else { "" },
                error: if self.failure { NOT_UPDATED } else { "" },
                ..FlashMap::default()
            };
            let show_ownership = if self.portal {
                false
            } else {
                let client = request.db.get().await?;
                bilibi_tenancy::ownership_visible(&**client, request.scope).await?
            };
            Ok(LiveBody {
                html: PasswordView::render_page(
                    &self.form,
                    flash,
                    self.portal,
                    show_ownership,
                    &self.csrf,
                )?,
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}

/// A customer's password page on the portal (`/portal/account/password`):
/// the staff page's form and checks over the customer's own portal session,
/// drawn without the settings shell and back to My account.
pub struct PortalPassword(PasswordPage);
impl PortalPassword {
    pub fn new(users: Arc<UserService>) -> Self {
        Self(PasswordPage::new(users, true))
    }
}
impl LiveState<bilibi_tenancy::PortalScope, Error> for PortalPassword {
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
