//! The recorder: each request is one incoming Integration exchange.
use super::*;

/// One request's correlation ID and what it said about its agent, set before
/// dispatch.
#[derive(Clone, Default)]
pub(crate) struct Trace {
    pub(crate) id: String,
    pub(crate) reported: Reported,
    pub(crate) client_identity: Option<ClientIdentity>,
}
/// The self-report a request carried (ADR 01, "Agent identity at runtime").
/// A malformed value is dropped and only the fact is recorded; neither case
/// refuses the request, and nothing here is ever authority.
#[derive(Clone, Default)]
pub(crate) enum Reported {
    #[default]
    Absent,
    Valid(SelfReport),
    Malformed,
}
impl Reported {
    /// One header value; a repeated or non-text header is malformed.
    fn from_headers(headers: &HeaderMap) -> Self {
        let mut values = headers.get_all(SelfReport::HEADER).iter();
        match (values.next(), values.next()) {
            (None, _) => Self::Absent,
            (Some(value), None) => value.to_str().map_or(Self::Malformed, Self::parse),
            _ => Self::Malformed,
        }
    }
    /// An MCP request's `params._meta` entry; absent when not sent.
    pub(crate) fn from_meta(value: Option<&Value>) -> Self {
        match value {
            None => Self::Absent,
            Some(Value::String(value)) => Self::parse(value),
            Some(_) => Self::Malformed,
        }
    }
    fn parse(value: &str) -> Self {
        SelfReport::parse(value).map_or(Self::Malformed, Self::Valid)
    }
    pub(crate) fn report(&self) -> Option<&SelfReport> {
        match self {
            Self::Valid(report) => Some(report),
            Self::Absent | Self::Malformed => None,
        }
    }
}
/// What dispatch learned for the exchange row. The scope is the sealed bearer
/// scope; without one the row is a system row the operator alone can see.
/// `reported` replaces the header's self-report when the body carried one.
#[derive(Clone, Default)]
pub(crate) struct Exchange {
    pub(crate) scope: Option<Scope>,
    pub(crate) operation: Option<String>,
    pub(crate) reported: Option<Reported>,
    pub(crate) client_identity: Option<ClientIdentity>,
    /// What the request operated on (`agent_targets.rs`).
    pub(crate) targets: Vec<Target>,
    /// A successful `chat_next` that delivered and acknowledged nothing: an
    /// idle poll writes no row, so polling cannot push real requests out of the activity views or
    /// make a connection read "just now" while it only waits.
    pub(crate) idle_poll: bool,
    /// Policy refusal code to record on the connection, extracted by
    /// [`policy_refusal_code`].
    pub(crate) refusal: Option<String>,
    /// Class stored on the exchange row. Set for a policy refusal and for an
    /// MCP `isError` tool result, including HTTP 200, which would otherwise
    /// record as a successful save.
    pub(crate) error_class: Option<String>,
}

/// Extract a recordable policy refusal code from a `/api/v1` or `/mcp` error body.
pub(crate) fn policy_refusal_code(body: &Value) -> Option<String> {
    let code = body.get("error").and_then(Value::as_str)?;
    matches!(
        code,
        "ai_tenant_off"
            | "forbidden"
            | "channel_not_allowed"
            | "review_required"
            | "step_up_required"
    )
    .then(|| code.to_owned())
}

/// Error class of an MCP tool result that failed with `isError`. `None` when
/// the tool succeeded. A missing or unsafe code is `tool_error`, so the row
/// still records a failure the activity list can name.
pub(crate) fn mcp_is_error_class(reply: &Value) -> Option<String> {
    if reply.pointer("/result/isError").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(
        reply
            .pointer("/result/structuredContent/error")
            .and_then(Value::as_str)
            .filter(|code| {
                !code.is_empty()
                    && code.len() <= 64
                    && code
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
            .unwrap_or("tool_error")
            .to_owned(),
    )
}

pub(super) async fn record(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let started = Instant::now();
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let method = request.method().to_string();
    let endpoint = request.uri().path().to_owned();
    let agent_id = label(request.headers(), AGENT_ID_HEADER);
    let run_id = label(request.headers(), RUN_ID_HEADER);
    let reported = Reported::from_headers(request.headers());
    let client_identity = client_identity(
        request.headers(),
        matches!(endpoint.as_str(), "/mcp" | "/mcp/uploads"),
    );
    // Before anything else is read: a sender out of budget costs no lookup,
    // no handler and no row.
    let gate = &app.api.gate;
    // Discovery and sign-in check no token, so one sent there changes nothing.
    let bearer = bearer(request.headers()).is_some() && crate::api_gate::checks_token(&endpoint);
    let sender = sender_key(peer_address(&request));
    // A unit of its own, ended before the request's (ADR 38).
    if let Err(error) = gate.open(&app.pool.open(), &app).await {
        return unavailable(&error).into_response();
    }
    if !gate.admit(&sender, bearer) {
        gate.absorb(&endpoint, StatusCode::TOO_MANY_REQUESTS);
        let mut response = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }
    request.extensions_mut().insert(Trace {
        id: trace.clone(),
        reported: reported.clone(),
        client_identity: client_identity.clone(),
    });
    let mut response = next.run(request).await;
    let exchange = response
        .extensions_mut()
        .remove::<Exchange>()
        .unwrap_or_default();
    let status = response.status();
    if exchange.scope.is_none() && crate::api_gate::absorbed(status) {
        if bearer && status == StatusCode::UNAUTHORIZED {
            gate.spend(&sender);
        }
        gate.absorb(&endpoint, status);
        return response;
    }
    if exchange.idle_poll && status == StatusCode::OK {
        // A successful idle poll proves the app works again: drop the
        // connection's refusal, whichever tenant stored it, so the views stop
        // showing a recovered one.
        if let Some(scope) = exchange.scope.as_ref() {
            let db = app.pool.open();
            if let Err(error) = app.api.access.clear_refusal(&db, scope).await {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: recovered agent refusal was not cleared: {error}"
                );
            }
        }
        if let Ok(value) = HeaderValue::from_str(&trace) {
            response.headers_mut().insert(TRACE_HEADER, value);
        }
        return response;
    }
    let reported = exchange.reported.unwrap_or(reported);
    let incoming = Incoming {
        method: Some(method),
        operation: Some(
            exchange
                .operation
                .unwrap_or_else(|| endpoint.clone())
                .chars()
                .take(255)
                .collect(),
        ),
        endpoint: Some(endpoint),
        response_status: i16::try_from(status.as_u16()).ok(),
        duration_ms: Some(i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX)),
        connection_id: exchange
            .scope
            .as_ref()
            .and_then(Scope::agent)
            .map(|agent| agent.connection().to_string()),
        agent_id,
        run_id,
        agent_self_report: reported.report().map(|report| report.as_str().to_owned()),
        agent_self_report_malformed: matches!(reported, Reported::Malformed),
        client_identity: exchange
            .client_identity
            .or(client_identity)
            .map(|client| client.as_str().to_owned()),
        correlation_id: Some(trace.clone()),
        targets: exchange.targets,
        error_class: exchange
            .error_class
            .clone()
            .or_else(|| exchange.refusal.clone()),
        ..Incoming::default()
    };
    let integration = &app.api.integration;
    let recorded = match &exchange.scope {
        Some(scope) => {
            let outcome = integration.record_incoming(scope, &incoming).await;
            if let (Some(agent), Some(code)) = (scope.agent(), exchange.refusal.as_deref()) {
                let db = app.pool.open();
                note_refusal(&app.api.access, &db, agent.connection(), code).await;
            }
            outcome
        }
        None => integration.record_incoming_system(&incoming).await,
    };
    if let Err(error) = recorded {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: API exchange {trace} was not recorded: {error}"
        );
    }
    if let Ok(value) = HeaderValue::from_str(&trace) {
        response.headers_mut().insert(TRACE_HEADER, value);
    }
    response
}

/// Transport evidence only: never infer a model from a harness User-Agent.
/// An omitted/malformed label is stated explicitly for every MCP exchange.
pub(crate) fn client_identity(headers: &HeaderMap, mcp: bool) -> Option<ClientIdentity> {
    let mut values = headers.get_all(header::USER_AGENT).iter();
    let client = match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(|value| {
            let value: String = value.chars().take(ClientIdentity::MAX_LEN - 12).collect();
            ClientIdentity::parse(&format!("User-Agent: {value}"))
        }),
        _ => None,
    };
    client.or_else(|| {
        mcp.then(|| ClientIdentity::parse("MCP: client identity not supplied"))
            .flatten()
    })
}

/// A self-reported label; an unshowable value is treated as not stated.
pub(crate) fn label(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    (values.next().is_none() && bilibi_agent::valid_label(value)).then(|| value.to_owned())
}

/// Absolute links belong to the host; operations return paths. Every record
/// reference in an answer (an object with `kind`, `id` and a page `path`,
/// as `base/records` returns them) gains its `url`.
pub(crate) fn record_urls(origin: &str, value: &mut Value) {
    fn visit(origin: &str, value: &mut Value) {
        match value {
            Value::Object(map) => {
                let url = (map.contains_key("kind") && map.contains_key("id"))
                    .then(|| map.get("path").and_then(Value::as_str))
                    .flatten()
                    .filter(|path| path.starts_with('/'))
                    .map(|path| format!("{origin}{path}"));
                if let Some(url) = url {
                    map.insert("url".into(), json!(url));
                }
                for value in map.values_mut() {
                    visit(origin, value);
                }
            }
            Value::Array(items) => {
                for value in items {
                    visit(origin, value);
                }
            }
            _ => {}
        }
    }
    visit(origin, value);
    bilibi_base::agent_api::retarget_origin(origin, value);
    if let Some(receipt) = value
        .get_mut("committed")
        .filter(|receipt| receipt["replayed"] == true)
    {
        bilibi_base::agent_api::retarget_origin(origin, receipt);
    }
}

pub(crate) fn is_receipt(answer: &Value) -> bool {
    answer["replayed"] == true || answer["committed"]["replayed"] == true
}

/// What a plan or commit operated on: each operation with its input and, for
/// a commit, its committed entry (`results[i]`).
pub(crate) fn planned_targets(
    app: &App,
    operations: &[PlannedOperation],
    committed: Option<&Value>,
) -> Vec<Target> {
    operations
        .iter()
        .take(Target::MAX)
        .enumerate()
        .map(|(index, op)| {
            let done = committed.and_then(|answer| answer.pointer(&format!("/results/{index}")));
            agent_targets::write(&app.api.records, &op.key, &op.input, done)
        })
        .collect()
}

/// What a list of reads operated on: each read that answered.
pub(crate) fn read_targets(
    app: &App,
    reads: &[PlannedOperation],
    answer: Option<&Value>,
) -> Vec<Target> {
    let answered = reads.iter().enumerate().filter_map(|(index, read)| {
        let entry = answer?.pointer(&format!("/results/{index}"))?;
        entry.get("result")?;
        Some((read.key.as_str(), &read.input, entry))
    });
    agent_targets::reads(&app.api.records, answered)
}

/// The error class of a list of reads none of which answered, so it records
/// as refused, as one refused read does. `None` for any other answer.
pub(crate) fn unanswered_reads_class(answer: &Value) -> Option<String> {
    let entries = answer.get("results")?.as_array()?;
    if entries.iter().any(|entry| entry.get("result").is_some()) {
        return None;
    }
    Some(
        entries
            .iter()
            .find_map(policy_refusal_code)
            .unwrap_or_else(|| "tool_error".to_owned()),
    )
}

/// An operation, plan or commit answer with `record_urls` applied to its
/// body, a refusal's too (a rejected plan carries the previews of its other
/// operations), as `/mcp` does for every tool result.
pub(super) fn with_record_urls(
    app: &App,
    result: Result<Value, Refusal>,
) -> Result<Value, Refusal> {
    match result {
        Ok(mut answer) => {
            record_urls(origin(app), &mut answer);
            Ok(answer)
        }
        Err(mut refusal) => {
            record_urls(origin(app), &mut refusal.body);
            Err(refusal)
        }
    }
}

pub(crate) fn trace(request: &Request) -> Trace {
    request
        .extensions()
        .get::<Trace>()
        .cloned()
        .unwrap_or_default()
}
