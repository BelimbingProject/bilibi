//! The portal's credential pages (ADR 16): sign-in, forgotten password, reset
//! and invitation, on the public site whose hostname names the tenant and
//! brands the card (`base/public` resolved it at the door). Core Portal
//! answers whether that site's portal is on and redeems invitations; Core User proves credentials. Like the staff pages in
//! `auth.rs`, these are plain forms: a POST re-renders the card with its
//! errors and a completed step redirects, here with a fixed `done` key in the
//! query, never free text.
//!
//! The portal cookie (`portal::COOKIE`) is set here and nowhere else:
//! `HttpOnly`, `SameSite=Lax`, `Path=/` and `Secure`, holding the fresh token
//! each sign-in issues (the sign-in form, or
//! accepting an invitation, which signs the customer in). One browser holds one
//! portal session on a public hostname: signing in to another tenant's portal
//! ends the session the cookie held before.
use crate::{
    api,
    auth::{
        bounded, recovery_allowed, validate_confirmation, validate_email, validate_new_password,
        validate_required, RECOVERY_THROTTLED,
    },
    origin, portal, App, HttpError,
};
use axum::{
    extract::{ConnectInfo, Extension, Form, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_portal::{AcceptError, PortalService, RegisterError, Site};
use bilibi_ui::{
    error_sentence, summary_sentence, Attrs, ErrorSummary, Field, FlashMap, Html, InputKind,
    PortalCard, PortalCardLink, PortalDocument, PortalForm, Reveal, SecretInput, COMPANY_ARCHIVED,
    CREDENTIALS_REJECTED, PASSWORD_RESET, RESET_LINK_INVALID, RESET_REQUESTED, SIGN_IN_THROTTLED,
    WORKSPACE_UNAVAILABLE,
};
use bilibi_user::CredentialError;
use serde::Deserialize;
use std::{collections::HashMap, net::SocketAddr, sync::Arc};

/// The brand of a card whose site is unknown: no tenant is named.
const UNNAMED: &str = "Customer portal";
/// Holds a customer's pending portal sign-in between its password and its
/// second step. Like every `__Host-` cookie, it has `Path=/`; completing it
/// still needs the pending credential's own CSRF.
const PENDING_COOKIE: &str = "__Host-bilibi_portal_sign_in";
const INVITATION_INVALID: &str =
    "This invitation link is invalid, already used or expired. Ask the company that invited you for a new one.";
const ACCOUNT_EXISTS: &str =
    "This email address already has an account on this portal. Sign in, or reset your password.";

/// The outcomes a completed step lands on the sign-in card with.
const DONE: [(&str, &str); 2] = [
    ("reset", PASSWORD_RESET),
    ("accepted", "Your account is ready. Sign in to continue."),
];

fn access(app: &App) -> Result<Arc<PortalService>, HttpError> {
    Ok(app
        .services
        .get(bilibi_portal::SERVICE)
        .map_err(Error::from)?)
}
/// The portal of the public site the request reached (its hostname names
/// it), while the site is on.
pub(crate) async fn site(db: &Db, app: &App) -> Result<Option<Site>, HttpError> {
    Ok(access(app)?.portal_site(db, &app.public_scope()?).await?)
}
/// The portal's paths. The hostname names the site, so no path carries its
/// address.
const SIGN_IN: &str = "/portal/sign-in";
const CHALLENGE: &str = "/portal/sign-in/challenge";
const FORGOT: &str = "/portal/forgot";
const REGISTER: &str = "/portal/register";

/// A credential card in the portal's document, branded with `brand`.
fn card(
    site: Option<&Site>,
    title: &str,
    body: &PortalForm<'_>,
    status: StatusCode,
) -> Result<Response, HttpError> {
    let brand = site.map_or(UNNAMED, |site| site.title.as_str());
    let logo = site.and_then(|site| site.logo_url.as_deref());
    let body = Html::render(&PortalCard {
        title: brand,
        logo,
        body: Html::render(body).map_err(|_| Error::Internal)?,
        flash: FlashMap::default(),
    })
    .map_err(|_| Error::Internal)?;
    let html = Html::render(&PortalDocument {
        title,
        site: brand,
        logo,
        body: body.as_str(),
    })
    .map_err(|_| Error::Internal)?;
    let mut response = axum::response::Html(html.as_str().to_owned()).into_response();
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // The referrer policy of a reset or invitation page, whose path holds
    // its token, is set for every credential link in `response_headers`.
    Ok(response)
}
/// The card for a site with no portal on (the door already refused an
/// unknown hostname).
fn unknown_site() -> Result<Response, HttpError> {
    card(
        None,
        "Portal not found",
        &PortalForm {
            action: "",
            id: "portal-unknown",
            heading: "Portal not found",
            intro: "This portal is not open. Check the link from the company that invited you.",
            success: "",
            error: "",
            summary: ErrorSummary::default(),
            fields: Vec::new(),
            submit: "",
            working: "",
            links: &[],
        },
        StatusCode::NOT_FOUND,
    )
}

fn cookie(name: &str, value: &str, max_age: u64) -> Result<HeaderValue, HttpError> {
    HeaderValue::from_str(&format!(
        "{name}={value}; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age={max_age}"
    ))
    .map_err(|_| Error::Internal.into())
}
/// The tenant of the portal session this browser holds, if one is live.
async fn signed_in_tenant(db: &Db, app: &App, headers: &HeaderMap) -> Option<i64> {
    let token = portal::token(headers).ok()?;
    let portal = portal::session(db, app, &token).await.ok()?;
    Some(portal.scope().tenant())
}
/// A card's field errors as sentences that name the field, each listed again
/// in the card's error summary with a link to the field (DESIGN.md, Forms).
fn field_errors(
    summary: &mut ErrorSummary,
    id: &str,
    label: &str,
    errors: Vec<String>,
) -> Vec<String> {
    errors
        .into_iter()
        .map(|message| {
            summary.push(id, summary_sentence(label, &message));
            error_sentence(label, &message)
        })
        .collect()
}
fn email_field(
    summary: &mut ErrorSummary,
    form: &str,
    value: &str,
    errors: Vec<String>,
    autofocus: bool,
) -> Field {
    let id = format!("{form}-email");
    let label = "Email address";
    Field::in_form(form, "email")
        .errors(field_errors(summary, &id, label, errors))
        .id(id)
        .kind(InputKind::Email)
        .label(label)
        .value(value)
        .attrs(Attrs {
            placeholder: Some("email@example.com".into()),
            autocomplete: Some("email".into()),
            required: true,
            autofocus,
            ..Attrs::default()
        })
}
fn new_password(
    summary: &mut ErrorSummary,
    form: &str,
    key: &str,
    label: &str,
    errors: Vec<String>,
) -> SecretInput {
    let id = format!("{form}-{}", key.replace('_', "-"));
    SecretInput::in_form(form, key, "password")
        .errors(field_errors(summary, &id, label, errors))
        .id(id)
        .label(label)
        .attrs(Attrs {
            autocomplete: Some("new-password".into()),
            required: true,
            ..Attrs::default()
        })
}
fn rendered(template: &impl askama::Template) -> Result<Html, HttpError> {
    Ok(Html::render(template).map_err(|_| Error::Internal)?)
}

// ---- sign-in -----------------------------------------------------------------

struct SignInCard<'a> {
    email: &'a str,
    email_errors: Vec<String>,
    password_errors: Vec<String>,
    success: &'a str,
    error: &'a str,
}
fn sign_in_card(
    site: &Site,
    form: SignInCard<'_>,
    status: StatusCode,
) -> Result<Response, HttpError> {
    let mut links = vec![PortalCardLink {
        id: "portal-sign-in-forgot",
        href: FORGOT,
        label: "Forgot your password?",
    }];
    if site.registration {
        links.push(PortalCardLink {
            id: "portal-sign-in-register",
            href: REGISTER,
            label: "No account yet? Request one",
        });
    }
    let mut summary = ErrorSummary::new("portal-sign-in-errors").before("signing in");
    let fields = vec![
        rendered(&email_field(
            &mut summary,
            "portal",
            form.email,
            form.email_errors,
            true,
        ))?,
        rendered(
            &Field::in_form("portal", "password")
                .id("portal-password")
                .kind(InputKind::Password)
                .reveal(Reveal::Subject("password".into()))
                .label("Password")
                .errors(field_errors(
                    &mut summary,
                    "portal-password",
                    "Password",
                    form.password_errors,
                ))
                .autocomplete("current-password")
                .required(),
        )?,
    ];
    card(
        Some(site),
        "Sign in",
        &PortalForm {
            action: "",
            id: "portal-sign-in",
            heading: "Sign in",
            intro: "",
            success: form.success,
            error: form.error,
            summary,
            fields,
            submit: "Sign in",
            working: "Signing in…",
            links: &links,
        },
        status,
    )
}

/// `GET /portal/sign-in`: the portal's sign-in card, or the portal itself
/// for a customer already signed in to this one.
pub async fn sign_in_page(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    if signed_in_tenant(db, &app, &headers).await == Some(site.tenant) {
        return Ok(Redirect::to(portal::HOME).into_response());
    }
    let done = query.get("done").map(String::as_str);
    let success = DONE
        .iter()
        .find(|(key, _)| Some(*key) == done)
        .map_or("", |(_, message)| message);
    sign_in_card(
        &site,
        SignInCard {
            email: "",
            email_errors: Vec::new(),
            password_errors: Vec::new(),
            success,
            error: "",
        },
        StatusCode::OK,
    )
}

#[derive(Deserialize)]
pub struct SignInSubmission {
    #[serde(rename = "portal[email]", default)]
    email: String,
    #[serde(rename = "portal[password]", default)]
    password: String,
}
/// `POST /portal/sign-in`: the customer's credentials, checked among
/// this tenant's customers only. A staff member's credentials here are
/// refused as a wrong password is.
pub async fn sign_in(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<SignInSubmission>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let email = bounded(&submission.email);
    let refuse = |error: &str, email_errors: Vec<String>, password_errors: Vec<String>, status| {
        sign_in_card(
            &site,
            SignInCard {
                email: &email,
                email_errors,
                password_errors,
                success: "",
                error,
            },
            status,
        )
    };
    let (email_errors, password_errors) = (
        validate_email(&email),
        validate_required(&submission.password),
    );
    if !(email_errors.is_empty() && password_errors.is_empty()) {
        return refuse(
            "",
            email_errors,
            password_errors,
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }
    // Per sender, before any account is looked at, as the staff form does.
    let address = api::client_address(
        peer.as_ref().map(|Extension(ConnectInfo(peer))| *peer),
        &headers,
    );
    let per_minute = app.user.sign_in_per_sender(db).await?;
    if !app.api.admit_person("portal-sign-in", address, per_minute) {
        return refuse(
            SIGN_IN_THROTTLED,
            Vec::new(),
            Vec::new(),
            StatusCode::TOO_MANY_REQUESTS,
        );
    }
    let session = match app
        .user
        .portal_login(db, site.tenant, &email, &submission.password)
        .await
    {
        Ok(session) => session,
        Err(CredentialError::Rejected) => {
            return refuse(
                CREDENTIALS_REJECTED,
                vec![CREDENTIALS_REJECTED.into()],
                Vec::new(),
                StatusCode::UNAUTHORIZED,
            )
        }
        Err(CredentialError::CompanyArchived) => {
            return refuse(
                COMPANY_ARCHIVED,
                Vec::new(),
                Vec::new(),
                StatusCode::FORBIDDEN,
            )
        }
        Err(CredentialError::WorkspaceUnavailable | CredentialError::CompanySignInRequired) => {
            return refuse(
                WORKSPACE_UNAVAILABLE,
                Vec::new(),
                Vec::new(),
                StatusCode::FORBIDDEN,
            )
        }
        Err(CredentialError::Other(error)) => return Err(error.into()),
        Err(_) => return Err(Error::Internal.into()),
    };
    if session.pending {
        // The tenant asks for a second step: the password was accepted, the
        // customer confirms it on the challenge page.
        let mut response = Redirect::to(CHALLENGE).into_response();
        response
            .headers_mut()
            .append(header::SET_COOKIE, pending_cookie(&session.token, true)?);
        return Ok(response);
    }
    admitted(db, &app, &headers, peer, &session).await
}

fn pending_cookie(token: &str, set: bool) -> Result<HeaderValue, HttpError> {
    HeaderValue::from_str(&format!(
        "{PENDING_COOKIE}={}; HttpOnly; SameSite=Lax; Secure; Path=/{}",
        if set { token } else { "" },
        if set { "" } else { "; Max-Age=0" }
    ))
    .map_err(|_| Error::Internal.into())
}
fn pending_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix(PENDING_COOKIE)?.strip_prefix('='))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}
/// The pending sign-in ended (expired, cancelled or never there): back to the
/// sign-in card, with the pending cookie cleared.
fn pending_ended() -> Result<Response, HttpError> {
    let mut response = Redirect::to(SIGN_IN).into_response();
    response
        .headers_mut()
        .append(header::SET_COOKIE, pending_cookie("", false)?);
    Ok(response)
}
/// The second-step card in the portal's document, branded with the site's
/// title like every credential card.
fn challenge_card_response(
    site: &Site,
    page: bilibi_ui::SignInChallengePage,
    status: StatusCode,
) -> Result<Response, HttpError> {
    let body = Html::render(&PortalCard {
        title: &site.title,
        logo: None,
        body: Html::render(&page).map_err(|_| Error::Internal)?,
        flash: FlashMap::default(),
    })
    .map_err(|_| Error::Internal)?;
    let html = Html::render(&PortalDocument {
        title: "Confirm sign-in",
        site: &site.title,
        logo: None,
        body: body.as_str(),
    })
    .map_err(|_| Error::Internal)?;
    let mut response = axum::response::Html(html.as_str().to_owned()).into_response();
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
async fn challenge_card(
    db: &mut Db,
    app: &App,
    site: &Site,
    token: &str,
    method: &str,
    message: &str,
    error: &str,
) -> Result<Response, HttpError> {
    let pending = match app.user.portal_pending_sign_in(db, token).await {
        Ok(pending) => pending,
        Err(Error::Unauthorized) => return pending_ended(),
        Err(error) => return Err(error.into()),
    };
    crate::page_compression::form_token(&pending.csrf);
    let methods = pending
        .methods
        .into_iter()
        .map(|m| bilibi_ui::ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
        .collect::<Vec<_>>();
    challenge_card_response(
        site,
        bilibi_ui::SignInChallengePage::new(
            &pending.csrf,
            &methods,
            method,
            message,
            error,
            pending.password_origin,
        )
        .map_err(|_| Error::Internal)?
        .at(CHALLENGE.to_owned()),
        StatusCode::OK,
    )
}
/// `GET /portal/sign-in/challenge`: the second step of a customer's
/// sign-in. Nothing is sent until the customer asks for it.
pub async fn challenge_page(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let Some(token) = pending_token(&headers) else {
        return pending_ended();
    };
    challenge_card(
        db,
        &app,
        &site,
        &token,
        query.get("method").map_or("", String::as_str),
        "",
        "",
    )
    .await
}
#[derive(Deserialize)]
pub struct ChallengeSubmission {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    code: String,
    action: String,
}
/// `POST /portal/sign-in/challenge`: start or resend the challenge,
/// verify the code, or cancel. A proof admits the customer exactly as the
/// password alone does when the tenant asks for no second step.
pub async fn challenge(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<ChallengeSubmission>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let Some(token) = pending_token(&headers) else {
        return pending_ended();
    };
    let result: Result<Response, HttpError> = async {
        match submission.action.as_str() {
            "cancel" => {
                app.user
                    .portal_cancel_sign_in(db, &token, &submission.csrf)
                    .await?;
                pending_ended()
            }
            "start" => {
                let challenge = app
                    .user
                    .portal_start_sign_in_challenge(db, &token, &submission.csrf, &submission.method)
                    .await?;
                let mut message = match challenge.availability {
                    bilibi_base::step_up::Availability::Ready => {
                        "Enter the current code from your second factor.".to_owned()
                    }
                    bilibi_base::step_up::Availability::RetryLater => {
                        "Wait before requesting another code.".to_owned()
                    }
                    bilibi_base::step_up::Availability::Unavailable => "This method is unavailable. Choose another method or contact the company that invited you.".to_owned(),
                };
                if let Some(destination) = challenge.masked_destination {
                    message.push_str(&format!(" Destination: {destination}."));
                }
                if let Some(seconds) = challenge.retry_after_seconds {
                    message.push_str(&format!(" Try again in {seconds} seconds."));
                }
                challenge_card(db, &app, &site, &token, &submission.method, &message, "").await
            }
            "request_reset" => {
                let outcome=app.user.portal_request_sign_in_two_factor_reset(db, &token,&submission.csrf).await?;
                let message=if outcome.created {
                    format!("Request sent to {}. You'll get an email when 2FA is reset.",outcome.recipient)
                } else {
                    let at=jiff::Timestamp::try_from(outcome.requested_at).map_err(|_|Error::Internal)?;
                    format!("A request was already sent at {}. You'll get an email when 2FA is reset.",at.strftime("%Y-%m-%d %H:%M UTC"))
                };
                challenge_card(db, &app,&site,&token,&submission.method,&message,"").await
            }
            "verify" => match app
                .user
                .portal_complete_sign_in(db, &token, &submission.csrf, &submission.method, &submission.code)
                .await?
            {
                Some(session) => {
                    let mut response = admitted(db, &app, &headers, peer, &session).await?;
                    response
                        .headers_mut()
                        .append(header::SET_COOKIE, pending_cookie("", false)?);
                    Ok(response)
                }
                None => {
                    challenge_card(db,
                        &app,
                        &site,
                        &token,
                        &submission.method,
                        "",
                        "The code was not accepted. Check it or wait if too many attempts were made.",
                    )
                    .await
                }
            },
            _ => Err(Error::Invalid.into()),
        }
    }
    .await;
    match result {
        // A forged CSRF value or an ended pending sign-in is not the
        // customer's mistake to read about: the sign-in card starts over.
        Err(error) if matches!(error.0, Error::Forbidden | Error::Unauthorized) => pending_ended(),
        other => other,
    }
}

/// A customer's fresh portal session goes into the browser: the session the
/// cookie held before ends, the new one is described with its sender, and
/// the cookies are set; the customer lands on the portal home.
async fn admitted(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    session: &bilibi_user::Login,
) -> Result<Response, HttpError> {
    let previous = match portal::token(headers) {
        Ok(token) => portal::session(db, app, &token)
            .await
            .ok()
            .map(|portal| (token, portal)),
        Err(_) => None,
    };
    let client = db.get_mut().await.map_err(Error::from)?;
    if let Some((previous, portal)) = previous {
        let scope = portal.scope();
        let mut tx = app
            .mutations
            .begin(client, scope.mutation_context("session.sign_out"))
            .await?;
        app.security
            .sessions
            .delete(&mut tx, scope, &previous)
            .await?;
        tx.commit().await?;
    }
    // The portal has no Your sessions page, so a customer gets no
    // new-device email; the sign-in is still recorded.
    let _new_device = app
        .security
        .sessions
        .describe(
            &**client,
            &session.token,
            api::client_address(peer.map(|Extension(ConnectInfo(peer))| peer), headers)
                .map(|ip| ip.to_string())
                .as_deref(),
            headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok()),
        )
        .await?;
    db.release();
    let mut response = Redirect::to(portal::HOME).into_response();
    let cookies = response.headers_mut();
    cookies.append(
        header::SET_COOKIE,
        cookie(portal::COOKIE, &session.token, 86_400)?,
    );
    Ok(response)
}

// ---- forgotten password ---------------------------------------------------------

fn forgot_card(
    site: &Site,
    email: &str,
    errors: Vec<String>,
    success: &str,
    status: StatusCode,
) -> Result<Response, HttpError> {
    let back = SIGN_IN.to_owned();
    let action = FORGOT.to_owned();
    let resend = errors.iter().any(|error| error == RESET_LINK_INVALID);
    let links = [PortalCardLink {
        id: "portal-forgot-back",
        href: &back,
        label: "Back to sign in",
    }];
    let mut summary = ErrorSummary::new("portal-forgot-errors").before("sending the link");
    let fields = vec![rendered(&email_field(
        &mut summary,
        "forgot",
        email,
        errors,
        true,
    ))?];
    card(
        Some(site),
        "Forgot password",
        &PortalForm {
            action: &action,
            id: "portal-forgot",
            heading: "Forgot your password?",
            intro: "",
            success,
            error: "",
            summary,
            fields,
            submit: if resend {
                "Send me a new link"
            } else {
                "Send reset link"
            },
            working: "Sending…",
            links: &links,
        },
        status,
    )
}
/// `GET /portal/forgot`.
pub async fn forgot_page(State(app): State<App>) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    forgot_card(&site, "", Vec::new(), "", StatusCode::OK)
}
#[derive(Deserialize)]
pub struct ForgotSubmission {
    #[serde(rename = "forgot[email]", default)]
    email: String,
}
/// `POST /portal/forgot`: the same answer whether or not the address
/// is one of this tenant's customers.
pub async fn forgot(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<ForgotSubmission>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let email = bounded(&submission.email);
    let errors = validate_email(&email);
    if !errors.is_empty() {
        return forgot_card(&site, &email, errors, "", StatusCode::UNPROCESSABLE_ENTITY);
    }
    if !recovery_allowed(db, &app, &headers, peer.as_ref()).await? {
        return forgot_card(
            &site,
            &email,
            vec![RECOVERY_THROTTLED.into()],
            "",
            StatusCode::TOO_MANY_REQUESTS,
        );
    }
    match app
        .user
        .request_portal_password_reset(
            db,
            site.tenant,
            &app.public_origin(&headers).ok_or(Error::NotFound)?,
            &email,
        )
        .await
    {
        Ok(()) | Err(CredentialError::Other(Error::Invalid)) => {
            forgot_card(&site, &email, Vec::new(), RESET_REQUESTED, StatusCode::OK)
        }
        Err(CredentialError::Other(error)) => Err(error.into()),
        Err(_) => Err(Error::Internal.into()),
    }
}

// ---- reset ----------------------------------------------------------------------

struct ResetCard<'a> {
    email: &'a str,
    email_errors: Vec<String>,
    password_errors: Vec<String>,
    confirmation_errors: Vec<String>,
}
fn reset_card(site: &Site, form: ResetCard<'_>, status: StatusCode) -> Result<Response, HttpError> {
    let back = SIGN_IN.to_owned();
    let links = [PortalCardLink {
        id: "portal-reset-back",
        href: &back,
        label: "Back to sign in",
    }];
    let mut summary = ErrorSummary::new("portal-reset-errors").before("resetting your password");
    let fields = vec![
        rendered(&email_field(
            &mut summary,
            "reset",
            form.email,
            form.email_errors,
            true,
        ))?,
        rendered(&new_password(
            &mut summary,
            "reset",
            "password",
            "New password",
            form.password_errors,
        ))?,
        rendered(&new_password(
            &mut summary,
            "reset",
            "password_confirmation",
            "Confirm new password",
            form.confirmation_errors,
        ))?,
    ];
    card(
        Some(site),
        "Reset password",
        &PortalForm {
            action: "",
            id: "portal-reset",
            heading: "Reset your password",
            intro: "",
            success: "",
            error: "",
            summary,
            fields,
            submit: "Reset password",
            working: "Resetting…",
            links: &links,
        },
        status,
    )
}
fn reset_unavailable(site: &Site, email: &str, status: StatusCode) -> Result<Response, HttpError> {
    forgot_card(site, email, vec![RESET_LINK_INVALID.into()], "", status)
}

/// `GET /portal/reset/{token}`: from the emailed link.
pub async fn reset_page(
    State(app): State<App>,
    Path(token): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let email = bounded(query.get("email").map(String::as_str).unwrap_or(""));
    if !app
        .user
        .portal_reset_link_valid(db, site.tenant, &email, &token)
        .await?
    {
        return reset_unavailable(&site, &email, StatusCode::OK);
    }
    reset_card(
        &site,
        ResetCard {
            email: &email,
            email_errors: Vec::new(),
            password_errors: Vec::new(),
            confirmation_errors: Vec::new(),
        },
        StatusCode::OK,
    )
}
#[derive(Deserialize)]
pub struct ResetSubmission {
    #[serde(rename = "reset[email]", default)]
    email: String,
    #[serde(rename = "reset[password]", default)]
    password: String,
    #[serde(rename = "reset[password_confirmation]", default)]
    password_confirmation: String,
}
/// `POST /portal/reset/{token}`: redeems the link among this tenant's
/// customers only, then sends the customer to sign in.
pub async fn reset(
    State(app): State<App>,
    headers: HeaderMap,
    Path(token): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<ResetSubmission>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let email = bounded(&submission.email);
    let mut form = ResetCard {
        email: &email,
        email_errors: validate_email(&email),
        password_errors: validate_new_password(&submission.password),
        confirmation_errors: validate_confirmation(
            &submission.password_confirmation,
            &submission.password,
        ),
    };
    let redisplay = if !(form.email_errors.is_empty()
        && form.password_errors.is_empty()
        && form.confirmation_errors.is_empty())
    {
        Some(StatusCode::UNPROCESSABLE_ENTITY)
    } else if !recovery_allowed(db, &app, &headers, peer.as_ref()).await? {
        form.email_errors = vec![RECOVERY_THROTTLED.into()];
        Some(StatusCode::TOO_MANY_REQUESTS)
    } else {
        None
    };
    if let Some(status) = redisplay {
        if !app
            .user
            .portal_reset_link_valid(db, site.tenant, &email, &token)
            .await?
        {
            return reset_unavailable(&site, &email, status);
        }
        return reset_card(&site, form, status);
    }
    match app
        .user
        .portal_reset_password(db, site.tenant, &email, &token, &submission.password)
        .await
    {
        Ok(()) => Ok(Redirect::to(&format!("{SIGN_IN}?done=reset")).into_response()),
        Err(CredentialError::InvalidOrExpiredToken) => {
            reset_unavailable(&site, &email, StatusCode::UNPROCESSABLE_ENTITY)
        }
        Err(CredentialError::Policy(violation)) => {
            form.password_errors = vec![violation.to_string()];
            reset_card(&site, form, StatusCode::UNPROCESSABLE_ENTITY)
        }
        Err(CredentialError::Other(error)) => Err(error.into()),
        Err(_) => Err(Error::Internal.into()),
    }
}

// ---- invitation -----------------------------------------------------------------

struct AcceptCard<'a> {
    email: &'a str,
    name: &'a str,
    name_errors: Vec<String>,
    password_errors: Vec<String>,
    confirmation_errors: Vec<String>,
    error: &'a str,
}
fn accept_card(
    site: &Site,
    form: AcceptCard<'_>,
    status: StatusCode,
) -> Result<Response, HttpError> {
    let intro = format!(
        "Choose a password to finish setting up your account. You will sign in with {}.",
        form.email
    );
    let mut summary = ErrorSummary::new("portal-accept-errors").before("creating your account");
    let fields = vec![
        rendered(
            &Field::in_form("accept", "name")
                .id("accept-name")
                .label("Your name")
                .value(form.name)
                .errors(field_errors(
                    &mut summary,
                    "accept-name",
                    "Your name",
                    form.name_errors,
                ))
                .autocomplete("name")
                .required(),
        )?,
        rendered(&new_password(
            &mut summary,
            "accept",
            "password",
            "Password",
            form.password_errors,
        ))?,
        rendered(&new_password(
            &mut summary,
            "accept",
            "password_confirmation",
            "Confirm password",
            form.confirmation_errors,
        ))?,
    ];
    card(
        Some(site),
        "Accept invitation",
        &PortalForm {
            action: "",
            id: "portal-accept",
            heading: "Set up your account",
            intro: &intro,
            success: "",
            error: form.error,
            summary,
            fields,
            submit: "Create account",
            working: "Creating…",
            links: &[],
        },
        status,
    )
}
fn invitation_invalid(site: &Site, address_taken: bool) -> Result<Response, HttpError> {
    let sign_in = SIGN_IN.to_owned();
    let links = [PortalCardLink {
        id: "portal-accept-sign-in",
        href: &sign_in,
        label: "Go to sign in",
    }];
    card(
        Some(site),
        "Accept invitation",
        &PortalForm {
            action: "",
            id: "portal-accept-invalid",
            heading: "Set up your account",
            intro: "",
            success: "",
            error: if address_taken {
                ACCOUNT_EXISTS
            } else {
                INVITATION_INVALID
            },
            summary: ErrorSummary::default(),
            fields: Vec::new(),
            submit: "",
            working: "",
            links: &links,
        },
        if address_taken {
            StatusCode::CONFLICT
        } else {
            StatusCode::NOT_FOUND
        },
    )
}
/// `GET /portal/accept/{token}`: the invitation's card, while its link
/// is open.
pub async fn accept_page(
    State(app): State<App>,
    Path(token): Path<String>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let Some(invitation) = access(&app)?
        .open_invitation(db, &app.public_scope()?, &token)
        .await?
    else {
        return invitation_invalid(&site, false);
    };
    accept_card(
        &site,
        AcceptCard {
            email: &invitation.email,
            name: &invitation.name,
            name_errors: Vec::new(),
            password_errors: Vec::new(),
            confirmation_errors: Vec::new(),
            error: "",
        },
        StatusCode::OK,
    )
}
#[derive(Deserialize)]
pub struct AcceptSubmission {
    #[serde(rename = "accept[name]", default)]
    name: String,
    #[serde(rename = "accept[password]", default)]
    password: String,
    #[serde(rename = "accept[password_confirmation]", default)]
    password_confirmation: String,
}
/// `POST /portal/accept/{token}`: Core Portal redeems the
/// invitation; the customer then signs in.
pub async fn accept(
    State(app): State<App>,
    headers: HeaderMap,
    Path(token): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<AcceptSubmission>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let Some(site) = site(db, &app).await? else {
        return unknown_site();
    };
    let access = access(&app)?;
    let Some(invitation) = access
        .open_invitation(db, &app.public_scope()?, &token)
        .await?
    else {
        return invitation_invalid(&site, false);
    };
    let name = submission.name.trim().chars().take(255).collect::<String>();
    let mut form = AcceptCard {
        email: &invitation.email,
        name: &name,
        name_errors: validate_required(&name),
        password_errors: validate_new_password(&submission.password),
        confirmation_errors: validate_confirmation(
            &submission.password_confirmation,
            &submission.password,
        ),
        error: "",
    };
    if !(form.name_errors.is_empty()
        && form.password_errors.is_empty()
        && form.confirmation_errors.is_empty())
    {
        return accept_card(&site, form, StatusCode::UNPROCESSABLE_ENTITY);
    }
    match access
        .accept(
            db,
            &app.public_scope()?,
            &token,
            &name,
            &submission.password,
        )
        .await
    {
        Ok(()) => {
            // The customer is signed in with the password just chosen, through
            // the same proof as the sign-in form (standing, the tenant's
            // second-step policy). When that cannot finish here, the account
            // still exists and the customer signs in on the next page.
            match app
                .user
                .portal_login(db, site.tenant, &invitation.email, &submission.password)
                .await
            {
                Ok(session) if !session.pending => {
                    return admitted(db, &app, &headers, peer, &session).await;
                }
                Ok(session) => {
                    app.user
                        .portal_cancel_sign_in(db, &session.token, &session.csrf)
                        .await?;
                }
                Err(CredentialError::Other(error)) => return Err(error.into()),
                Err(_) => {}
            }
            let response = Redirect::to(&format!("{SIGN_IN}?done=accepted")).into_response();
            Ok(response)
        }
        Err(AcceptError::Link) => invitation_invalid(&site, false),
        Err(AcceptError::Taken) => invitation_invalid(&site, true),
        Err(AcceptError::Fields(errors)) => {
            for error in errors {
                match error.field {
                    "name" => form.name_errors.push(error.message),
                    "password" => form.password_errors.push(error.message),
                    _ => form.error = INVITATION_INVALID,
                }
            }
            accept_card(&site, form, StatusCode::UNPROCESSABLE_ENTITY)
        }
        Err(AcceptError::Other(error)) => Err(error.into()),
    }
}

// ---- requests for an account (issue 137, behaviour 7) ---------------------------

/// The one answer a request gets, whether or not the address is known.
const REQUESTED: &str = "Check your inbox for the original confirmation link.";

struct RegisterCard<'a> {
    name: &'a str,
    email: &'a str,
    company: &'a str,
    name_errors: Vec<String>,
    email_errors: Vec<String>,
    company_errors: Vec<String>,
    success: &'a str,
}
fn register_card(
    site: &Site,
    form: RegisterCard<'_>,
    status: StatusCode,
) -> Result<Response, HttpError> {
    let back = SIGN_IN.to_owned();
    let links = [PortalCardLink {
        id: "portal-register-back",
        href: &back,
        label: "Back to sign in",
    }];
    let mut summary = ErrorSummary::new("portal-register-errors").before("sending your request");
    let fields = if form.success.is_empty() {
        vec![
            rendered(
                &Field::in_form("register", "name")
                    .id("register-name")
                    .label("Your name")
                    .value(form.name)
                    .errors(field_errors(
                        &mut summary,
                        "register-name",
                        "Your name",
                        form.name_errors,
                    ))
                    .autocomplete("name")
                    .required(),
            )?,
            rendered(&email_field(
                &mut summary,
                "register",
                form.email,
                form.email_errors,
                false,
            ))?,
            rendered(
                &Field::in_form("register", "company_name")
                    .id("register-company-name")
                    .label("Company (optional)")
                    .value(form.company)
                    .errors(field_errors(
                        &mut summary,
                        "register-company-name",
                        "Company",
                        form.company_errors,
                    ))
                    .autocomplete("organization")
                    .hint("Leave empty if you are a private customer."),
            )?,
        ]
    } else {
        Vec::new()
    };
    card(
        Some(site),
        "Request an account",
        &PortalForm {
            action: "",
            id: "portal-register",
            heading: "Request an account",
            intro: if form.success.is_empty() {
                "We confirm your email address, then review your request."
            } else {
                ""
            },
            success: form.success,
            error: "",
            summary,
            fields,
            submit: "Request an account",
            working: "Sending…",
            links: &links,
        },
        status,
    )
}
/// `GET /portal/register`: 404 unless the portal is on and takes
/// requests.
pub async fn register_page(State(app): State<App>) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(site) = access(&app)?
        .registration_site(db, &app.public_scope()?)
        .await?
    else {
        return unknown_site();
    };
    register_card(
        &site,
        RegisterCard {
            name: "",
            email: "",
            company: "",
            name_errors: Vec::new(),
            email_errors: Vec::new(),
            company_errors: Vec::new(),
            success: "",
        },
        StatusCode::OK,
    )
}
#[derive(Deserialize)]
pub struct RegisterSubmission {
    #[serde(rename = "register[name]", default)]
    name: String,
    #[serde(rename = "register[email]", default)]
    email: String,
    #[serde(rename = "register[company_name]", default)]
    company_name: String,
}
/// `POST /portal/register`: takes the request and emails its
/// confirmation link; the answer is the same for known and unknown
/// addresses. Core Portal applies its own shared registration limits before
/// it writes a request or sends mail.
pub async fn register(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<RegisterSubmission>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let access = access(&app)?;
    let Some(site) = access.registration_site(db, &app.public_scope()?).await? else {
        return unknown_site();
    };
    let (name, email, company) = (
        bounded(&submission.name),
        bounded(&submission.email),
        bounded(&submission.company_name),
    );
    let mut form = RegisterCard {
        name: &name,
        email: &email,
        company: &company,
        name_errors: validate_required(&name),
        email_errors: validate_email(&email),
        company_errors: Vec::new(),
        success: "",
    };
    if !(form.name_errors.is_empty() && form.email_errors.is_empty()) {
        return register_card(&site, form, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // Counted per network, as the edge limiters key a sender.
    let sender = api::sender_key(api::client_address(
        peer.as_ref().map(|Extension(ConnectInfo(peer))| *peer),
        &headers,
    ));
    match access
        .register(db, &app.public_scope()?, &name, &email, &company, &sender)
        .await
    {
        Ok(()) => {
            form.success = REQUESTED;
            register_card(&site, form, StatusCode::OK)
        }
        Err(RegisterError::Closed) => unknown_site(),
        Err(RegisterError::Fields(errors)) => {
            for error in errors {
                match error.field {
                    "name" => form.name_errors.push(error.message),
                    "company_name" => form.company_errors.push(error.message),
                    _ => form.email_errors.push(error.message),
                }
            }
            register_card(&site, form, StatusCode::UNPROCESSABLE_ENTITY)
        }
        Err(RegisterError::Other(error)) => Err(error.into()),
    }
}

fn verify_card(site: &Site, open: bool, done: bool) -> Result<Response, HttpError> {
    let mut links = Vec::new();
    if !open && !done && site.registration {
        links.push(PortalCardLink {
            id: "portal-verify-register",
            href: REGISTER,
            label: "Request an account",
        });
    }
    links.push(PortalCardLink {
        id: "portal-verify-back",
        href: SIGN_IN,
        label: "Back to sign in",
    });
    let (error, success, status) = match (open, done) {
        (_, true) => (
            "",
            "Your email address is confirmed. We review your request and email you when it is approved.",
            StatusCode::OK,
        ),
        (true, false) => ("", "", StatusCode::OK),
        (false, false) => (
            "This confirmation link is no longer available.",
            "",
            StatusCode::NOT_FOUND,
        ),
    };
    card(
        Some(site),
        "Confirm your request",
        &PortalForm {
            action: "",
            id: "portal-verify",
            heading: "Confirm your request",
            intro: if open && !done {
                "Confirm that this email address is yours to send your request for review."
            } else {
                ""
            },
            success,
            error,
            summary: ErrorSummary::default(),
            // A button, not the link alone: a mail scanner that opens links
            // must not confirm a request.
            fields: if open && !done {
                vec![Html::EMPTY]
            } else {
                Vec::new()
            },
            submit: "Confirm my email address",
            working: "Confirming…",
            links: &links,
        },
        status,
    )
}
/// `GET /portal/verify/{token}`: the confirmation button, while the
/// link is open.
pub async fn verify_page(
    State(app): State<App>,
    Path(token): Path<String>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let access = access(&app)?;
    let Some(site) = access.registration_site(db, &app.public_scope()?).await? else {
        return unknown_site();
    };
    let open = access
        .verification_open(db, &app.public_scope()?, &token)
        .await?;
    verify_card(&site, open, false)
}
/// `POST /portal/verify/{token}`: confirms the request's address; it
/// then waits for staff.
pub async fn verify(
    State(app): State<App>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let access = access(&app)?;
    let Some(site) = access.registration_site(db, &app.public_scope()?).await? else {
        return unknown_site();
    };
    let verified = access.verify(db, &app.public_scope()?, &token).await?;
    verify_card(&site, verified, verified)
}
