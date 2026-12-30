//! OAuth discovery, client registration, device authorization and token.
use super::*;

// --- OAuth discovery ---------------------------------------------------------

pub(super) async fn metadata(State(app): State<App>) -> Response {
    let base = origin(&app);
    reply(
        StatusCode::OK,
        json!({
            "issuer": base,
            "device_authorization_endpoint": format!("{base}/oauth/device_authorization"),
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "client_id_metadata_document_supported": true,
            "response_types_supported": ["code"],
            "grant_types_supported": [DEVICE_GRANT, "authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "scopes_supported": [OAUTH_SCOPE],
            "authorization_response_iss_parameter_supported": true,
            "token_endpoint_auth_methods_supported": ["none"],
        }),
    )
}
pub(super) async fn protected_resource(State(app): State<App>) -> Response {
    reply(
        StatusCode::OK,
        json!({
            "resource": mcp_resource(&app),
            "authorization_servers": [origin(&app)],
            "scopes_supported": [OAUTH_SCOPE],
            "bearer_methods_supported": ["header"],
        }),
    )
}
pub(super) async fn descriptor(State(app): State<App>) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let instance = match app.instance(db).await {
        Ok(instance) => instance,
        Err(error) => return unavailable(&error).into_response(),
    };
    let base = origin(&app);
    reply(
        StatusCode::OK,
        json!({
            "api_base": format!("{base}/api/v1"),
            "api_version": "1",
            "plan_endpoint": format!("{base}/api/v1/plans"),
            "commit_endpoint": format!("{base}/api/v1/plans/commit"),
            "reviews_endpoint": format!("{base}/api/v1/reviews"),
            "review_status_endpoint": format!("{base}/api/v1/reviews/status"),
            "server_name": instance.server_name(),
            "mcp_endpoint": mcp_resource(&app),
            "device_authorization_endpoint": format!("{base}/oauth/device_authorization"),
            "verification_uri": format!("{base}{}", bilibi_agent::DEVICE_PAGE),
            "client_id": CLIENT_ID,
        }),
    )
}

// --- OAuth device authorization and token ------------------------------------

/// OAuth form fields, urlencoded as RFC 6749 requires or as a JSON object.
/// Non-string values count as absent.
async fn params(request: Request) -> Option<HashMap<String, String>> {
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if json {
        let Json(fields) = Json::<Map<String, Value>>::from_request(request, &())
            .await
            .ok()?;
        Some(
            fields
                .into_iter()
                .filter_map(|(key, value)| match value {
                    Value::String(value) => Some((key, value)),
                    _ => None,
                })
                .collect(),
        )
    } else {
        let axum::Form(fields) = axum::Form::<HashMap<String, String>>::from_request(request, &())
            .await
            .ok()?;
        Some(fields)
    }
}

/// Token-endpoint answers are never cached (RFC 6749 section 5.1).
fn oauth(result: Result<Value, OAuthError>) -> Response {
    let mut response = match result {
        Ok(body) => reply(StatusCode::OK, body),
        Err(OAuthError::Other(error)) => unavailable(&error).into_response(),
        Err(code) => error(StatusCode::BAD_REQUEST, &code.to_string()).into_response(),
    };
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// A sender past its minute on an endpoint that starts something
/// (registration, device authorization): `429` with `Retry-After`, as the
/// gate answers. `slow_down` is RFC 8628's answer to a poll of the token
/// endpoint, where it tells the client to keep polling at a longer interval;
/// a client that has no device code yet has nothing to poll.
fn rate_limited() -> Response {
    let mut response = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    let headers = response.headers_mut();
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// A registration body refused before `AgentAccess` could read it.
async fn unreadable_registration(app: &App, db: &Db, why: &'static str) -> Response {
    app.api.access.refused_request(db, "register", why).await;
    oauth(Err(OAuthError::InvalidClientMetadata))
}

/// RFC 7591 registration is intentionally unauthenticated. The same direct
/// sender attribution and operator-set limiter as the token edge apply.
pub(super) async fn register(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match allowed(db, &app, "register", peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => return rate_limited(),
        Err(error) => return oauth(Err(error.into())),
    }
    db.release();
    let Ok(Json(value)) = Json::<Value>::from_request(request, &app).await else {
        return unreadable_registration(&app, db, "the registration is not a JSON object").await;
    };
    if value.get("client_secret").is_some() || value.get("client_secret_expires_at").is_some() {
        return unreadable_registration(&app, db, "the registration contains a client secret")
            .await;
    }
    let Ok(registration) = serde_json::from_value::<ClientRegistration>(value) else {
        return unreadable_registration(&app, db, "the registration has a field of the wrong type")
            .await;
    };
    let result = app.api.access.register_client(db, &registration).await;
    let success = result.is_ok();
    let mut response = oauth(result);
    if success {
        *response.status_mut() = StatusCode::CREATED;
    }
    response
}

pub(super) async fn device(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match allowed(db, &app, "device", peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => return rate_limited(),
        Err(error) => return oauth(Err(error.into())),
    }
    db.release();
    let Some(fields) = params(request).await else {
        let why = "the device request could not be read";
        app.api.access.refused_request(db, "device", why).await;
        return oauth(Err(OAuthError::InvalidRequest));
    };
    let field = |key: &str| fields.get(key).map(String::as_str).unwrap_or_default();
    // An empty field is an absent one, as `field` reads the others.
    let stated = |key: &str| {
        fields
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    };
    let started = app
        .api
        .access
        .start_device_for(
            db,
            field("client_id"),
            stated("agent_id"),
            stated("resource"),
            &mcp_resource(&app),
        )
        .await;
    oauth(started.map(|start| {
        let uri = format!("{}{}", origin(&app), bilibi_agent::DEVICE_PAGE);
        json!({
            "device_code": start.device_code,
            "user_code": start.user_code,
            "expires_in": start.expires_in,
            "interval": start.interval,
            "verification_uri_complete": format!("{uri}?user_code={}", query_value(&start.user_code)),
            "verification_uri": uri,
        })
    }))
}

fn query_value(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

pub(super) async fn token(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    match app.secure_origin(db).await {
        Ok(true) => {}
        Ok(false) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error":"invalid_request", "error_description":"APP_ORIGIN must use HTTPS. Only a Dev copy on this computer may use HTTP on a loopback address."}),
            )
        }
        Err(error) => return unavailable(&error).into_response(),
    }
    let client_identity = client_identity(request.headers(), false);
    match allowed(db, &app, "token", peer_address(&request)).await {
        Ok(true) => {}
        Ok(false) => return oauth(Err(OAuthError::SlowDown)),
        Err(error) => return oauth(Err(error.into())),
    }
    db.release();
    let Some(fields) = params(request).await else {
        let why = "the token request could not be read";
        app.api.access.refused_request(db, "token", why).await;
        return oauth(Err(OAuthError::InvalidRequest));
    };
    let field = |key: &str| fields.get(key).map(String::as_str).unwrap_or_default();
    let access = &app.api.access;
    let issued = match fields.get("grant_type").map(String::as_str) {
        None => {
            let why = "the token request names no grant_type";
            access.refused_request(db, "token", why).await;
            Err(OAuthError::InvalidRequest)
        }
        Some(DEVICE_GRANT) => {
            access
                .exchange(db, field("client_id"), field("device_code"))
                .await
        }
        Some("refresh_token") => {
            access
                .refresh(
                    db,
                    field("client_id"),
                    field("refresh_token"),
                    fields.get("resource").map(String::as_str),
                )
                .await
        }
        Some("authorization_code") => {
            let exchange = CodeExchange {
                code: field("code").into(),
                client_id: field("client_id").into(),
                redirect_uri: field("redirect_uri").into(),
                code_verifier: field("code_verifier").into(),
                resource: field("resource").into(),
            };
            access
                .exchange_code_from(db, &exchange, &mcp_resource(&app), client_identity.as_ref())
                .await
        }
        Some(_) => {
            let why = "the token request asks for a grant_type Bilibi does not offer";
            access.refused_request(db, "token", why).await;
            return oauth_code("unsupported_grant_type");
        }
    };
    oauth(issued.map(|tokens| {
        let mut body = json!({
            "access_token": tokens.access_token,
            "refresh_token": tokens.refresh_token,
            "token_type": tokens.token_type,
            "expires_in": tokens.expires_in,
        });
        if let Some(scope) = tokens.scope {
            body["scope"] = json!(scope);
        }
        body
    }))
}
fn oauth_code(code: &str) -> Response {
    let mut response = error(StatusCode::BAD_REQUEST, code).into_response();
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}
