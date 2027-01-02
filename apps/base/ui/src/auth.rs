//! The credential pages: the centered layout and the
//! sign-in, forgotten-password and reset cards as typed templates, all built
//! from the shared parts in `templates/credential.html`. The host
//! owns the routes, the validation and the credential services; these models
//! own the DOM, the ids and the copy, so a field error lands on the right element.
//! Field values are the submitted text kept for another
//! attempt; a password is never echoed back.
use crate::{Attrs, Field, FlashMap, Html, InputKind, Reveal, SecretInput};
use askama::Template;

/// The centered credential layout around one card body, with the page-level
/// flash the layout renders itself because the workspace shell is absent.
#[derive(Template)]
#[template(path = "auth.html")]
pub struct AuthLayout<'a> {
    pub body: Html,
    /// Whose name the page carries: the installation's own, or Bilibi's.
    pub brand: &'a crate::Brand,
    /// Whose installation this is, right after the brand: the platform
    /// operator's company, or that none is provisioned yet. `None` leaves the
    /// line out for cards other than sign-in.
    pub workspace: Option<LoginWorkspace>,
    pub flash: FlashMap<'a>,
}

/// The one reason sign-in refuses, never saying
/// which part was wrong.
pub const CREDENTIALS_REJECTED: &str = "These credentials do not match our records.";
/// Sign-in refused before any account is looked at: one address sent more
/// attempts in a minute than the operator allows. Names no account.
pub const SIGN_IN_THROTTLED: &str = "Too many sign-in attempts. Wait a minute and try again.";
/// What the sign-in page says when an expired session bounced the visitor here.
pub const SESSION_EXPIRED: &str = "Your session expired. Sign in to continue.";
/// The forgotten-password confirmation, the same whether the account exists.
pub const RESET_REQUESTED: &str = "A reset link will be sent if the account exists.";
/// The reset page's answer to an unknown, used or expired link.
pub const RESET_LINK_INVALID: &str = "The password reset link is invalid or has expired.";
/// The sign-in page's flash after a completed reset.
pub const PASSWORD_RESET: &str = "Your password has been reset.";

/// Sign-in refused for a right credential whose company is archived.
pub const COMPANY_ARCHIVED: &str =
    "This account's company is archived, so it can no longer sign in.";
/// Sign-in refused for a right credential without a live company identity.
pub const WORKSPACE_UNAVAILABLE: &str = "This account is not attached to an active company.";

/// What the sign-in card shows for one request.
#[derive(Clone, Debug, Default)]
pub struct LoginForm {
    pub email: String,
    pub email_errors: Vec<String>,
    pub password_errors: Vec<String>,
    /// The announced failure above the form; the email field repeats it.
    pub form_error: String,
    pub session_expired: bool,
    /// A signed-in person is proving access to a selected workspace.
    pub reauthenticating: bool,
    pub sso_public: String,
    pub sso_label: String,
    /// Why this card is shown after a step that already proved the address,
    /// such as choosing a password on an invitation. Empty on an ordinary sign-in.
    pub notice: String,
    /// Validated local return path carried from `?next=`, if any.
    pub next: String,
}

/// The line after the brand on the sign-in page:
/// the platform operator's company once provisioned, else why not. `Ready`
/// reads the company name, `NotProvisioned` links to setup, and a failed
/// lookup asks the reader to try again; `data-state` keeps the distinction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoginWorkspace {
    /// The operator's primary company display name.
    Ready(String),
    #[default]
    NotProvisioned,
    InvariantViolation,
    DatabaseUnavailable,
}

impl LoginWorkspace {
    pub fn state(&self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::NotProvisioned => "not_provisioned",
            Self::InvariantViolation => "invariant_violation",
            Self::DatabaseUnavailable => "database_unavailable",
        }
    }
}

#[derive(Template)]
#[template(path = "login.html")]
pub struct LoginPage {
    pub session_expired: bool,
    pub reauthenticating: bool,
    pub form_error: String,
    pub notice: String,
    pub sso_public: String,
    pub sso_label: String,
    pub next: Html,
    pub email: Html,
    pub password: Html,
}

impl LoginPage {
    pub fn new(form: &LoginForm) -> askama::Result<Self> {
        let next = if form.next.is_empty() {
            Html::EMPTY
        } else {
            Html::render(
                &Field::in_form("login", "next")
                    .id("login-next")
                    .kind(InputKind::Hidden)
                    .value(&form.next),
            )?
        };
        Ok(Self {
            session_expired: form.session_expired,
            reauthenticating: form.reauthenticating,
            form_error: form.form_error.clone(),
            notice: form.notice.clone(),
            sso_public: form.sso_public.clone(),
            sso_label: form.sso_label.clone(),
            next,
            email: Html::render(
                &Field::in_form("login", "email")
                    .id("login-email")
                    .kind(InputKind::Email)
                    .label("Email address")
                    .value(&form.email)
                    .errors(form.email_errors.clone())
                    .attrs(Attrs {
                        placeholder: Some("email@example.com".into()),
                        autocomplete: Some("email".into()),
                        required: true,
                        autofocus: true,
                        ..Attrs::default()
                    }),
            )?,
            password: Html::render(
                &Field::in_form("login", "password")
                    .id("login-password")
                    .kind(InputKind::Password)
                    .reveal(Reveal::Subject("password".into()))
                    .label("Password")
                    .errors(form.password_errors.clone())
                    .autocomplete("current-password")
                    .required(),
            )?,
        })
    }
}

/// What the forgotten-password card shows for one request.
#[derive(Clone, Debug, Default)]
pub struct ForgotForm {
    pub email: String,
    pub email_errors: Vec<String>,
    /// Set once a well-formed request was accepted.
    pub confirmation: String,
    pub resend: bool,
}

#[derive(Template)]
#[template(path = "forgot_password.html")]
pub struct ForgotPasswordPage {
    pub resend: bool,
    pub confirmation: String,
    pub email: Html,
}

impl ForgotPasswordPage {
    pub fn new(form: &ForgotForm) -> askama::Result<Self> {
        Ok(Self {
            resend: form.resend,
            confirmation: form.confirmation.clone(),
            email: Html::render(
                &Field::in_form("forgot", "email")
                    .id("forgot-email")
                    .kind(InputKind::Email)
                    .label("Email address")
                    .value(&form.email)
                    .errors(form.email_errors.clone())
                    .attrs(Attrs {
                        placeholder: Some("email@example.com".into()),
                        autocomplete: Some("email".into()),
                        required: true,
                        autofocus: true,
                        ..Attrs::default()
                    }),
            )?,
        })
    }
}

/// What the reset card shows for one request. The email comes from the
/// emailed link; the passwords are never echoed back.
#[derive(Clone, Debug, Default)]
pub struct ResetForm {
    pub email: String,
    pub email_errors: Vec<String>,
    pub password_errors: Vec<String>,
    pub confirmation_errors: Vec<String>,
}

#[derive(Template)]
#[template(path = "reset_password.html")]
pub struct ResetPasswordPage {
    pub email: Html,
    pub password: Html,
    pub password_confirmation: Html,
}

/// What the tenant invitation card shows. An existing sign-in only confirms
/// the join; a new sign-in chooses its password here.
#[derive(Clone, Debug, Default)]
pub struct InvitationForm {
    pub email: String,
    pub inviter_name: Option<String>,
    pub tenant_name: String,
    pub new_sign_in: bool,
    pub form_error: String,
    pub name: String,
    pub name_errors: Vec<String>,
    pub password_errors: Vec<String>,
    pub confirmation_errors: Vec<String>,
}

#[derive(Template)]
#[template(path = "accept_invitation.html")]
pub struct InvitationPage {
    pub intro: String,
    pub tenant_name: String,
    pub new_sign_in: bool,
    pub form_error: String,
    pub name: Html,
    pub password: Html,
    pub password_confirmation: Html,
}

/// The terminal invitation card, for either a completed join or a link that
/// can no longer be used.
#[derive(Template)]
#[template(path = "invitation_result.html")]
pub struct InvitationResultPage<'a> {
    pub heading: &'a str,
    pub message: &'a str,
    pub href: &'a str,
    pub action: &'a str,
    pub resend: bool,
}

/// The email-confirmation card, signed in or signed out.
#[derive(Template)]
#[template(path = "verify_email.html")]
pub struct VerifyEmailPage<'a> {
    pub heading: &'a str,
    pub message: &'a str,
    pub href: &'a str,
    pub confirm: bool,
    pub action: &'a str,
}

impl InvitationPage {
    pub fn new(form: &InvitationForm) -> askama::Result<Self> {
        Ok(Self {
            intro: if form.new_sign_in {
                let inviter = form.inviter_name.as_deref().unwrap_or(&form.tenant_name);
                format!("{inviter} invited you to join using {}.", form.email)
            } else {
                String::new()
            },
            tenant_name: form.tenant_name.clone(),
            new_sign_in: form.new_sign_in,
            form_error: form.form_error.clone(),
            name: Html::render(
                &Field::in_form("invitation", "name")
                    .id("invitation-name")
                    .label("Your name (optional)")
                    .value(&form.name)
                    .autocomplete("name")
                    .placeholder("e.g. Amina Yusof")
                    .hint("Leave blank to keep the name from your invitation.")
                    .errors(form.name_errors.clone())
                    .wrapper_class("mb-3"),
            )?,
            password: Html::render(
                &SecretInput::in_form("invitation", "password", "password")
                    .id("invitation-password")
                    .label("Password")
                    .hint("At least 8 characters.")
                    .errors(form.password_errors.clone())
                    .wrapper_class("mb-3")
                    .attrs(new_password()),
            )?,
            password_confirmation: Html::render(
                &SecretInput::in_form("invitation", "password_confirmation", "password")
                    .id("invitation-password-confirmation")
                    .label("Confirm password")
                    .errors(form.confirmation_errors.clone())
                    .wrapper_class("mb-3")
                    .attrs(new_password()),
            )?,
        })
    }
}

impl ResetPasswordPage {
    pub fn new(form: &ResetForm) -> askama::Result<Self> {
        Ok(Self {
            email: Html::render(
                &Field::in_form("reset", "email")
                    .id("reset-email")
                    .readonly()
                    .label("Email address")
                    .value(&form.email)
                    .errors(form.email_errors.clone()),
            )?,
            password: Html::render(
                &SecretInput::in_form("reset", "password", "password")
                    .id("reset-password")
                    .label("New password")
                    .hint("At least 8 characters.")
                    .errors(form.password_errors.clone())
                    .wrapper_class("mb-3")
                    .attrs(new_password()),
            )?,
            password_confirmation: Html::render(
                &SecretInput::in_form("reset", "password_confirmation", "password")
                    .id("reset-password-confirmation")
                    .label("Confirm new password")
                    .errors(form.confirmation_errors.clone())
                    .wrapper_class("mb-3")
                    .attrs(new_password()),
            )?,
        })
    }
}

/// A required `new-password` secret, as both reset fields are.
fn new_password() -> Attrs {
    Attrs {
        autocomplete: Some("new-password".into()),
        required: true,
        ..Attrs::default()
    }
}

/// Method-neutral admission card; pending identity never enters the shell or
/// live transport.
#[derive(Template)]
#[template(path = "sign_in_challenge.html")]
pub struct SignInChallengePage {
    pub selector: Html,
    pub code: Html,
    pub start_fields: Html,
    pub verify_fields: Html,
    pub cancel_fields: Html,
    pub request_reset_fields: Html,
    pub password_origin: bool,
    pub has_methods: bool,
    pub multiple: bool,
    pub message: String,
    pub error: String,
    /// Where its four forms post: the staff `/login/challenge` unless
    /// [`SignInChallengePage::at`] names a portal's.
    pub action: String,
}
impl SignInChallengePage {
    /// The same card for another sign-in's challenge address (a customer's
    /// portal), whose forms post there.
    pub fn at(mut self, action: impl Into<String>) -> Self {
        self.action = action.into();
        self
    }
    pub fn new(
        csrf: &str,
        methods: &[crate::ProofMethod],
        selected: &str,
        message: &str,
        error: &str,
        password_origin: bool,
    ) -> askama::Result<Self> {
        let method = methods
            .iter()
            .find(|m| m.id == selected)
            .or_else(|| methods.first());
        let selected = method.map_or("", |m| m.id.as_str());
        let hidden = |form: &str| -> askama::Result<Html> {
            Ok([
                Html::render(
                    &Field::named("csrf")
                        .id(format!("{form}-csrf"))
                        .kind(InputKind::Hidden)
                        .value(csrf),
                )?,
                Html::render(
                    &Field::named("method")
                        .id(format!("{form}-method"))
                        .kind(InputKind::Hidden)
                        .value(selected),
                )?,
            ]
            .into_iter()
            .collect())
        };
        Ok(Self {
            selector: Html::render(
                &Field::named("method")
                    .id("sign-in-method")
                    .kind(InputKind::Select)
                    .label("2FA method")
                    .value(selected)
                    .options(
                        methods
                            .iter()
                            .map(|m| crate::Choice::new(&m.label, &m.id))
                            .collect(),
                    ),
            )?,
            code: match method {
                Some(method) => {
                    let mut code = crate::CodeInput::new(
                        "sign-in-code",
                        "code",
                        format!("{} code", method.label),
                        method.length,
                    );
                    code.numeric = method.numeric;
                    Html::render(&code)?
                }
                None => Html::default(),
            },
            start_fields: hidden("sign-in-start")?,
            verify_fields: hidden("sign-in-verify")?,
            cancel_fields: hidden("sign-in-cancel")?,
            request_reset_fields: hidden("sign-in-request-reset")?,
            password_origin,
            has_methods: !methods.is_empty(),
            multiple: methods.len() > 1,
            message: message.to_owned(),
            error: error.to_owned(),
            action: "/login/challenge".to_owned(),
        })
    }
}
