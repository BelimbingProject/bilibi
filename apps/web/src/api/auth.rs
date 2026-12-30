//! `AgentAuth`: the bearer boundary every agent request passes.
use super::*;

// --- AgentAuth ---------------------------------------------------------------

/// A bearer request whose grant, account and party facets were proven live
/// for this request alone.
pub(crate) struct Agent {
    pub(crate) scope: Scope,
    pub(crate) claims: AgentClaims,
    pub(crate) trace: Trace,
    /// Counts the chat waiting for this connection (the answer's note).
    pub(super) access: Arc<AgentAccess>,
}

/// HTTP authentication scheme names are case-insensitive; token bytes are not.
pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let mut parts = value.split_whitespace();
    let (scheme, token) = (parts.next()?, parts.next()?);
    (scheme.eq_ignore_ascii_case("bearer") && parts.next().is_none()).then_some(token)
}

pub(crate) fn refused() -> Refusal {
    Refusal {
        challenge: true,
        ..error(StatusCode::UNAUTHORIZED, "invalid_token")
    }
}

fn refused_with(body: Value) -> Refusal {
    Refusal {
        challenge: true,
        ..refusal(StatusCode::UNAUTHORIZED, body)
    }
}

pub(super) async fn note_refusal(access: &AgentAccess, db: &Db, connection: i64, code: &str) {
    if let Err(error) = access.record_refusal(db, connection, code).await {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: agent refusal for connection {connection} was not recorded: {error}"
        );
    }
}

pub(crate) fn tenant_off_refusal() -> Refusal {
    refusal(
        StatusCode::FORBIDDEN,
        json!({
            "error": "ai_tenant_off",
            "error_description": bilibi_base::agent_api::TENANT_OFF_MESSAGE,
        }),
    )
}

fn fail(error: OAuthError) -> Refusal {
    match error {
        OAuthError::Other(error) if error.is_retryable_lock_contention() => refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"rejected","reason":"record_changed"}),
        ),
        OAuthError::Other(error) => unavailable(&error),
        OAuthError::TenantUnavailable => refusal(
            StatusCode::CONFLICT,
            json!({
                "error": "tenant_unavailable",
                "error_description": "The tenant this AI connection works in is unavailable to your person. Nothing was done; the connection remains in that tenant. Ask the person to restore access before retrying.",
            }),
        ),
        OAuthError::TenantOff => tenant_off_refusal(),
        _ => refused(),
    }
}

/// A bearer token found live and switched on. Nothing is sealed yet:
/// [`seal`] does that once the request's own report is known.
pub(crate) struct Proven(AgentClaims);

/// Why a token proved nothing: the answer, and the refusal its connection
/// shows on AI Connect once that answer is the one sent.
pub(crate) struct Unproven {
    refusal: Refusal,
    note: Option<(i64, String)>,
}
impl Unproven {
    fn of(refusal: Refusal) -> Self {
        Self {
            refusal,
            note: None,
        }
    }
    fn noted(refusal: Refusal, connection: i64, code: &str) -> Self {
        Self {
            refusal,
            note: Some((connection, code.to_owned())),
        }
    }
    /// Notes the refusal on its connection and returns the answer to send.
    pub(crate) async fn answer(self, app: &App, db: &Db) -> Refusal {
        if let Some((connection, code)) = self.note {
            note_refusal(&app.api.access, db, connection, &code).await;
        }
        self.refusal
    }
}

/// Cookies and caller-supplied identity are unused. `resource` is the audience
/// the token must have been issued for: none for `/api/v1`, the MCP resource for
/// `/mcp`, so neither edge accepts the other's tokens.
pub(crate) async fn authenticate(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    trace: &Trace,
    resource: Option<&str>,
) -> Result<Agent, Refusal> {
    match prove(db, app, headers, resource).await {
        Ok(proven) => seal(db, app, headers, trace, proven).await,
        Err(unproven) => Err(unproven.answer(app, db).await),
    }
}

/// The first half of [`authenticate`], from the headers alone and with
/// nothing written: `/mcp` runs it before it reads the body, whose size it
/// allows by the answer.
pub(crate) async fn prove(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    resource: Option<&str>,
) -> Result<Proven, Unproven> {
    let access = &app.api.access;
    let token = bearer(headers).ok_or_else(|| Unproven::of(refused()))?;
    let providers = headers.get_all("x-bilibi-identity-provider");
    let mut providers = providers.iter();
    let claims = match if let Some(public) = providers.next() {
        if providers.next().is_some() {
            return Err(Unproven::of(refused()));
        }
        let Ok(public) = public.to_str() else {
            return Err(Unproven::of(refused()));
        };
        access
            .authenticate_provider(db, public, token, resource)
            .await
    } else {
        access.authenticate(db, token, resource).await
    } {
        Ok(claims) => claims,
        Err(error) => {
            return Err(match error.invalid_token_refusal() {
                Some((Some((connection, code)), body)) => {
                    Unproven::noted(refused_with(body), connection, &code)
                }
                Some((None, body)) => Unproven::of(refused_with(body)),
                None => Unproven::of(fail(error)),
            });
        }
    };
    let allowed = access
        .session_switch_on(db, &claims)
        .await
        .map_err(|error| Unproven::of(unavailable(&error)))?;
    if !allowed {
        // A cleared session is a switch-off. Otherwise the connection's account
        // can no longer act: browser sign-out never refuses (ADR 43).
        if claims.enabled_session.is_some() {
            return Err(Unproven::noted(
                fail(OAuthError::TenantUnavailable),
                claims.connection,
                "tenant_unavailable",
            ));
        }
        let settings_url = format!("{}/settings/ai-connections", origin(app));
        return Err(Unproven::noted(
            refusal(
                StatusCode::FORBIDDEN,
                json!({
                    "error": "ai_switched_off",
                    "error_description": format!("AI access is off for this connection. Open {settings_url}, switch it on, then try again."),
                    "settings_url": settings_url,
                }),
            ),
            claims.connection,
            "ai_switched_off",
        ));
    }
    Ok(Proven(claims))
}

/// The second half of [`authenticate`]: seals the scope with what the
/// request said about its agent.
pub(crate) async fn seal(
    db: &mut Db,
    app: &App,
    headers: &HeaderMap,
    trace: &Trace,
    Proven(claims): Proven,
) -> Result<Agent, Refusal> {
    let access = &app.api.access;
    let report = trace.reported.report();
    let scope = match access.seal(db, &claims, &trace.id, report).await {
        Ok(scope) => scope,
        Err(OAuthError::TenantUnavailable) => {
            note_refusal(access, db, claims.connection, "tenant_unavailable").await;
            return Err(fail(OAuthError::TenantUnavailable));
        }
        Err(OAuthError::TenantOff) => {
            note_refusal(access, db, claims.connection, "ai_tenant_off").await;
            return Err(fail(OAuthError::TenantOff));
        }
        Err(error) => return Err(fail(error)),
    };
    access
        .observe(
            db,
            &claims,
            label(headers, AGENT_ID_HEADER).as_deref(),
            report,
            trace.client_identity.as_ref(),
        )
        .await
        .map_err(fail)?;
    if let Some(raw_msg) = headers
        .get(bilibi_base::agent_api::CHAT_MESSAGE_ID_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        use bilibi_base::agent_api::ChatTransport as _;
        access
            .verify_message_tenant(db, &scope, raw_msg)
            .await
            .map_err(chat_error)?;
    }
    Ok(Agent {
        scope: scope.with_client_identity(trace.client_identity.clone()),
        claims,
        trace: trace.clone(),
        access: app.api.access.clone(),
    })
}

impl Agent {
    /// Attaches the sealed scope so the exchange row belongs to its tenant.
    /// Records a refused or failed call, naming the keys in `named`, then
    /// answers it.
    pub(super) async fn answer(
        self,
        db: &mut Db,
        named: &[&str],
        operation: Option<String>,
        targets: Vec<Target>,
        result: Result<Value, Refusal>,
    ) -> Response {
        self.finish(db, named, operation, targets, result, true)
            .await
    }

    /// The answer of `chat_next` and `chat_reply`, which carry no
    /// waiting-chat note: they are the doors that collect and answer chat.
    pub(super) async fn answer_chat(
        self,
        db: &mut Db,
        named: &[&str],
        operation: Option<String>,
        result: Result<Value, Refusal>,
    ) -> Response {
        self.finish(db, named, operation, Vec::new(), result, false)
            .await
    }

    async fn finish(
        self,
        db: &mut Db,
        named: &[&str],
        operation: Option<String>,
        targets: Vec<Target>,
        mut result: Result<Value, Refusal>,
        note_chat: bool,
    ) -> Response {
        // A busy bot learns of waiting chat from any other call (ADR 40): a
        // count only, never message text. The answer also names the tenant it
        // ran in, unless it already does.
        if note_chat {
            let receipt = result.as_ref().is_ok_and(is_receipt);
            if let Ok(Value::Object(body)) = &mut result {
                let waiting = self.access.chat_waiting(db, &self.scope).await;
                if waiting > 0 {
                    body.insert(
                        bilibi_base::agent_api::mcp::CHAT_WAITING_FIELD.into(),
                        json!(waiting),
                    );
                }
                if !receipt {
                    if !body.contains_key("tenant_id") && !body.contains_key("tenant_name") {
                        body.insert("tenant_id".into(), json!(self.scope.tenant()));
                        body.insert("tenant_name".into(), json!(self.scope.tenant_name));
                    }
                    if let Some(withheld) = self.scope.withheld_company() {
                        body.insert(
                            bilibi_base::agent_api::mcp::COMPANY_LEFT_OUT_FIELD.into(),
                            bilibi_base::agent_api::mcp::company_left_out(withheld),
                        );
                    }
                }
            }
        }
        match &result {
            Ok(answer) => refusal::record(db, &self.scope, named, Ok(answer)).await,
            // A grant that stopped proving live is the sign-in door's refusal.
            Err(refused) if refused.status == StatusCode::UNAUTHORIZED => {}
            Err(refused) => refusal::record_body(db, &self.scope, named, &refused.body).await,
        }
        let refusal = result
            .as_ref()
            .err()
            .filter(|err| err.status == StatusCode::FORBIDDEN)
            .and_then(|err| policy_refusal_code(&err.body));
        let unanswered = result
            .as_ref()
            .ok()
            .filter(|_| operation.as_deref() == Some("agent_api.read"))
            .and_then(unanswered_reads_class);
        let mut response = match result {
            Ok(body) => reply(StatusCode::OK, body),
            Err(refusal) => refusal.into_response(),
        };
        response.extensions_mut().insert(Exchange {
            scope: Some(self.scope),
            operation,
            reported: None,
            client_identity: None,
            targets,
            refusal: refusal.clone(),
            error_class: refusal.or(unanswered),
            idle_poll: false,
        });
        response
    }
}

/// The plan service's credential adapter: reproves and locks the grant on the
/// plan's own transaction. The binding names the connection, not the rotating
/// access token, so a refreshed token can still commit its connection's plan.
pub(crate) struct Grant<'a> {
    pub(crate) records: &'a bilibi_base::records::Records,
    pub(crate) access: &'a AgentAccess,
    pub(crate) claims: &'a AgentClaims,
    pub(crate) trace: &'a Trace,
}
impl Grant<'_> {
    fn verify_with<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        lock: bool,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(
                    tx,
                    self.claims,
                    lock,
                    &self.trace.id,
                    self.trace.reported.report(),
                )
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    OAuthError::TenantOff => Error::Refused("ai_tenant_off".into()),
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                credential_binding: format!("agent-connection:{}", self.claims.connection),
                scope: scope.with_client_identity(self.trace.client_identity.clone()),
            })
        })
    }
}
impl PlanAuthority for Grant<'_> {
    fn record_on_path(&self, path: &str) -> Option<(&'static str, String)> {
        self.records.record_on_path(path)
    }
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, true)
    }
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, false)
    }
    fn credential_hold(&self, _identity: &PlanIdentity) -> Option<CredentialHold> {
        Some(CredentialHold::Delegated {
            id: self.claims.connection,
            tenant: self.claims.tenant,
            user: self.claims.user,
        })
    }
}

/// Augments a `step_up_required` JSON refusal with a short Bilibi confirmation
/// link (`/ai/confirm/{id}`) so the person can type their 2FA code in Bilibi
/// instead of chat. Returns the refusal unchanged when step-up cannot be
/// satisfied (impersonating/unavailable) or if creating the row fails.
pub(crate) async fn attach_step_up_link(
    db: &Db,
    app: &App,
    scope: &Scope,
    operations: &[PlannedOperation],
    body: &mut Value,
) {
    if body.get("error").and_then(Value::as_str) != Some("step_up_required") {
        return;
    }
    let Some(operation) = body.get("operation").and_then(Value::as_str) else {
        return;
    };
    let Some(reason) = body.get("reason").and_then(Value::as_str) else {
        return;
    };
    if matches!(reason, "impersonating" | "unavailable") {
        return;
    }
    let Ok(created) = app
        .api
        .access
        .create_step_up_confirmation(db, scope, operation, reason, operations)
        .await
    else {
        return;
    };
    let confirm_url = format!("{}/ai/confirm/{}", origin(app), created.id);
    if let Some(map) = body.as_object_mut() {
        map.insert("confirm_id".into(), json!(created.id));
        map.insert("confirm_url".into(), json!(confirm_url));
        map.insert(
            "status_operation".into(),
            json!("core.agent.confirm.status"),
        );
        map.insert(
            "message".into(),
            json!(format!(
                "Ask the person to open {confirm_url} in Bilibi to enter their 2FA code, then wait with core.agent.confirm.status and retry the same commit."
            )),
        );
    }
}

/// `/api/v1` wire errors, preserving structured `missing_capability` context.
pub(super) fn door_error(error: bilibi_base::agent_api::DoorError) -> Refusal {
    match error {
        bilibi_base::agent_api::DoorError::MissingCapability { details, .. } => {
            refusal(StatusCode::FORBIDDEN, details.door_error_json())
        }
        bilibi_base::agent_api::DoorError::Other(error) => api_error(error),
    }
}

/// `/api/v1` wire errors: the shared refusal body with its HTTP status.
pub(super) fn api_error(error: bilibi_base::agent_api::Error) -> Refusal {
    use bilibi_base::agent_api::Error as E;
    let status = match &error {
        // The grant stopped proving live between the edge and the commit.
        E::Backend(Error::Unauthorized) => return refused(),
        E::TenantOff => return tenant_off_refusal(),
        E::Backend(Error::Refused(why)) if why == "ai_tenant_off" => return tenant_off_refusal(),
        E::Forbidden
        | E::ChannelNotAllowed
        | E::ReviewRequired { .. }
        | E::Backend(Error::Forbidden | Error::StepUpRequired { .. }) => StatusCode::FORBIDDEN,
        E::UnknownOperation | E::UnknownGuide | E::NotFound | E::Backend(Error::NotFound) => {
            StatusCode::NOT_FOUND
        }
        E::WritesNotEnabled => StatusCode::CONFLICT,
        E::InvalidInput(_)
        | E::PlanRejected(_)
        | E::Backend(Error::Conflict | Error::Stale { .. } | Error::Refused(_) | Error::Invalid) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        E::Backend(Error::UnrecoveredTransaction(_)) => StatusCode::SERVICE_UNAVAILABLE,
        E::Backend(other) => return unavailable(other),
    };
    refusal(status, bilibi_base::agent_api::refusal_body(&error))
}

/// A refused call on one operation or guide, saying what to call next.
pub(super) async fn guided(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    attempt: Attempt<'_>,
    mut refused: Refusal,
) -> Refusal {
    if refused.status != StatusCode::UNAUTHORIZED {
        if let Ok(client) = db.get().await {
            app.api
                .registry
                .guide_refusal(&**client, scope, attempt, &mut refused.body)
                .await;
        }
    }
    refused
}

/// [`guided`] for a refused plan or commit of exactly one operation, by what
/// the caller may do in the `tenant` it named. A refused `tenant` gets none:
/// the operation's input is not at fault.
pub(super) async fn guided_single(
    db: &mut Db,
    app: &App,
    scope: &Scope,
    tenant: Option<i64>,
    operations: &[PlannedOperation],
    refused: Refusal,
) -> Refusal {
    let [only] = operations else {
        return refused;
    };
    let sealed = match tenant {
        Some(tenant) => {
            let plans = &app.api.plans;
            match plans.seal_tenant_setup_for_door(db, scope, tenant).await {
                Ok(sealed) => Some(sealed),
                Err(_) => return refused,
            }
        }
        None => None,
    };
    let scope = sealed.as_ref().unwrap_or(scope);
    let attempt = Attempt {
        key: &only.key,
        input: Some(&only.input),
    };
    guided(db, app, scope, attempt, refused).await
}

pub(super) fn invalid_request() -> Refusal {
    error(StatusCode::BAD_REQUEST, "invalid_request")
}

/// A JSON object body within the API limit, or the JSON refusal to send.
/// Read it after `authenticate`, and after releasing the unit's connection:
/// a sender that proved no token is answered before any of its body is read,
/// and a proven sender's body arrives at its own pace with no connection held.
pub(super) async fn body(request: Request<Body>) -> Result<Map<String, Value>, Refusal> {
    let bytes = axum::body::to_bytes(request.into_body(), API_BODY_LIMIT)
        .await
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"))?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err(invalid_request()),
    }
}
