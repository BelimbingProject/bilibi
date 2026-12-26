//! `/verify-email/{token}`: the signed confirmation link. Opening it marks the
//! current sign-in address verified. No session is required, and a signed-in
//! visitor is not sent away before the link is checked.
use crate::{auth::card, App, HttpError};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use bilibi_database::{Db, Error};
use bilibi_ui::VerifyEmailPage;
use bilibi_user::{CredentialError, Verification};

pub async fn page(
    State(app): State<App>,
    Path(token): Path<String>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let outcome = app.user.verify_email(db, &token).await;
    let (heading, message, status) = match outcome {
        Ok(Verification::Verified) => (
            "Email address confirmed",
            "You can sign in with this address.",
            StatusCode::OK,
        ),
        Ok(Verification::AlreadyVerified) => (
            "Email address already confirmed",
            "This address is already confirmed.",
            StatusCode::OK,
        ),
        Err(CredentialError::InvalidOrExpiredToken | CredentialError::VerificationUnavailable) => (
            "Link unavailable",
            "This link is invalid or has expired.",
            StatusCode::NOT_FOUND,
        ),
        Err(CredentialError::Other(error)) => return Err(error.into()),
        Err(_) => return Err(Error::Internal.into()),
    };
    result(db, &app, heading, message, status).await
}

async fn result(
    db: &Db,
    app: &App,
    heading: &str,
    message: &str,
    status: StatusCode,
) -> std::result::Result<Response, HttpError> {
    card(
        db,
        app,
        heading,
        VerifyEmailPage {
            heading,
            message,
            href: "/",
            action: "Sign in",
        },
        None,
        bilibi_ui::FlashMap::default(),
        status,
    )
    .await
}
