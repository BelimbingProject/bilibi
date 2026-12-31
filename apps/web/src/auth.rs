//! The anonymous credential pages: sign-in (the homepage),
//! forgotten password and reset. These pages are plain forms here: a
//! POST re-renders the card with its errors, and a completed step redirects
//! with a one-shot flash cookie that names a message, never carries one. The
//! address alone names the account; a right credential on a frozen account
//! (archived company, no live workspace identity) is told so above the form.
//! Sign-in attempts are limited per sender
//! here (the OAuth/MCP throttle) and per account in Core User (`sign_in`):
//! wrong passwords lock an account's sign-in for a growing while, answered
//! like a wrong password. The limits are operator settings.
use crate::{api, document_titled, origin, token, App, HttpError};
use askama::Template;
use axum::{
    extract::{ConnectInfo, Extension, Form, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_ui::{
    AuthLayout, FlashMap, ForgotForm, ForgotPasswordPage, Html, InvitationForm, InvitationPage,
    InvitationResultPage, LoginForm, LoginPage, LoginWorkspace, ResetForm, ResetPasswordPage,
    COMPANY_ARCHIVED, CREDENTIALS_REJECTED, RESET_LINK_INVALID, RESET_REQUESTED, SIGN_IN_THROTTLED,
    WORKSPACE_UNAVAILABLE,
};
use bilibi_user::{password::check_policy, CredentialError, InvitationError};
use serde::Deserialize;
use std::{collections::HashMap, net::SocketAddr};

const PASSWORD_RESET_AND_AI_DISCONNECTED: &str =
    "Your password has been reset. Sign in with the new one.";

const BLANK: &str = "can't be blank";
const EMAIL_FORMAT: &str = "must be a valid email address";
const CONFIRMATION_MISMATCH: &str = "Type the same password again.";
/// Where a signed-in visitor to a credential page is sent: the dashboard.
const WORKSPACE: &str = "/dashboard";

/// The one-shot flash cookie carries one of these keys; the sign-in page maps
/// the key to its copy and clears the cookie. Free text never travels in it.
const FLASH_COOKIE: &str = "bilibi_flash";
/// Short-lived browser binding for the protected page a sign-in should resume.
const RETURN_COOKIE: &str = "bilibi_return";
/// Set by an explicit sign-out for [`RETURN_SECONDS`], or until the next
/// sign-in. A page asked for meanwhile (another tab, Back) is not kept for
/// whoever comes next.
const SIGNED_OUT_COOKIE: &str = "bilibi_signed_out";
/// How long the browser keeps a return page, and a sign-out refuses a new one.
const RETURN_SECONDS: u32 = 600;
pub const FLASH_RESET: &str = "reset";
pub const FLASH_EXPIRED: &str = "expired";
const FLASH_KEYS: [&str; 2] = [FLASH_RESET, FLASH_EXPIRED];

/// Record pages whose missing record sends the visitor back to the list with
/// an error flash:
/// (flash key, record route, list route, message). A route not listed here
/// answers its missing record with the 404 page.
const MISSING_RECORDS: [(&str, &str, &str, &str); 8] = [
    (
        "exchange-missing",
        "/system/api-exchanges/{id}",
        "/system/api-exchanges",
        "Exchange unavailable: not_found.",
    ),
    (
        "role-missing",
        "/authz/roles/{id}",
        "/authz/roles",
        "That role does not exist in this tenant.",
    ),
    (
        "company-missing",
        "/companies/{id}",
        "/companies",
        "That company does not exist in this workspace.",
    ),
    (
        "company-departments-missing",
        "/companies/{id}/departments",
        "/companies",
        "Company not found.",
    ),
    (
        "company-relationships-missing",
        "/companies/{id}/relationships",
        "/companies",
        "Company not found.",
    ),
    (
        "person-missing",
        "/contacts/{id}",
        "/contacts",
        "Contact not found.",
    ),
    (
        "user-missing",
        "/users/{id}",
        "/users",
        "That user does not exist in this workspace.",
    ),
    (
        "address-missing",
        "/addresses/{id}",
        "/addresses",
        "Address not found.",
    ),
];

/// Refusals a host action lands with on another page: (flash key, message).
pub const IMPERSONATE_FORBIDDEN: &str = "impersonate-forbidden";
pub const IMPERSONATE_NESTED: &str = "impersonate-nested";
pub const IMPERSONATE_SELF: &str = "impersonate-self";
pub const IMPERSONATE_MISSING: &str = "impersonate-missing";
pub const IMPERSONATE_UNABLE: &str = "impersonate-unable";
pub const IMPERSONATE_OUTRANKED: &str = "impersonate-outranked";
/// The company switcher was sent a company the account does not reach.
pub const COMPANY_UNAVAILABLE: &str = "company-unavailable";
pub const TENANT_UNAVAILABLE: &str = "tenant-unavailable";
pub const TENANT_ENTRY_POLICY: &str = "tenant-entry-policy";
const ACTION_REFUSALS: [(&str, &str); 9] = [
    (
        IMPERSONATE_FORBIDDEN,
        "You do not have access to that action.",
    ),
    (
        IMPERSONATE_NESTED,
        "Cannot impersonate while impersonating.",
    ),
    (IMPERSONATE_SELF, "You cannot impersonate yourself."),
    (
        IMPERSONATE_MISSING,
        "Unable to find that user in this workspace.",
    ),
    (IMPERSONATE_UNABLE, "Unable to impersonate that user."),
    (
        IMPERSONATE_OUTRANKED,
        "You cannot impersonate someone who has permissions you do not have.",
    ),
    (COMPANY_UNAVAILABLE, "That company is not available to you."),
    (TENANT_UNAVAILABLE, "That tenant is not available to you."),
    (
        TENANT_ENTRY_POLICY,
        "That tenant needs a second factor you have not set up. Ask its administrator for help.",
    ),
];

/// Whether this request is the browser's own navigation. A method link's
/// fetch follows the redirect itself (`Sec-Fetch-Dest: empty`) before it
/// navigates, so only the navigation shows, and spends, a waiting flash.
pub fn navigating(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-dest")
        .and_then(|value| value.to_str().ok())
        != Some("empty")
}

/// The redirect for a missing record of `route`, when it has a list to return to.
/// A non-numeric `{id}` on a numeric record route (for example a removed static
/// sub-path that fell through to `/companies/{id}`) is not a missing record and
/// answers with 404 directly.
pub fn missing_record_redirect(
    app: &App,
    route: &str,
    path: &std::collections::HashMap<String, String>,
) -> Option<Response> {
    let (key, _, list, _) = MISSING_RECORDS.iter().find(|row| row.1 == route)?;
    if route != "/system/api-exchanges/{id}"
        && path
            .get("id")
            .is_some_and(|id| !id.parse::<i64>().is_ok_and(|n| n > 0))
    {
        return None;
    }
    let mut response = Redirect::to(list).into_response();
    set_flash(app, &mut response, key);
    Some(response)
}

/// The error waiting for this visitor from a missing-record redirect or a
/// refused host action.
pub fn waiting_flash(headers: &HeaderMap) -> Option<&'static str> {
    if !navigating(headers) {
        return None;
    }
    let value = cookie(headers, FLASH_COOKIE)?;
    MISSING_RECORDS
        .iter()
        .find(|row| row.0 == value)
        .map(|row| row.3)
        .or_else(|| {
            ACTION_REFUSALS
                .iter()
                .find(|row| row.0 == value)
                .map(|row| row.1)
        })
}

pub fn set_flash(app: &App, response: &mut Response, key: &'static str) {
    debug_assert!(
        FLASH_KEYS.contains(&key)
            || MISSING_RECORDS.iter().any(|row| row.0 == key)
            || ACTION_REFUSALS.iter().any(|row| row.0 == key)
    );
    let cookie = format!(
        "{FLASH_COOKIE}={key}; HttpOnly; SameSite=Lax; Path=/; Max-Age=60{}",
        secure(app)
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}
pub fn clear_flash(response: &mut Response) {
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static("bilibi_flash=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"),
    );
}
fn flash_key(headers: &HeaderMap) -> Option<&'static str> {
    if !navigating(headers) {
        return None;
    }
    let value = cookie(headers, FLASH_COOKIE)?;
    FLASH_KEYS.into_iter().find(|key| *key == value)
}
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())?
        .split(';')
        .find_map(|cookie| cookie.trim().strip_prefix(name)?.strip_prefix('='))
}
fn tenant_entry(headers: &HeaderMap) -> Option<i64> {
    cookie(headers, "bilibi_tenant_entry")?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}
pub(crate) fn set_tenant_entry(
    app: &App,
    response: &mut Response,
    tenant: i64,
) -> Result<(), Error> {
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "bilibi_tenant_entry={tenant}; HttpOnly; SameSite=Lax; Path=/; Max-Age=600{}",
            secure(app)
        ))
        .map_err(|_| Error::Internal)?,
    );
    Ok(())
}
fn clear_tenant_entry(response: &mut Response) {
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static("bilibi_tenant_entry=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"),
    );
}
pub(crate) fn secure(app: &App) -> &'static str {
    if app.origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    }
}

/// A signed-in visitor's proven scope, if the session cookie is still active.
async fn active_scope(db: &Db, app: &App, headers: &HeaderMap) -> Option<bilibi_security::Scope> {
    let token = token(headers).ok()?;
    app.security.guard(db, &token).await.ok()
}

/// A signed-in visitor is forwarded from every anonymous page.
async fn signed_in(db: &Db, app: &App, headers: &HeaderMap) -> bool {
    active_scope(db, app, headers).await.is_some()
}

/// Where an unauthenticated page request goes: the sign-in page, which says
/// the session expired only when a session cookie was presented.
pub fn sign_in_redirect(app: &App, had_credential: bool) -> Response {
    let mut response = Redirect::to("/").into_response();
    if had_credential {
        set_flash(app, &mut response, FLASH_EXPIRED);
    }
    response
}

/// Keep a same-origin GET address across sign-in. Shortly after a sign-out only
/// a link made for whoever signs in next is kept: an invitation to accept, or
/// an app's connection request to approve or refuse.
pub fn sign_in_redirect_to(
    app: &App,
    headers: &HeaderMap,
    had_credential: bool,
    return_to: Option<&str>,
) -> Response {
    let mut response = sign_in_redirect(app, had_credential);
    let signed_out = cookie(headers, SIGNED_OUT_COOKIE).is_some();
    let for_whoever_signs_in = |path: &str| {
        let page = path.split_once('?').map_or(path, |(page, _)| page);
        path.starts_with("/accept/") || matches!(page, "/oauth/device" | "/oauth/authorize")
    };
    if let Some(return_to) = return_to.filter(|path| !signed_out || for_whoever_signs_in(path)) {
        set_return(app, &mut response, Some(return_to));
    }
    response
}

pub(crate) fn set_return(app: &App, response: &mut Response, return_to: Option<&str>) {
    if let Some(return_to) = return_to.filter(|address| safe_return_to(app, address)) {
        let value = url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect::<String>();
        let cookie = format!(
            "{RETURN_COOKIE}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={RETURN_SECONDS}{}",
            secure(app)
        );
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    } else {
        clear_return(app, response);
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_once(input: &str) -> Result<Option<String>, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut changed = false;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                changed = true;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    if !changed {
        return Ok(None);
    }
    String::from_utf8(out).map(Some).map_err(|_| ())
}

fn contains_encoded_separator(value: &str) -> bool {
    value.as_bytes().windows(3).any(|window| {
        window[0] == b'%'
            && (window[1..].eq_ignore_ascii_case(b"2f") || window[1..].eq_ignore_ascii_case(b"5c"))
    })
}

fn safe_path_layer(path: &str) -> bool {
    !path.is_empty()
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !contains_encoded_separator(path)
}

fn safe_return_to(app: &App, address: &str) -> bool {
    if address.is_empty()
        || address.len() > 4096
        || !address.starts_with('/')
        || address.starts_with("//")
        || address.contains('\\')
        || address.chars().any(char::is_control)
    {
        return false;
    }
    let mut path = address
        .split(['?', '#'])
        .next()
        .unwrap_or(address)
        .to_owned();
    if !safe_path_layer(&path) {
        return false;
    }
    for _ in 0..8 {
        match percent_decode_once(&path) {
            Ok(Some(decoded)) => {
                if !safe_path_layer(&decoded) {
                    return false;
                }
                path = decoded;
            }
            Ok(None) => break,
            Err(()) => return false,
        }
    }
    if percent_decode_once(&path).is_err_and(|_| true)
        || matches!(percent_decode_once(&path), Ok(Some(_)))
    {
        return false;
    }
    if path == "/" || path == "/login" || path.starts_with("/login/") || path == "/logout" {
        return false;
    }
    let Ok(base) = url::Url::parse(&app.origin) else {
        return false;
    };
    base.join(address)
        .is_ok_and(|target| target.origin() == base.origin())
}

/// Validates a caller-supplied `?next=` return destination: must be a safe
/// same-origin relative path, never a credential link and never a sign-in
/// or sign-out route that would loop.
pub(crate) fn safe_next_return<'a>(app: &App, address: &'a str) -> Option<&'a str> {
    if !safe_return_to(app, address) {
        return None;
    }
    let path = address.split(['?', '#']).next().unwrap_or(address);
    if crate::credential_path(&app.credential_paths, path) {
        return None;
    }
    Some(address)
}

/// Builds `/login?next=<encoded>` for a safe, resumable GET/download return
/// address, or plain `/login` when the URI cannot be resumed via GET.
pub(crate) fn sign_in_href(app: &App, uri: &axum::http::Uri) -> std::borrow::Cow<'static, str> {
    let Some(target) = uri
        .path_and_query()
        .map(|value| value.as_str())
        .and_then(|value| safe_next_return(app, value))
        .filter(|value| crate::routes::has_get_or_download(app, value))
    else {
        return std::borrow::Cow::Borrowed("/login");
    };
    let encoded: String = url::form_urlencoded::byte_serialize(target.as_bytes()).collect();
    std::borrow::Cow::Owned(format!("/login?next={encoded}"))
}

fn return_destination(app: &App, headers: &HeaderMap) -> Option<String> {
    let raw = cookie(headers, RETURN_COOKIE)?;
    let pair = format!("return={raw}");
    let address = url::form_urlencoded::parse(pair.as_bytes())
        .find_map(|(key, value)| (key == "return").then(|| value.into_owned()))?;
    safe_return_to(app, &address).then_some(address)
}

fn clear_return(app: &App, response: &mut Response) {
    let cookie = format!(
        "{RETURN_COOKIE}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{}",
        secure(app)
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

/// Drops the return page at an explicit sign-out and refuses a stale one.
pub(crate) fn drop_return(app: &App, response: &mut Response) {
    clear_return(app, response);
    set_signed_out(app, response, true);
}

fn set_signed_out(app: &App, response: &mut Response, signed_out: bool) {
    let (value, age) = if signed_out {
        ("1", RETURN_SECONDS)
    } else {
        ("", 0)
    };
    let cookie = format!(
        "{SIGNED_OUT_COOKIE}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={age}{}",
        secure(app)
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

pub(crate) async fn card<T: Template>(
    db: &Db,
    app: &App,
    title: &str,
    card: T,
    workspace: Option<LoginWorkspace>,
    flash: FlashMap<'_>,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    let brand = app.branding.current(db).await;
    let body = AuthLayout {
        body: Html::render(&card).map_err(|_| Error::Internal)?,
        brand: &brand,
        workspace,
        flash,
    }
    .render()
    .map_err(|_| Error::Internal)?;
    let mut response = document_titled(title, &body, &brand)?.into_response();
    *response.status_mut() = status;
    Ok(response)
}

/// A completed local logout is a new document navigation. Refresh avoids
/// treating the provider destination as a cross-origin form submission under
/// form-action 'self'; the ordinary link remains usable without automatic navigation.
pub(crate) async fn provider_signed_out(
    db: &Db,
    app: &App,
    destination: &str,
) -> std::result::Result<Response, HttpError> {
    let link = bilibi_ui::Button {
        href: destination,
        body: Html::text("Continue signing out"),
        ..Default::default()
    };
    let mut body = Html::text("You are signed out. Continuing to your company's sign-out page.");
    body.push(&Html::render(&link).map_err(|_| Error::Internal)?);
    let mut response = card(
        db,
        app,
        "Signed out",
        bilibi_ui::Card {
            body,
            ..Default::default()
        },
        None,
        FlashMap::default(),
        StatusCode::OK,
    )
    .await?;
    response.headers_mut().insert(
        "refresh",
        HeaderValue::from_str(&format!("0;url={destination}")).map_err(|_| Error::Internal)?,
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}

// ---- validation, worded as the source changesets are --------------------

pub(crate) fn validate_email(value: &str) -> Vec<String> {
    if value.is_empty() {
        vec![BLANK.into()]
    } else if value.chars().any(char::is_whitespace)
        || value.len() > 254
        || !value
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
    {
        vec![EMAIL_FORMAT.into()]
    } else {
        Vec::new()
    }
}
pub(crate) fn validate_required(value: &str) -> Vec<String> {
    if value.is_empty() {
        vec![BLANK.into()]
    } else {
        Vec::new()
    }
}
pub(crate) fn validate_new_password(value: &str) -> Vec<String> {
    if value.is_empty() {
        return vec![BLANK.into()];
    }
    match check_policy(value) {
        Ok(()) => Vec::new(),
        Err(violation) => vec![violation.to_string()],
    }
}
pub(crate) fn validate_confirmation(value: &str, password: &str) -> Vec<String> {
    if value.is_empty() {
        vec![BLANK.into()]
    } else if value != password {
        vec![CONFIRMATION_MISMATCH.into()]
    } else {
        Vec::new()
    }
}
pub(crate) fn bounded(value: &str) -> String {
    value.trim().chars().take(254).collect()
}

/// Answer to a sender over its password recovery budget; it names no account.
pub(crate) const RECOVERY_THROTTLED: &str = "Too many requests. Wait a minute and try again.";
/// Whether this sender may make another forgotten-password or reset request
/// this minute (`user.recovery.per_sender_per_minute`, staff and portal
/// together), checked before the request reaches any password work: each
/// costs a hash even for an unknown address.
pub(crate) async fn recovery_allowed(
    db: &Db,
    app: &App,
    headers: &HeaderMap,
    peer: Option<&Extension<ConnectInfo<SocketAddr>>>,
) -> std::result::Result<bool, HttpError> {
    let address = api::client_address(peer.map(|Extension(ConnectInfo(peer))| *peer), headers);
    let per_minute = app.user.recovery_per_sender(db).await?;
    Ok(app.api.admit_person("recovery", address, per_minute))
}

// ---- sign-in -----------------------------------------------------------------

/// `/` and `/login`: the sign-in card, or the workspace for a signed-in visitor.
pub async fn home(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let raw_target = tenant_entry(&headers);
    let active = active_scope(db, &app, &headers).await;
    let signed_in = active.is_some();
    let target = raw_target.filter(|_| signed_in);
    if target.is_some() && query.contains_key("cancel-tenant-entry") {
        let mut response = Redirect::to(WORKSPACE).into_response();
        clear_tenant_entry(&mut response);
        return Ok(response);
    }
    let requested_next = query
        .get("next")
        .map(String::as_str)
        .and_then(|value| safe_next_return(&app, value));
    if target.is_none() {
        if let Some(scope) = active {
            let destination = match requested_next {
                Some(path)
                    if safe_return_to(&app, path)
                        && crate::routes::may_resume(db, &app, &scope, path).await =>
                {
                    path
                }
                _ => WORKSPACE,
            };
            return Ok(Redirect::to(destination).into_response());
        }
    }
    let key = flash_key(&headers);
    let mut form = LoginForm {
        session_expired: key == Some(FLASH_EXPIRED),
        reauthenticating: target.is_some(),
        next: requested_next.unwrap_or("").to_owned(),
        ..LoginForm::default()
    };
    if let Some(public) = query.get("sso") {
        form.sso_label = app.user.identity_label(db, public).await?;
        form.sso_public = public.clone();
    }
    if target.is_none() && form.sso_public.is_empty() {
        if let Some(email) = crate::seed::launcher_login(db, &app).await? {
            form.email = email.into();
        }
    }
    let flash = FlashMap {
        success: if key == Some(FLASH_RESET) {
            PASSWORD_RESET_AND_AI_DISCONNECTED
        } else {
            ""
        },
        ..FlashMap::default()
    };
    let mut response = login_card(db, &app, form, flash, StatusCode::OK).await?;
    if key.is_some() {
        clear_flash(&mut response);
    }
    if let Some(next) = requested_next {
        set_return(&app, &mut response, Some(next));
    } else if query.contains_key("next") {
        clear_return(&app, &mut response);
    }
    if raw_target.is_some() && !signed_in {
        clear_tenant_entry(&mut response);
    }
    Ok(response)
}
async fn login_card(
    db: &Db,
    app: &App,
    form: LoginForm,
    flash: FlashMap<'_>,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    card(
        db,
        app,
        "Sign in",
        LoginPage::new(&form).map_err(|_| Error::Internal)?,
        Some(login_workspace(db).await),
        flash,
        status,
    )
    .await
}
/// The installation company on the sign-in card. A failed lookup degrades
/// the line and is logged without failing the card.
async fn login_workspace(db: &Db) -> LoginWorkspace {
    let lookup = async {
        let client = db.get().await.map_err(Error::from)?;
        bilibi_company::platform_operator_company(&**client).await
    };
    match lookup.await {
        Ok(Some(company)) => LoginWorkspace::Ready(company.display_name),
        Ok(None) => LoginWorkspace::NotProvisioned,
        Err(error) => {
            bilibi_module_registry::server_log!(
                Warning,
                "warning: platform operator company lookup failed: {error:?}"
            );
            match error {
                Error::Database(_) | Error::Pool(_) => LoginWorkspace::DatabaseUnavailable,
                _ => LoginWorkspace::InvariantViolation,
            }
        }
    }
}
#[derive(Deserialize)]
pub struct LoginSubmission {
    #[serde(rename = "login[email]", default)]
    email: String,
    #[serde(rename = "login[password]", default)]
    password: String,
    #[serde(rename = "login[next]", default)]
    next: String,
}
pub async fn login(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<LoginSubmission>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let raw_target = tenant_entry(&headers);
    let signed_in = signed_in(db, &app, &headers).await;
    let target = raw_target.filter(|_| signed_in);
    let stale_target = raw_target.is_some() && !signed_in;
    let next_supplied = !submission.next.is_empty() || query.contains_key("next");
    let explicit_next = [
        submission.next.as_str(),
        query.get("next").map_or("", String::as_str),
    ]
    .into_iter()
    .find_map(|value| safe_next_return(&app, value));
    let finish_card = |mut response: Response| {
        if stale_target {
            clear_tenant_entry(&mut response);
        }
        response
    };
    let mut form = LoginForm {
        email: bounded(&submission.email),
        reauthenticating: target.is_some(),
        next: explicit_next.unwrap_or("").to_owned(),
        ..LoginForm::default()
    };
    if let Some(public) = query.get("sso") {
        form.sso_label = app.user.identity_label(db, public).await?;
        form.sso_public = public.clone();
    }
    form.email_errors = validate_email(&form.email);
    form.password_errors = validate_required(&submission.password);
    if !(form.email_errors.is_empty() && form.password_errors.is_empty()) {
        return Ok(finish_card(
            login_card(
                db,
                &app,
                form,
                FlashMap::default(),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await?,
        ));
    }
    // Per sender, before any account is looked at, so trying one password
    // across many accounts (or unknown ones) is bounded too. The OAuth and
    // MCP edges count apart, so their traffic cannot crowd sign-in out.
    let address = api::client_address(
        peer.as_ref().map(|Extension(ConnectInfo(peer))| *peer),
        &headers,
    );
    let per_minute = app.user.sign_in_per_sender(db).await?;
    if !app.api.admit_person("sign-in", address, per_minute) {
        form.form_error = SIGN_IN_THROTTLED.into();
        return Ok(finish_card(
            login_card(
                db,
                &app,
                form,
                FlashMap::default(),
                StatusCode::TOO_MANY_REQUESTS,
            )
            .await?,
        ));
    }
    let admission = match target {
        Some(target) => {
            app.user
                .login_to_tenant(db, target, &form.email, &submission.password)
                .await
        }
        None => app.user.login(db, &form.email, &submission.password).await,
    };
    match admission {
        Ok(session) if session.pending => {
            let mut response = Redirect::to("/login/challenge").into_response();
            set_pending(&app, &mut response, &session.token)?;
            if let Some(next) = explicit_next {
                set_return(&app, &mut response, Some(next));
            } else if next_supplied {
                clear_return(&app, &mut response);
            }
            // Keep the old session cookie during target-bound
            // reauthentication so admission can retire that exact session.
            // A normal sign-in has no old session to preserve.
            if target.is_none() {
                response.headers_mut().append(
                    header::SET_COOKIE,
                    HeaderValue::from_static(
                        "__Host-bilibi_session=; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=0",
                    ),
                );
                if stale_target {
                    clear_tenant_entry(&mut response);
                }
            }
            Ok(response)
        }
        Ok(session) => {
            let requested = if next_supplied {
                Some(explicit_next)
            } else {
                None
            };
            admitted(db, &app, &headers, peer, session, true, requested).await
        }

        Err(CredentialError::Rejected) => {
            // Reported twice over: the announced alert for
            // assistive technology and the email field's own error line.
            form.form_error = CREDENTIALS_REJECTED.into();
            form.email_errors = vec![CREDENTIALS_REJECTED.into()];
            Ok(finish_card(
                login_card(
                    db,
                    &app,
                    form,
                    FlashMap::default(),
                    StatusCode::UNAUTHORIZED,
                )
                .await?,
            ))
        }
        // A right credential on a frozen account: announced alone, so the
        // holder learns why.
        Err(CredentialError::CompanyArchived) => {
            form.form_error = COMPANY_ARCHIVED.into();
            Ok(finish_card(
                login_card(db, &app, form, FlashMap::default(), StatusCode::FORBIDDEN).await?,
            ))
        }
        Err(CredentialError::WorkspaceUnavailable) => {
            form.form_error = WORKSPACE_UNAVAILABLE.into();
            Ok(finish_card(
                login_card(db, &app, form, FlashMap::default(), StatusCode::FORBIDDEN).await?,
            ))
        }
        Err(error @ CredentialError::CompanySignInRequired) => {
            form.form_error = error.to_string();
            Ok(finish_card(
                login_card(db, &app, form, FlashMap::default(), StatusCode::FORBIDDEN).await?,
            ))
        }
        Err(CredentialError::Other(error)) => Err(error.into()),
        Err(_) => Err(Error::Internal.into()),
    }
}

const PENDING_COOKIE: &str = "bilibi_sign_in";
pub(crate) fn set_pending(
    app: &App,
    response: &mut Response,
    token: &str,
) -> std::result::Result<(), HttpError> {
    let value = format!(
        // The first-factor response can arrive through a cross-site OIDC
        // redirect chain. Lax lets the challenge GET receive its new cookie;
        // completion still requires the pending credential's own CSRF proof.
        "{PENDING_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/login/challenge{}",
        secure(app)
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&value).map_err(|_| Error::Internal)?,
    );
    Ok(())
}
fn clear_pending(app: &App, response: &mut Response) {
    let value = format!(
        "{PENDING_COOKIE}=; HttpOnly; SameSite=Lax; Path=/login/challenge; Max-Age=0{}",
        secure(app)
    );
    if let Ok(value) = HeaderValue::from_str(&value) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}
async fn admitted(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    session: bilibi_user::Login,
    resume: bool,
    explicit_next: Option<Option<&str>>,
) -> std::result::Result<Response, HttpError> {
    let new_scope = app.security.guard(db, &session.token).await?;
    let active_target = match tenant_entry(headers).filter(|_| resume) {
        Some(target) if signed_in(db, app, headers).await => Some(target),
        _ => None,
    };
    let mut tenant_switched = active_target.is_some();
    if let Some(target) = active_target {
        if new_scope.tenant() != target {
            return Err(Error::Forbidden.into());
        }
    }
    {
        // Release the connection before `landing_route` takes its own, or
        // concurrent logins can hold the whole pool while waiting for a second.
        let client = db.get().await.map_err(Error::from)?;
        let new_device = app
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
        // Sent in the background once the sign-in is recorded; it never fails
        // or delays the sign-in.
        if let Some(device) = new_device {
            app.user.alert_new_device(&session.token, device);
        }
    }
    if let Ok(old) = token(headers) {
        if !tenant_switched {
            if let Ok(previous) = app.security.guard(db, &old).await {
                tenant_switched = previous.tenant() != new_scope.tenant();
            }
        }
        app.user
            .retire_replaced_session(db, &old, &session.token)
            .await?;
    }
    let cookie = format!(
        "__Host-bilibi_session={}; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=86400",
        session.token
    );
    // The account's chosen landing page when it still may open it; else the
    // workspace. A return page this session cannot open falls back to it.
    let home = app
        .user
        .landing_route(db, &session.token)
        .await?
        .unwrap_or_else(|| WORKSPACE.to_owned());
    let requested_return = if resume {
        match explicit_next {
            Some(next) => next.map(str::to_owned),
            None => return_destination(app, headers),
        }
    } else {
        None
    }
    .filter(|path| safe_return_to(app, path));
    let destination = match requested_return {
        Some(path) if tenant_switched => {
            crate::shell::tenant_destination(db, app, &new_scope, Some(&path)).await
        }
        Some(path) if crate::routes::may_resume(db, app, &new_scope, &path).await => path,
        _ => home,
    };
    let destination = if safe_return_to(app, &destination) {
        destination
    } else {
        WORKSPACE.to_owned()
    };
    let mut response = Redirect::to(&destination).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| Error::Internal)?,
    );
    clear_pending(app, &mut response);
    clear_tenant_entry(&mut response);
    clear_return(app, &mut response);
    set_signed_out(app, &mut response, false);
    Ok(response)
}
fn pending_ended(app: &App) -> Response {
    let mut response = sign_in_redirect(app, true);
    clear_pending(app, &mut response);
    response
}
async fn challenge_card(
    db: &mut Db,
    app: &App,
    token: &str,
    method: &str,
    message: &str,
    error: &str,
) -> std::result::Result<Response, HttpError> {
    let pending = match app.user.pending_sign_in(db, token).await {
        Ok(pending) => pending,
        Err(Error::Unauthorized) => return Ok(pending_ended(app)),
        Err(error) => return Err(error.into()),
    };
    crate::page_compression::form_token(&pending.csrf);
    let methods = pending
        .methods
        .into_iter()
        .map(|m| bilibi_ui::ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
        .collect::<Vec<_>>();
    card(
        db,
        app,
        "Confirm sign-in",
        bilibi_ui::SignInChallengePage::new(
            &pending.csrf,
            &methods,
            method,
            message,
            error,
            pending.password_origin,
        )
        .map_err(|_| Error::Internal)?,
        None,
        FlashMap::default(),
        StatusCode::OK,
    )
    .await
}
pub async fn challenge_page(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(token) = cookie(&headers, PENDING_COOKIE) else {
        return Ok(pending_ended(&app));
    };
    challenge_card(
        db,
        &app,
        token,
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
pub async fn challenge(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<ChallengeSubmission>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let Some(token) = cookie(&headers, PENDING_COOKIE) else {
        return Ok(pending_ended(&app));
    };
    let result: std::result::Result<Response,HttpError> = async {
        match submission.action.as_str() {
            "cancel" => {
                app.user.cancel_sign_in(db, token,&submission.csrf).await?;
                let mut response = Redirect::to("/").into_response();
                clear_pending(&app,&mut response);
                Ok(response)
            }
            "start" => {
                let challenge = app.user.start_sign_in_challenge(db, token,&submission.csrf,&submission.method).await?;
                let mut message = match challenge.availability {
                    bilibi_base::step_up::Availability::Ready => "Enter the current code from your second factor.".to_owned(),
                    bilibi_base::step_up::Availability::RetryLater => "Wait before requesting another code.".to_owned(),
                    bilibi_base::step_up::Availability::Unavailable => "This method is unavailable. Choose another method or contact an administrator.".to_owned(),
                };
                if let Some(destination) = challenge.masked_destination { message.push_str(&format!(" Destination: {destination}.")); }
                if let Some(seconds) = challenge.retry_after_seconds { message.push_str(&format!(" Try again in {seconds} seconds.")); }
                challenge_card(db, &app,token,&submission.method,&message,"").await
            }
            "request_reset" => {
                let outcome=app.user.request_sign_in_two_factor_reset(db, token,&submission.csrf).await?;
                let message=if outcome.created {
                    format!("Request sent to {}. You'll get an email when 2FA is reset.",outcome.recipient)
                } else {
                    let at=jiff::Timestamp::try_from(outcome.requested_at).map_err(|_|Error::Internal)?;
                    format!("A request was already sent at {}. You'll get an email when 2FA is reset.",at.strftime("%Y-%m-%d %H:%M UTC"))
                };
                challenge_card(db, &app,token,&submission.method,&message,"").await
            }
            "verify" => match app.user.complete_sign_in(db, token,&submission.csrf,&submission.method,&submission.code).await? {
                Some(session) => admitted(db, &app, &headers, peer, session, true, None).await,
                None => challenge_card(db, &app,token,&submission.method,"","The code was not accepted. Check it or wait if too many attempts were made.").await,
            },
            _ => Err(Error::Invalid.into()),
        }
    }.await;
    match result {
        Err(HttpError(Error::Unauthorized, _)) => Ok(pending_ended(&app)),
        other => other,
    }
}

// ---- forgotten password ---------------------------------------------------------

pub async fn forgot_page(
    State(app): State<App>,
    headers: HeaderMap,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    if tenant_entry(&headers).is_none() && signed_in(db, &app, &headers).await {
        return Ok(Redirect::to(WORKSPACE).into_response());
    }
    forgot_card(db, &app, &ForgotForm::default(), StatusCode::OK).await
}
async fn forgot_card(
    db: &Db,
    app: &App,
    form: &ForgotForm,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    card(
        db,
        app,
        "Forgot password",
        ForgotPasswordPage::new(form).map_err(|_| Error::Internal)?,
        None,
        FlashMap::default(),
        status,
    )
    .await
}
#[derive(Deserialize)]
pub struct ForgotSubmission {
    #[serde(rename = "forgot[email]", default)]
    email: String,
}
pub async fn forgot(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<ForgotSubmission>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let mut form = ForgotForm {
        email: bounded(&submission.email),
        ..ForgotForm::default()
    };
    form.email_errors = validate_email(&form.email);
    if !form.email_errors.is_empty() {
        return forgot_card(db, &app, &form, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    if !recovery_allowed(db, &app, &headers, peer.as_ref()).await? {
        form.email_errors = vec![RECOVERY_THROTTLED.into()];
        return forgot_card(db, &app, &form, StatusCode::TOO_MANY_REQUESTS).await;
    }
    match app.user.request_password_reset(db, &form.email).await {
        // The confirmation is the same whether or not the account exists.
        Ok(()) | Err(CredentialError::Other(Error::Invalid)) => {
            let mailer = app
                .services
                .get::<bilibi_base::mail::Mailer>(bilibi_base::mail::SERVICE)
                .map_err(Error::from)?;
            let local = std::env::var_os("BILIBI_DEV_ASSETS").is_some()
                && app.instance(db).await?.role == bilibi_system_instance::Role::Dev;
            form.confirmation = if let Some(mailbox) = mailer.dev_mailbox().filter(|_| local) {
                format!(
                    "If the account exists, look for the reset email in {}.",
                    mailbox.dir().display()
                )
            } else {
                RESET_REQUESTED.into()
            };
            forgot_card(db, &app, &form, StatusCode::OK).await
        }
        Err(CredentialError::Other(error)) => Err(error.into()),
        Err(_) => Err(Error::Internal.into()),
    }
}

// ---- reset -------------------------------------------------------------------------

pub async fn reset_page(
    State(app): State<App>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    if tenant_entry(&headers).is_none() && signed_in(db, &app, &headers).await {
        return Ok(Redirect::to(WORKSPACE).into_response());
    }
    let form = ResetForm {
        email: bounded(query.get("email").map(String::as_str).unwrap_or("")),
        ..ResetForm::default()
    };
    if !app.user.reset_link_valid(db, &form.email, &token).await? {
        return reset_unavailable(db, &app, form.email, StatusCode::OK).await;
    }
    reset_card(db, &app, &form, StatusCode::OK).await
}
async fn reset_unavailable(
    db: &Db,
    app: &App,
    email: String,
    status: StatusCode,
) -> Result<Response, HttpError> {
    forgot_card(
        db,
        app,
        &ForgotForm {
            email,
            email_errors: vec![RESET_LINK_INVALID.into()],
            resend: true,
            ..ForgotForm::default()
        },
        status,
    )
    .await
}

async fn reset_card(
    db: &Db,
    app: &App,
    form: &ResetForm,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    card(
        db,
        app,
        "Reset password",
        ResetPasswordPage::new(form).map_err(|_| Error::Internal)?,
        None,
        FlashMap::default(),
        status,
    )
    .await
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
pub async fn reset(
    State(app): State<App>,
    headers: HeaderMap,
    Path(token): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<ResetSubmission>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let mut form = ResetForm {
        email: bounded(&submission.email),
        ..ResetForm::default()
    };
    form.email_errors = validate_email(&form.email);
    form.password_errors = validate_new_password(&submission.password);
    form.confirmation_errors =
        validate_confirmation(&submission.password_confirmation, &submission.password);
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
        if !app.user.reset_link_valid(db, &form.email, &token).await? {
            return reset_unavailable(db, &app, form.email, status).await;
        }
        return reset_card(db, &app, &form, status).await;
    }
    let outcome = app
        .user
        .reset_password(db, &form.email, &token, &submission.password)
        .await;
    match outcome {
        Ok(()) => {
            let mut response = Redirect::to("/").into_response();
            set_flash(&app, &mut response, FLASH_RESET);
            Ok(response)
        }
        Err(CredentialError::InvalidOrExpiredToken) => {
            reset_unavailable(db, &app, form.email, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(CredentialError::Policy(violation)) => {
            form.password_errors = vec![violation.to_string()];
            reset_card(db, &app, &form, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(CredentialError::Other(error)) => Err(error.into()),
        Err(_) => Err(Error::Internal.into()),
    }
}

// ---- tenant invitation -------------------------------------------------------------

async fn invitation_card(
    db: &Db,
    app: &App,
    form: &InvitationForm,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    card(
        db,
        app,
        "Join workspace",
        InvitationPage::new(form).map_err(|_| Error::Internal)?,
        None,
        FlashMap::default(),
        status,
    )
    .await
}

async fn invitation_result(
    db: &Db,
    app: &App,
    heading: &str,
    message: &str,
    href: &str,
    action: &str,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    card(
        db,
        app,
        heading,
        InvitationResultPage {
            heading,
            message,
            href,
            action,
            resend: false,
        },
        None,
        FlashMap::default(),
        status,
    )
    .await
}

async fn invitation_unavailable(
    db: &Db,
    app: &App,
    raw_token: &str,
) -> std::result::Result<Response, HttpError> {
    if !app
        .user
        .member_invitation_can_be_renewed(db, raw_token)
        .await?
    {
        return invitation_result(
            db,
            app,
            "Invitation unavailable",
            "This invitation link is no longer available. Contact the person who invited you.",
            "/",
            "Go to sign in",
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let href = format!("/accept/{raw_token}/resend");
    card(
        db,
        app,
        "Invitation unavailable",
        InvitationResultPage {
            heading: "Invitation unavailable",
            message: "This invitation link has expired.",
            href: &href,
            action: "Send me a new link",
            resend: true,
        },
        None,
        FlashMap::default(),
        StatusCode::OK,
    )
    .await
}

pub async fn resend_invitation(
    State(app): State<App>,
    headers: HeaderMap,
    Path(raw_token): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    if !recovery_allowed(db, &app, &headers, peer.as_ref()).await? {
        return invitation_result(
            db,
            &app,
            "Try again later",
            RECOVERY_THROTTLED,
            "/",
            "Go to sign in",
            StatusCode::TOO_MANY_REQUESTS,
        )
        .await;
    }
    app.user.resend_member_invitation(db, &raw_token).await?;
    invitation_result(db, &app, "Check your email", "If this invitation can be renewed, a new link has been sent. Otherwise, contact the person who invited you.", "/", "Go to sign in", StatusCode::OK).await
}

async fn invitation_scope(
    db: &Db,
    app: &App,
    headers: &HeaderMap,
) -> Option<bilibi_security::Scope> {
    let credential = token(headers).ok()?;
    app.security.guard(db, &credential).await.ok()
}

async fn dedicated_owner_sign_in(db: &Db, app: &App) -> std::result::Result<Response, HttpError> {
    invitation_result(
        db,
        app,
        "Use a separate email address",
        &InvitationError::DedicatedSignIn.to_string(),
        "/",
        "Go to sign in",
        StatusCode::CONFLICT,
    )
    .await
}

/// `GET /accept/{token}`: opens the emailed tenant invitation.
/// An existing account signs in first and returns to this exact link.
pub async fn invitation_page(
    State(app): State<App>,
    headers: HeaderMap,
    Path(raw_token): Path<String>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let invitation = match app.user.member_invitation(db, &raw_token).await {
        Ok(invitation) => invitation,
        Err(InvitationError::Link) => {
            return invitation_unavailable(db, &app, &raw_token).await;
        }
        Err(InvitationError::DedicatedSignIn) => return dedicated_owner_sign_in(db, &app).await,
        Err(InvitationError::Access(error)) => return Err(error.into()),
        Err(InvitationError::Validation(_)) => return Err(Error::Internal.into()),
    };
    let scope = invitation_scope(db, &app, &headers).await;
    if invitation.existing_sign_in && scope.is_none() {
        let back = format!("/accept/{raw_token}");
        return Ok(sign_in_redirect_to(
            &app,
            &headers,
            token(&headers).is_ok(),
            Some(&back),
        ));
    }
    invitation_card(
        db,
        &app,
        &InvitationForm {
            tenant_name: invitation.tenant_name,
            email: invitation.email,
            inviter_name: invitation.inviter_name,
            new_sign_in: !invitation.existing_sign_in,
            ..InvitationForm::default()
        },
        StatusCode::OK,
    )
    .await
}

#[derive(Deserialize)]
pub struct InvitationSubmission {
    #[serde(rename = "invitation[name]", default)]
    name: String,
    #[serde(rename = "invitation[password]", default)]
    password: String,
    #[serde(rename = "invitation[password_confirmation]", default)]
    password_confirmation: String,
}

/// What the sign-in card says when the password is saved but this request
/// could not open a session. A required second factor continues on the
/// challenge page instead, without asking for the password again.
const INVITATION_SIGN_IN: &str =
    "Your password is saved. Sign in with the email and password you just chose.";

/// `POST /accept/{token}`: joins with the current sign-in, or creates the
/// invited address's first sign-in with the chosen password and signs them in.
pub async fn accept_invitation(
    State(app): State<App>,
    headers: HeaderMap,
    Path(raw_token): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(submission): Form<InvitationSubmission>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    origin(&app, &headers)?;
    let invitation = match app.user.member_invitation(db, &raw_token).await {
        Ok(invitation) => invitation,
        Err(InvitationError::Link) => {
            return invitation_unavailable(db, &app, &raw_token).await;
        }
        Err(InvitationError::DedicatedSignIn) => return dedicated_owner_sign_in(db, &app).await,
        Err(InvitationError::Access(error)) => return Err(error.into()),
        Err(InvitationError::Validation(_)) => return Err(Error::Internal.into()),
    };
    let scope = invitation_scope(db, &app, &headers).await;
    if invitation.existing_sign_in && scope.is_none() {
        let back = format!("/accept/{raw_token}");
        return Ok(sign_in_redirect_to(
            &app,
            &headers,
            token(&headers).is_ok(),
            Some(&back),
        ));
    }
    let mut form = InvitationForm {
        tenant_name: invitation.tenant_name.clone(),
        email: invitation.email.clone(),
        inviter_name: invitation.inviter_name.clone(),
        new_sign_in: !invitation.existing_sign_in,
        name: submission.name.clone(),
        ..InvitationForm::default()
    };
    if form.new_sign_in {
        if let Err(errors) = app.user.validate_invitation_name(Some(&submission.name)) {
            form.name_errors = errors
                .into_iter()
                .map(|message| bilibi_ui::error_sentence("Your name", &message))
                .collect();
        }
        form.password_errors = validate_new_password(&submission.password);
        form.confirmation_errors =
            validate_confirmation(&submission.password_confirmation, &submission.password);
        if !(form.name_errors.is_empty()
            && form.password_errors.is_empty()
            && form.confirmation_errors.is_empty())
        {
            return invitation_card(db, &app, &form, StatusCode::UNPROCESSABLE_ENTITY).await;
        }
        let address = api::client_address(
            peer.as_ref().map(|Extension(ConnectInfo(peer))| *peer),
            &headers,
        );
        let limit = app.user.joins_per_sender(db).await?;
        if !app.api.admit_join(&invitation, address, limit) {
            form.form_error = "Your invitation is still valid. Try again in a minute.".into();
            let mut response =
                invitation_card(db, &app, &form, StatusCode::TOO_MANY_REQUESTS).await?;
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            return Ok(response);
        }
    }
    let accepted = if form.new_sign_in {
        app.user
            .accept_new_member_invitation_named_with_return(
                db,
                &raw_token,
                &submission.password,
                Some(&submission.name),
            )
            .await
            .map(|(_, email)| Some(email))
    } else {
        app.user
            .accept_member_invitation(db, scope.as_ref().expect("checked above"), &raw_token)
            .await
            .map(|_| None)
    };
    match accepted {
        Ok(Some(email)) => {
            // The link proved the address and the password was just set.
            // Land on home, whatever this browser was doing before.
            match app.user.login(db, &email, &submission.password).await {
                Ok(session) if !session.pending => {
                    admitted(db, &app, &headers, peer, session, false, None).await
                }
                Ok(session) => {
                    let mut response = Redirect::to("/login/challenge").into_response();
                    set_pending(&app, &mut response, &session.token)?;
                    clear_tenant_entry(&mut response);
                    clear_return(&app, &mut response);
                    response.headers_mut().append(
                        header::SET_COOKIE,
                        HeaderValue::from_static(
                            "__Host-bilibi_session=; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=0",
                        ),
                    );
                    Ok(response)
                }
                Err(CredentialError::Other(error)) => Err(error.into()),
                Err(error) => {
                    let (notice, status) = match error {
                        CredentialError::CompanySignInRequired
                        | CredentialError::WorkspaceUnavailable => {
                            (error.to_string(), StatusCode::FORBIDDEN)
                        }
                        _ => (INVITATION_SIGN_IN.into(), StatusCode::OK),
                    };
                    let mut response = login_card(
                        db,
                        &app,
                        LoginForm {
                            email,
                            notice,
                            ..LoginForm::default()
                        },
                        FlashMap::default(),
                        status,
                    )
                    .await?;
                    clear_tenant_entry(&mut response);
                    clear_return(&app, &mut response);
                    Ok(response)
                }
            }
        }
        Ok(None) => {
            invitation_result(
                db,
                &app,
                &format!("Joined {}", invitation.tenant_name),
                "The invitation is accepted. You can return to your workspace.",
                WORKSPACE,
                "Open workspace",
                StatusCode::OK,
            )
            .await
        }
        Err(InvitationError::Validation(errors)) => {
            for error in errors {
                match error.field {
                    "name" => form
                        .name_errors
                        .push(bilibi_ui::error_sentence("Your name", &error.message)),
                    "password" => form.password_errors.push(error.message),
                    _ => {}
                }
            }
            invitation_card(db, &app, &form, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(InvitationError::Link) => invitation_unavailable(db, &app, &raw_token).await,
        Err(InvitationError::DedicatedSignIn) => dedicated_owner_sign_in(db, &app).await,
        Err(InvitationError::Access(error)) => Err(error.into()),
    }
}

// Optional external credentials share the same anonymous host adapter and
// pending/admitted cookie handling as the password sign-in.
#[derive(Deserialize)]
pub struct SsoStart {
    #[serde(default)]
    purpose: String,
    #[serde(default)]
    back: String,
}
fn sso_browser(headers: &HeaderMap) -> &str {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.split(';')
                .find_map(|part| part.trim().strip_prefix("bilibi_sso="))
        })
        .unwrap_or("")
}
async fn sso_scope(
    db: &Db,
    app: &App,
    headers: &HeaderMap,
) -> Result<Option<bilibi_security::Scope>, HttpError> {
    let Ok(bearer) = token(headers) else {
        return Ok(None);
    };
    let client = db.get().await.map_err(Error::from)?;
    Ok(app.user.sessions.check(&**client, &bearer).await.ok())
}
pub async fn sso_start(
    State(app): State<App>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(form): Query<SsoStart>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let address = api::client_address(peer.map(|Extension(ConnectInfo(peer))| peer), &headers);
    if !app
        .api
        .admit_person("sso_start", address, api::oauth_limit(db, &app).await?)
    {
        return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
    }
    let purpose = match form.purpose.as_str() {
        "" | "sign_in" => bilibi_user::IdentityPurpose::SignIn,
        "link" => bilibi_user::IdentityPurpose::Link,
        "step_up" => bilibi_user::IdentityPurpose::StepUp,
        _ => return Err(Error::Invalid.into()),
    };
    let scope = sso_scope(db, &app, &headers).await?;
    if purpose != bilibi_user::IdentityPurpose::SignIn && scope.is_none() {
        return Err(Error::Unauthorized.into());
    }
    let start = app
        .user
        .begin_external_sign_in(db, &provider, purpose, scope.as_ref(), &form.back)
        .await?;
    let mut response = Redirect::to(&start.url).into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "bilibi_sso={}; HttpOnly; SameSite=Lax; Path=/login/sso; Max-Age=1800{}",
            start.browser_binding,
            secure(&app)
        ))
        .map_err(|_| Error::Internal)?,
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
pub async fn sso_callback(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let address = api::client_address(
        peer.as_ref().map(|Extension(ConnectInfo(peer))| *peer),
        &headers,
    );
    if !app
        .api
        .admit_person("sso_callback", address, api::oauth_limit(db, &app).await?)
    {
        return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
    }
    let scope = sso_scope(db, &app, &headers).await?;
    let outcome = app
        .user
        .finish_external_sign_in(
            db,
            query.get("state").map(String::as_str).unwrap_or(""),
            sso_browser(&headers),
            query.get("code").map(String::as_str).unwrap_or(""),
            scope.as_ref(),
        )
        .await;
    let mut response=match outcome{
        Ok(bilibi_user::IdentityOutcome::SignIn(login)) if login.pending=>{let mut response=Redirect::to("/login/challenge").into_response();set_pending(&app,&mut response,&login.token)?;response},
        Ok(bilibi_user::IdentityOutcome::SignIn(login))=>admitted(db, &app,&headers,peer,login,true,None).await?,
        Ok(bilibi_user::IdentityOutcome::Proof{code,back})=>{
            let secret=bilibi_ui::SecretInput::new("provider-proof","provider-proof","Confirmation code").label("Confirmation code").value(code).hint("Use this code once for the action you requested. It expires in two minutes.");
            let link=bilibi_ui::Button{href:&back,body:Html::text("Continue"),..Default::default()};
            let mut body=Html::render(&secret).map_err(|_|Error::Internal)?;body.push(&Html::render(&link).map_err(|_|Error::Internal)?);
            card(db, &app,"Security check",bilibi_ui::Card{body,..Default::default()},None,FlashMap::default(),StatusCode::OK).await?
        },
        Ok(bilibi_user::IdentityOutcome::Linked(back)|bilibi_user::IdentityOutcome::StepUp(back))=>Redirect::to(&back).into_response(),
        Err(_)=>login_card(db, &app,LoginForm{form_error:"Company sign-in was refused or expired. Start again, or ask your administrator for help.".into(),..LoginForm::default()},FlashMap::default(),StatusCode::UNAUTHORIZED).await?,
    };
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "bilibi_sso=; HttpOnly; SameSite=Lax; Path=/login/sso; Max-Age=0{}",
            secure(&app)
        ))
        .map_err(|_| Error::Internal)?,
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}
#[derive(Deserialize)]
pub struct LogoutDelivery {
    logout_token: String,
}
pub async fn sso_backchannel(
    State(app): State<App>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Form(delivery): Form<LogoutDelivery>,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let address = api::client_address(peer.map(|Extension(ConnectInfo(peer))| peer), &headers);
    match api::allowed(db, &app, "sso_backchannel", address).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    match app
        .user
        .external_backchannel_logout(db, &provider, &delivery.logout_token)
        .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}
