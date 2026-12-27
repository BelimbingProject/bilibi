//! Signed media stream: the one unauthenticated route that serves stored bytes.
//! The token is the only credential; Media rechecks tenant, private-binding and
//! storage on every request and the response is never cacheable or sniffable.
//! Both media routes send the file as it is read, after the unit's connection
//! went back, and answer 503 while Media's stream slots are all taken. The
//! attachment route also serves one byte range (`206`, or `416` past the end)
//! so a player can seek; Media asks the owner and decides the audit for each.
use crate::{token, App};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bilibi_base::media::{ByteRange, Error, FileStream, Media, Part};
use std::{collections::HashMap, time::Duration};
use tokio::io::AsyncReadExt;

/// Bytes read from disk per chunk sent.
const CHUNK: usize = 64 * 1024;

pub const STREAM: &str = "/media/assets/{id}/stream";
pub const ATTACHMENT: &str = "/media/attachments/{public_id}";

pub async fn stream(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Some(id) = id
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| id.parse::<i64>().ok())
        .flatten()
        .filter(|id| *id > 0)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let result = async {
        // The public site streams one image: its own logo.
        let public_site = if app.site == crate::Site::Public {
            let site = app.public_scope().map_err(|_| Error::NotFound)?;
            if !app.public.logo_matches(db, &site, id).await? {
                return Err(Error::NotFound);
            }
            Some(site)
        } else {
            None
        };
        let media = app
            .services
            .get::<Media>("base/media.store")
            .map_err(|_| Error::StorageUnavailable)?;
        let file = media
            .open_signed_asset(db, id, query.get("token").map_or("", String::as_str))
            .await?;
        if let Some(site) = public_site {
            if !app.public.logo_matches(db, &site, id).await? {
                return Err(Error::NotFound);
            }
            db.release();
        }
        Ok(file)
    }
    .await;
    match result {
        Ok(file) => delivered(file, false, false, false),
        Err(Error::Busy) => busy(),
        Err(Error::InvalidToken | Error::ExpiredToken | Error::PrivateAsset) => {
            (StatusCode::FORBIDDEN, "Forbidden").into_response()
        }
        Err(error) if held(&error) => held_response(&error),
        Err(Error::NotFound | Error::SourceNotStored | Error::StorageUnavailable) => {
            (StatusCode::NOT_FOUND, "Not found").into_response()
        }
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response(),
    }
}

/// Identifies scan errors that either media route handles with `held_response`.
fn held(error: &Error) -> bool {
    matches!(
        error,
        Error::ScanPending | Error::Quarantined | Error::ScanFailed | Error::NotScanned
    )
}
fn held_response(error: &Error) -> Response {
    (StatusCode::LOCKED, error.to_string()).into_response()
}
/// Every stream slot is taken: the browser may try again in a moment.
fn busy() -> Response {
    crate::HttpError::from(bilibi_database::Error::Busy).into_response()
}

/// The one byte range a request asks for, or `None` for the whole file. A
/// request with `If-Range` gets the whole file: these responses carry no
/// validator, so none can match (RFC 9110 §13.1.5). So does one with several
/// `Range` headers.
fn requested_range(headers: &HeaderMap) -> Option<ByteRange> {
    if headers.contains_key(header::IF_RANGE) {
        return None;
    }
    let mut ranges = headers.get_all(header::RANGE).iter();
    let range = ranges.next()?;
    if ranges.next().is_some() {
        return None;
    }
    ByteRange::parse(range.to_str().ok()?)
}

/// Whether a media element (`<audio>`, `<video>`) made the request, so a
/// playable recording keeps its audio type; a page load downloads it.
fn from_player(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-dest")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|dest| matches!(dest, "audio" | "video"))
}

/// A portal owner has proved access and opened the complete attachment.
pub(crate) fn portal_attachment(file: FileStream) -> Response {
    delivered(file, true, false, false)
}

/// Stream bytes under Media's delivery rules; the file alone picks the headers.
/// The body is read from disk as it is sent; its stream slot is freed when
/// the body ends or the client goes away. `ranges` says the route serves byte
/// ranges: it then sends `accept-ranges` and the part's status and
/// `content-range`. `player` picks [`FileStream::player_delivery`].
fn delivered(file: FileStream, private: bool, ranges: bool, player: bool) -> Response {
    let delivery = if player {
        file.player_delivery()
    } else {
        file.delivery(private)
    };
    let length = file.len;
    let (status, content_range) = match file.part {
        Part::Whole => (StatusCode::OK, None),
        Part::Range { first, last, size } => (
            StatusCode::PARTIAL_CONTENT,
            Some(format!("bytes {first}-{last}/{size}")),
        ),
        Part::Unsatisfiable { size } => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            Some(format!("bytes */{size}")),
        ),
    };
    let chunks = futures_util::stream::unfold(Some(file.into_reader()), |reader| async move {
        let mut reader = reader?;
        let mut chunk = vec![0; CHUNK];
        match reader.read(&mut chunk).await {
            Ok(0) => None,
            Ok(read) => {
                chunk.truncate(read);
                Some((Ok::<_, std::io::Error>(Bytes::from(chunk)), Some(reader)))
            }
            Err(error) => Some((Err(error), None)),
        }
    });
    let mut response = (status, Body::from_stream(chunks)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    if ranges {
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if let Some(value) = content_range.and_then(|value| HeaderValue::from_str(&value).ok()) {
        headers.insert(header::CONTENT_RANGE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&delivery.content_type) {
        headers.insert(axum::http::header::CONTENT_TYPE, value);
    }
    for (name, value) in delivery.headers {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    response
}

/// Private attachment download. Needs a live session (an anonymous visitor goes
/// where every page sends one, `auth::sign_in_redirect`).
/// `open_attachment_range` asks the subject owner about this attachment's
/// public ID on every request.
pub async fn attachment(
    State(app): State<App>,
    Path(public_id): Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let Ok(credential) = token(&headers) else {
        return crate::auth::sign_in_redirect_to(
            &app,
            &headers,
            false,
            uri.path_and_query().map(|value| value.as_str()),
        );
    };
    let scope = match app.security.guard(db, &credential).await {
        Ok(scope) => scope,
        Err(bilibi_database::Error::Unauthorized) => {
            return crate::auth::sign_in_redirect_to(
                &app,
                &headers,
                true,
                uri.path_and_query().map(|value| value.as_str()),
            );
        }
        Err(_) => return (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response(),
    };
    let result = async {
        let media = app
            .services
            .get::<Media>("base/media.store")
            .map_err(|_| Error::StorageUnavailable)?;
        let file = media
            .open_attachment_range(db, &scope, &public_id, requested_range(&headers))
            .await?;
        // A download is user activity; the guard above never renewed the session.
        if let Ok(client) = db.get().await {
            let _ = app.security.sessions.activity(&**client, &credential).await;
        }
        db.release();
        Ok(file)
    }
    .await;
    match result {
        Ok(file) => {
            let mut response = delivered(file, true, true, from_player(&headers));
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Sec-Fetch-Dest"));
            response
        }
        Err(Error::Busy) => busy(),
        Err(
            Error::NotFound
            | Error::Database(bilibi_database::Error::NotFound)
            | Error::StorageUnavailable,
        ) => (StatusCode::NOT_FOUND, "Not found").into_response(),
        Err(error) if held(&error) => held_response(&error),
        Err(Error::Postgres(_)) => (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response(),
        Err(Error::Database(bilibi_database::Error::Unauthorized)) => {
            if app.security.guard(db, &credential).await.is_ok() {
                (StatusCode::FORBIDDEN, "Forbidden").into_response()
            } else {
                crate::auth::sign_in_redirect_to(
                    &app,
                    &headers,
                    true,
                    uri.path_and_query().map(|value| value.as_str()),
                )
            }
        }
        Err(Error::Database(bilibi_database::Error::Forbidden)) | Err(_) => {
            (StatusCode::FORBIDDEN, "Forbidden").into_response()
        }
    }
}

/// The installed services for a host command that runs without the server.
fn services(
    pool: &bilibi_database_pool::Pool,
) -> bilibi_database::Result<bilibi_module_registry::Services> {
    let modules = crate::modules()?;
    let mut services = bilibi_module_registry::Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(crate::composition()),
    )?;
    services.install(&modules)?;
    Ok(services)
}

/// `media-cleanup`: remove one tenant's abandoned attachment drafts, expired
/// staged image uploads and due retired slot images now. The
/// `base/media-draft-cleanup` schedule does the same hourly in every tenant
/// that has not withdrawn it.
pub async fn cleanup(
    pool: &bilibi_database_pool::Pool,
    tenant: i64,
    hours: u64,
) -> bilibi_database::Result<()> {
    let services = services(pool)?;
    // This command's unit of work (ADR 38).
    let mut db = pool.open();
    let media = services.get::<Media>("base/media.store")?;
    let drafts = media
        .cleanup_drafts(&mut db, tenant, Duration::from_secs(hours * 3600))
        .await
        .map_err(|error| {
            bilibi_module_registry::server_log!(Error, "Attachment cleanup failed: {error}");
            bilibi_database::Error::Invalid
        })?;
    let staged = media
        .cleanup_staged_images(&mut db, tenant)
        .await
        .map_err(|error| {
            bilibi_module_registry::server_log!(Error, "Staged image cleanup failed: {error}");
            bilibi_database::Error::Invalid
        })?;
    let retired = media
        .cleanup_retired_images(&mut db, tenant)
        .await
        .map_err(|error| {
            bilibi_module_registry::server_log!(Error, "Retired image cleanup failed: {error}");
            bilibi_database::Error::Invalid
        })?;
    println!(
        "Removed {} abandoned attachment draft(s), {} expired staged image(s) and {} retired image(s); {} file(s) need disk reconciliation.",
        drafts.removed,
        staged.removed,
        retired.removed,
        drafts.file_failures + staged.file_failures + retired.file_failures
    );
    Ok(())
}

/// `media-reconcile`: list the files on the media disks that no row needs and
/// the stored assets whose file is gone, in every tenant. Changes nothing.
pub async fn reconcile(pool: &bilibi_database_pool::Pool) -> bilibi_database::Result<()> {
    let media = services(pool)?.get::<Media>("base/media.store")?;
    // This command's unit of work (ADR 38).
    let db = pool.open();
    let client = db.get().await?;
    let found = media.reconcile(&**client).await.map_err(|error| {
        bilibi_module_registry::server_log!(Error, "Media reconciliation failed: {error}");
        bilibi_database::Error::Invalid
    })?;
    for disk in &found.unreadable_disks {
        println!(
            "unreadable disk: {disk} (not mapped, not 0700, or a symlink in its path; not checked)"
        );
    }
    for (disk, key) in &found.unneeded_files {
        println!("file no row needs: {disk}:{key}");
    }
    for file in &found.missing_files {
        println!(
            "asset with no file: {} (tenant {}) {}:{}",
            file.id, file.tenant, file.disk, file.key
        );
    }
    println!(
        "{} file(s) no row needs, {} asset(s) with no file, {} unreadable disk(s). Nothing was changed.",
        found.unneeded_files.len(),
        found.missing_files.len(),
        found.unreadable_disks.len()
    );
    Ok(())
}
