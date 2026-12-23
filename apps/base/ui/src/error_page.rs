//! The error documents: the production card for every failed page request
//! (one sentence and a way back) and, for debug builds only, the developer
//! page that explains an internal error (Phoenix's debug error page).
//! `error_card` is that card alone, for a signed-in staff page inside the
//! shell. `error_document` wraps it in the credential layout as a whole
//! document that links only the stylesheet, so a broken script or live
//! session cannot break a signed-out or non-page failure.
//!
//! Every card shows the HTTP status number beside its heading ("404 Page not
//! found"). The number is a render argument, never part of [`ErrorCopy`], so a
//! caller passes the status its response actually sends.
use crate::{AuthLayout, Brand, Html, NO_FLASH};
use askama::Template;
use std::borrow::Cow;

/// What a visitor is told about one status: the heading, the sentence and the
/// way back. `slug` names the DOM ids (`error-<slug>`, `error-<slug>-home`).
/// The status number is not here: the card takes the status its response
/// sends, so the number shown is always the number returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorCopy {
    pub slug: &'static str,
    pub heading: &'static str,
    pub message: Cow<'static, str>,
    pub action: &'static str,
    pub href: Cow<'static, str>,
}

impl ErrorCopy {
    /// Replaces the card's way-back target (for example, to attach `?next=` to
    /// `/login` on a genuine sign-in prompt).
    pub fn with_href(mut self, href: impl Into<Cow<'static, str>>) -> Self {
        self.href = href.into();
        self
    }
}

/// Names no product: an installation may carry its own brand.
const HOME: &str = "Return to the workspace";

/// The words for `status`. Internals never appear here: a production error
/// says that the page could not be shown and nothing more.
pub fn copy_for(status: u16) -> ErrorCopy {
    let (slug, heading, message): (&'static str, &'static str, Cow<'static, str>) = match status {
        400 => (
            "bad-request",
            "Request not understood",
            Cow::Borrowed("That request could not be processed. Check the address and try again."),
        ),
        401 => (
            "unauthorized",
            "Sign in required",
            Cow::Borrowed("Your session has ended. Sign in again to continue."),
        ),
        403 => (
            "forbidden",
            "Access denied",
            Cow::Owned(crate::forbidden("open this page")),
        ),
        404 => (
            "not-found",
            "Page not found",
            Cow::Borrowed("That address is not a page in this workspace."),
        ),
        405 => (
            "method-not-allowed",
            "Request not supported",
            Cow::Borrowed("That address does not accept this kind of request."),
        ),
        409 => (
            "conflict",
            "The record changed",
            Cow::Borrowed(crate::stale_record()),
        ),
        413 => (
            "too-large",
            "Request too large",
            Cow::Borrowed("That request was larger than this workspace accepts."),
        ),
        423 => (
            "file-held",
            "File not available",
            Cow::Borrowed("This file is being checked for malware, or it failed the check. Try again in a moment; if it stays unavailable, ask your administrator."),
        ),
        429 => (
            "rate-limited",
            "Too many requests",
            Cow::Borrowed("Slow down for a moment, then try again."),
        ),
        503 => (
            "temporarily-unavailable",
            "Temporarily unavailable",
            Cow::Borrowed("This request cannot be completed right now. Try again in a moment."),
        ),
        status if (400..500).contains(&status) => (
            "request-failed",
            "Request could not be completed",
            Cow::Borrowed("That request could not be completed. Check the address and try again."),
        ),
        _ => (
            "unavailable",
            "Something went wrong",
            Cow::Borrowed("This page could not be shown. Try again in a moment."),
        ),
    };
    let (action, href) = if status == 401 {
        ("Go to sign in", "/login")
    } else {
        (HOME, "/")
    };
    ErrorCopy {
        slug,
        heading,
        message,
        action,
        href: Cow::Borrowed(href),
    }
}

/// [`copy_for`] on a portal page (ADR 16): the same words, with the way back
/// into the portal instead of the staff application. `/portal` itself only
/// opens with a customer session, so a visitor without one (`signed_in`
/// false) is sent to the portal's sign-in instead of back to an address that
/// would fail again.
pub fn portal_copy_for(status: u16, signed_in: bool) -> ErrorCopy {
    let (action, href) = if status == 401 || !signed_in {
        ("Go to sign in", "/portal/sign-in")
    } else {
        ("Return to the portal", "/portal")
    };
    ErrorCopy {
        action,
        href: Cow::Borrowed(href),
        ..copy_for(status)
    }
}

/// The words for a signed-in staff page that needs a company desk when the
/// account has none yet (ADR 19). Never pretends the session has ended.
pub fn desk_required_copy(can_manage_desks: bool) -> ErrorCopy {
    let (message, action, href) = if can_manage_desks {
        (
            "This page needs a company desk, and your account has no desk assigned in this workspace yet. Open Users to assign a desk.",
            "Open Users",
            "/users",
        )
    } else {
        (
            "This page needs a company desk, and your account has no desk assigned in this workspace yet. Ask your administrator to assign you a desk.",
            HOME,
            "/",
        )
    };
    ErrorCopy {
        slug: "desk-required",
        heading: "No desk assigned yet",
        message: Cow::Borrowed(message),
        action,
        href: Cow::Borrowed(href),
    }
}

/// The words for a portal address opened on the staff site, where the
/// portal is never served (ADR 34): the address is the customer portal, and
/// the way back is the workspace (`signed_in`) or the staff sign-in.
pub fn staff_portal_copy(signed_in: bool) -> ErrorCopy {
    let (message, action, href) = if signed_in {
        (
            "This address is part of the customer portal. You are signed in as staff. The portal needs a customer account.",
            HOME,
            "/",
        )
    } else {
        (
            "This address is part of the customer portal. The portal needs a customer account.",
            "Go to sign in",
            "/login",
        )
    };
    ErrorCopy {
        slug: "customer-portal",
        heading: "Customer portal",
        message: Cow::Borrowed(message),
        action,
        href: Cow::Borrowed(href),
    }
}

/// The words for a signed-in download its owner refused for a reason the
/// person can act on (`Error::Refused`): the owner's own sentence, which says
/// what is wrong and what to do, never a status's generic words.
pub fn download_refused_copy(message: impl Into<Cow<'static, str>>) -> ErrorCopy {
    download_refused_copy_to(message, HOME, "/")
}

/// [`download_refused_copy`] with the owner's way back (`action`, `href`),
/// such as the settings page that offers the download.
pub fn download_refused_copy_to(
    message: impl Into<Cow<'static, str>>,
    action: &'static str,
    href: &'static str,
) -> ErrorCopy {
    ErrorCopy {
        slug: "download-refused",
        heading: "Download not available",
        message: message.into(),
        action,
        href: Cow::Borrowed(href),
    }
}

#[derive(Template)]
#[template(path = "error_card.html")]
struct ErrorCard {
    copy: ErrorCopy,
    status: u16,
}

#[derive(Template)]
#[template(path = "error_document.html")]
struct ErrorDocument<'a> {
    title: &'a str,
    /// The staff brand; `None` on a portal page, which shows no icon.
    brand: Option<&'a Brand>,
    body: Html,
}

/// The error card alone, so a signed-in staff page can draw it inside the
/// workspace shell. Signed-out visitors and requests that are not pages keep
/// [`error_document`]. `status` is the status the response is sent with, shown
/// beside the heading.
pub fn error_card(copy: ErrorCopy, status: u16) -> askama::Result<Html> {
    Html::render(&ErrorCard { copy, status })
}

/// The whole production document for `copy` (usually [`copy_for`]) answered
/// with `status`, under the installation's brand.
pub fn error_document(copy: ErrorCopy, status: u16, brand: &Brand) -> askama::Result<String> {
    let heading = copy.heading;
    let card = Html::render(&ErrorCard { copy, status })?;
    let body = Html::render(&AuthLayout {
        body: card,
        brand,
        workspace: None,
        flash: NO_FLASH,
    })?;
    ErrorDocument {
        title: &format!("{status} {heading} · {}", brand.product()),
        brand: Some(brand),
        body,
    }
    .render()
}

/// The production document for `copy` (usually [`portal_copy_for`]) answered
/// with `status` on a portal page: the portal card, with no Bilibi branding.
/// `site` is the title of the portal the hostname names, as on its sign-in
/// card, and `logo` its logo; with no portal open there, the card names no
/// tenant.
pub fn portal_error_document(
    copy: ErrorCopy,
    status: u16,
    site: Option<&str>,
    logo: Option<&str>,
) -> askama::Result<String> {
    let site = site.unwrap_or("Customer portal");
    let heading = copy.heading;
    let card = Html::render(&ErrorCard { copy, status })?;
    let body = Html::render(&crate::PortalCard {
        title: site,
        logo,
        body: card,
        flash: NO_FLASH,
    })?;
    ErrorDocument {
        title: &format!("{status} {heading} · {site}"),
        brand: None,
        body,
    }
    .render()
}

/// One stack frame; `app` marks Bilibi's own code, which the page shows first
/// and open while the framework's frames stay folded.
#[derive(Clone, Debug)]
pub struct DebugFrame {
    pub symbol: String,
    pub location: String,
    pub app: bool,
}

/// Everything the developer page shows. The caller fills it only in debug
/// builds; nothing here is reachable from a production build's pages.
#[derive(Clone, Debug, Default)]
pub struct DebugReport {
    pub status: u16,
    pub reason: String,
    /// The error as the user would read it, then each cause below it.
    pub message: String,
    pub causes: Vec<String>,
    /// The error's `Debug` form, which names the variant and carries fields
    /// the message leaves out.
    pub detail: String,
    pub frames: Vec<DebugFrame>,
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub params: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub route: Vec<(String, String)>,
}

#[derive(Template)]
#[template(path = "error_debug.html")]
struct DebugDocument<'a> {
    report: &'a DebugReport,
    app_frames: Vec<&'a DebugFrame>,
    other_frames: Vec<&'a DebugFrame>,
}

/// The developer page for an internal error.
pub fn debug_document(report: &DebugReport) -> askama::Result<String> {
    DebugDocument {
        report,
        app_frames: report.frames.iter().filter(|f| f.app).collect(),
        other_frames: report.frames.iter().filter(|f| !f.app).collect(),
    }
    .render()
}
