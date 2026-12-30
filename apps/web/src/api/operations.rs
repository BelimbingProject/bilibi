//! The `/api/v1` hello, search, describe, guide, call and read endpoints.
use super::*;

// --- /api/v1 -----------------------------------------------------------------

/// The connection check (`bilibi_agent_api::hello`): the bearer edge proved
/// the transport, the grant and the AI switch before this ran, and its answer
/// never depends on a capability.
pub(super) async fn hello(State(app): State<App>, uri: Uri, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = async {
        let Query(query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        if query.keys().any(|key| key != "message") {
            return Err(invalid_request());
        }
        app.api
            .plans
            .hello(db, &agent.scope, query.get("message").map(String::as_str))
            .await
            .map_err(api_error)?
            .ok_or_else(invalid_request)
    }
    .await;
    agent
        .answer(
            db,
            &["hello"],
            Some("agent_api.hello".into()),
            Vec::new(),
            result,
        )
        .await
}

pub(super) async fn search(State(app): State<App>, uri: Uri, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = async {
        let Query(query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        let limit = match query.get("limit") {
            None => SearchOptions::default().limit,
            Some(value) => value
                .parse::<usize>()
                .ok()
                .filter(|limit| (1..=SEARCH_LIMIT).contains(limit))
                .ok_or_else(|| {
                    let range = format!("must be a whole number from 1 to {SEARCH_LIMIT}");
                    api_error(bilibi_base::agent_api::invalid("limit", range))
                })?,
        };
        let kind = match query.get("kind").map(String::as_str) {
            None => None,
            Some("read") => Some(Kind::Read),
            Some("write") => Some(Kind::Write),
            Some(_) => {
                return Err(api_error(bilibi_base::agent_api::invalid(
                    "kind",
                    "must be read or write",
                )))
            }
        };
        let include_unavailable = match query.get("include_unavailable").map(String::as_str) {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => {
                return Err(api_error(bilibi_base::agent_api::invalid(
                    "include_unavailable",
                    "must be true or false",
                )))
            }
        };
        let client = db.get().await.map_err(|e| unavailable(&e.into()))?;
        let words = query.get("q").map(String::as_str).unwrap_or_default();
        let options = SearchOptions {
            kind,
            limit,
            include_unavailable,
        };
        let found = app
            .api
            .registry
            .search(&**client, &agent.scope, words, options)
            .await
            .map_err(api_error)?;
        db.release();
        let pages = crate::page_search::hits(db, &app, &agent.scope, words, limit)
            .await
            .map_err(|error| unavailable(&error))?;
        Ok(json!({"result": found, "pages": pages}))
    }
    .await;
    agent
        .answer(db, &["search"], None, Vec::new(), result)
        .await
}

pub(super) async fn describe(
    State(app): State<App>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = match db.get().await {
        Ok(client) => app
            .api
            .registry
            .describe_for_door(&**client, &agent.scope, &key)
            .await
            .map_err(door_error),
        Err(error) => Err(unavailable(&error.into())),
    };
    let result = match result {
        Err(refused) => {
            let attempt = Attempt {
                key: &key,
                input: None,
            };
            Err(guided(db, &app, &agent.scope, attempt, refused).await)
        }
        answer => answer,
    };
    agent.answer(db, &[&key], None, Vec::new(), result).await
}

pub(super) async fn guide(
    State(app): State<App>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let result = match db.get().await {
        Ok(client) => app
            .api
            .registry
            .guide_for_door(&**client, &agent.scope, &key)
            .await
            .map_err(door_error),
        Err(error) => Err(unavailable(&error.into())),
    };
    let result = match result {
        Err(refused) => {
            let attempt = Attempt {
                key: &key,
                input: None,
            };
            Err(guided(db, &app, &agent.scope, attempt, refused).await)
        }
        answer => answer,
    };
    agent.answer(db, &[&key], None, Vec::new(), result).await
}

pub(super) async fn call(
    State(app): State<App>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut targets = Vec::new();
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        let input = match fields.remove("input") {
            Some(input @ Value::Object(_)) => input,
            _ => return Err(invalid_request()),
        };
        setup = setup_tenant(&mut fields)?;
        let scope = match setup {
            Some(tenant) => app
                .api
                .plans
                .seal_tenant_setup_for_door(db, &agent.scope, tenant)
                .await
                .map_err(door_error)?,
            None => agent.scope.clone(),
        };
        let answer = app
            .api
            .registry
            .read_for_door(db, &scope, &key, &input)
            .await;
        if let Ok(answer) = &answer {
            targets.push(agent_targets::read(
                &app.api.records,
                &key,
                &input,
                Some(answer),
            ));
        }
        match answer {
            Ok(answer) => Ok(answer),
            Err(error) => {
                let attempt = Attempt {
                    key: &key,
                    input: Some(&input),
                };
                Err(guided(db, &app, &scope, attempt, door_error(error)).await)
            }
        }
    }
    .await;
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    agent
        .answer(db, &[&key], Some(key.clone()), targets, result)
        .await
}

pub(super) async fn describe_each(State(app): State<App>, uri: Uri, request: Request) -> Response {
    keyed(app, uri, request, true).await
}
pub(super) async fn guide_each(State(app): State<App>, uri: Uri, request: Request) -> Response {
    keyed(app, uri, request, false).await
}

/// `GET operations?keys=a,b` and `GET guides?keys=a,b`: each key's own answer.
async fn keyed(app: App, uri: Uri, request: Request, operations: bool) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let agent = match authenticate(db, &app, request.headers(), &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let mut named = Vec::new();
    let result = async {
        let Query(mut query) =
            Query::<HashMap<String, String>>::try_from_uri(&uri).map_err(|_| invalid_request())?;
        let keys = query.remove("keys").unwrap_or_default();
        if !query.is_empty() {
            return Err(invalid_request());
        }
        named = keys
            .split(',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect();
        batch_size("keys", named.len())?;
        let registry = &app.api.registry;
        if operations {
            registry.describe_each(db, &agent.scope, &named).await
        } else {
            registry.guide_each(db, &agent.scope, &named).await
        }
        .map_err(api_error)
    }
    .await;
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    agent.answer(db, &named, None, Vec::new(), result).await
}

fn batch_size(field: &str, entries: usize) -> Result<(), Refusal> {
    if (1..=bilibi_base::agent_api::BATCH_LIMIT).contains(&entries) {
        return Ok(());
    }
    Err(refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error": "invalid_input", "fields": {field: [bilibi_base::agent_api::batch_size_message()]}}),
    ))
}

/// `POST reads` (`{"reads":[{"key":…,"input":{…}}]}`): each read's own answer.
pub(super) async fn read_each(State(app): State<App>, request: Request) -> Response {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let mut reads = Vec::new();
    let mut setup = None;
    let result = async {
        let mut fields = fields?;
        reads = key_inputs("reads", fields.remove("reads").ok_or_else(invalid_request)?)?;
        batch_size("reads", reads.len())?;
        setup = setup_tenant(&mut fields)?;
        let scope = match setup {
            Some(tenant) => app
                .api
                .plans
                .seal_tenant_setup_for_door(db, &agent.scope, tenant)
                .await
                .map_err(door_error)?,
            None => agent.scope.clone(),
        };
        app.api
            .registry
            .read_each(db, &agent.scope, &scope, &reads)
            .await
            .map_err(api_error)
    }
    .await;
    let targets = read_targets(&app, &reads, result.as_ref().ok());
    let named = keys(&reads);
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    let result = with_record_urls(&app, named_setup_tenant(result, setup));
    agent
        .answer(db, &named, Some("agent_api.read".into()), targets, result)
        .await
}

/// A platform operator's call on another tenant's setup answers that
/// tenant's id, so the answer never names the operator's own tenant instead.
pub(super) fn named_setup_tenant(
    result: Result<Value, Refusal>,
    setup: Option<i64>,
) -> Result<Value, Refusal> {
    result.map(|mut answer| {
        if let (Some(tenant), Value::Object(body)) = (setup, &mut answer) {
            body.insert("tenant_id".into(), json!(tenant));
        }
        answer
    })
}

/// The optional `tenant_id` a platform operator sends to run a call on
/// another tenant's setup (ADR 36); a value that is not a positive id is a
/// malformed request.
pub(super) fn setup_tenant(
    fields: &mut serde_json::Map<String, Value>,
) -> Result<Option<i64>, Refusal> {
    match fields.remove(bilibi_base::agent_api::TENANT_ARGUMENT) {
        None => Ok(None),
        Some(tenant) => tenant
            .as_i64()
            .filter(|tenant| *tenant > 0)
            .map(Some)
            .ok_or_else(invalid_request),
    }
}

/// The ordered list exactly as sent; a malformed list is a reviewable input
/// error, as the plan service reports its own bounds.
pub(super) fn operations(value: Value) -> Result<Vec<PlannedOperation>, Refusal> {
    key_inputs("operations", value)
}

/// The key/input list a body carries in `field`.
fn key_inputs(field: &str, value: Value) -> Result<Vec<PlannedOperation>, Refusal> {
    serde_json::from_value(value).map_err(|_| {
        refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"invalid_input","fields":{field:["must be a bounded non-empty list of key/input objects"]}}),
        )
    })
}

pub(super) fn keys(operations: &[PlannedOperation]) -> Vec<String> {
    operations.iter().map(|op| op.key.clone()).collect()
}
