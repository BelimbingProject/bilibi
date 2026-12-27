//! The staff confirmation card works with or without a session.
use crate::{auth::card, origin, App, HttpError};
use axum::{
    extract::{ConnectInfo, Extension, Path, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use bilibi_database::Error;
use bilibi_ui::VerifyEmailPage;
use bilibi_user::{CredentialError, Verification};
use std::net::SocketAddr;

pub async fn page(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(token): Path<String>,
) -> Result<Response, HttpError> {
    if method == Method::POST {
        origin(&app, &headers)?;
    }
    let mut unit = app.pool.open();
    let db = &mut unit;
    let address =
        crate::api::client_address(peer.map(|Extension(ConnectInfo(peer))| peer), &headers);
    let limit = app.user.sign_in_per_sender(db).await?;
    let mut page = VerifyEmailPage {
        heading: "Email address already confirmed",
        message: "",
        href: "/",
        action: "Continue",
        confirm: false,
    };
    let mut status = StatusCode::OK;
    if !app.api.admit_person("verify-email", address, limit) {
        page.heading = "Too many requests";
        page.message = "Open the link again in a minute.";
        status = StatusCode::TOO_MANY_REQUESTS;
    } else {
        let outcome = if method == Method::POST {
            app.user.verify_email(db, &token).await.map(Some)
        } else {
            app.user
                .email_verification_status(db, &token)
                .await
                .map(|verified| verified.then_some(Verification::AlreadyVerified))
        };
        match outcome {
            Ok(None) => {
                page.heading = "Sign-in email";
                page.message = "Confirm only if you requested this link.";
                page.confirm = true;
            }
            Ok(Some(Verification::Verified)) => page.heading = "Email address confirmed",
            Ok(Some(Verification::AlreadyVerified)) => {}
            Err(
                CredentialError::InvalidOrExpiredToken | CredentialError::VerificationUnavailable,
            ) => {
                page.heading = "Link unavailable";
                page.message = "Request a new link from your profile.";
                page.href = "/settings/profile";
                page.action = "Open profile";
                status = StatusCode::NOT_FOUND;
            }
            Err(CredentialError::Other(error)) => return Err(error.into()),
            Err(_) => return Err(Error::Internal.into()),
        }
    }
    card(
        db,
        &app,
        page.heading,
        page,
        None,
        bilibi_ui::FlashMap::default(),
        status,
    )
    .await
}
