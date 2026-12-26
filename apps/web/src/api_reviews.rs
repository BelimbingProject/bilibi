//! Versioned HTTP API endpoints for editable write reviews (`POST /api/v1/reviews`
//! and `GET /api/v1/reviews/{id}`), sharing the exact owner validation, session
//! binding, same-origin `review_url`, and bounded status wait as MCP.
use super::*;
use bilibi_base::agent_api::{mcp::Session, open_review, valid_review_id};

fn extract_attempt(fields: &Map<String, Value>) -> (Vec<String>, Option<(String, Option<Value>)>) {
    if let Some(key) = fields.get("key").and_then(Value::as_str) {
        let entries = fields.get("entries").and_then(Value::as_array);
        let single = match entries.map(Vec::as_slice) {
            Some([only]) => Some((key.to_owned(), Some(only.clone()))),
            _ => Some((key.to_owned(), None)),
        };
        return (vec![key.to_owned()], single);
    }
    if let Some(ops) = fields.get("operations").and_then(Value::as_array) {
        let keys: Vec<String> = ops
            .iter()
            .filter_map(|step| step.get("key").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        let single = match ops.as_slice() {
            [only] => only
                .get("key")
                .and_then(Value::as_str)
                .map(|key| (key.to_owned(), only.get("input").cloned())),
            _ => None,
        };
        if !keys.is_empty() {
            return (keys, single);
        }
    }
    (vec!["review_entries".into()], None)
}

pub(super) async fn create(State(app): State<App>, request: Request) -> Response {
    let mut unit = app.pool.open();
    let db = &mut unit;
    let trace = trace(&request);
    let headers = request.headers().clone();
    let fields = body(request).await;
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    let mut named = vec!["review_entries".to_owned()];
    let result = async {
        let fields = fields?;
        let (keys, single) = extract_attempt(&fields);
        named = keys;
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        let session = Session {
            scope: &agent.scope,
            authority: &authority,
            step_up: &app.step_up,
            reviews: &app.api.reviews,
            chat: Some(app.api.access.as_ref()),
        };
        match open_review(
            db,
            &app.api.registry,
            &app.api.plans,
            &session,
            Value::Object(fields),
        )
        .await
        {
            Ok(card) => {
                let mut answer = json!({
                    "review_id": card["review_id"],
                    "review_url": card["review_url"],
                });
                if let Some(replaces) = card.get("replaces") {
                    answer["replaces"] = replaces.clone();
                }
                Ok(answer)
            }
            Err(err) => {
                let refused = door_error(err);
                match single {
                    Some((key, input)) => {
                        let attempt = Attempt {
                            key: &key,
                            input: input.as_ref(),
                        };
                        Err(guided(db, &app, &agent.scope, attempt, refused).await)
                    }
                    None => Err(refused),
                }
            }
        }
    }
    .await;
    let result = with_record_urls(&app, result);
    let named_refs: Vec<&str> = named.iter().map(String::as_str).collect();
    agent
        .answer(
            db,
            &named_refs,
            Some("agent_api.review_entries".into()),
            Vec::new(),
            result,
        )
        .await
}

pub(super) async fn status(
    State(app): State<App>,
    Path(id): Path<String>,
    uri: Uri,
    request: Request,
) -> Response {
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
        if query.keys().any(|key| key != "wait_seconds") {
            return Err(invalid_request());
        }
        let wait_seconds = match query.get("wait_seconds") {
            None => 0,
            Some(raw) => raw
                .parse::<u64>()
                .ok()
                .filter(|secs| *secs <= 25)
                .ok_or_else(|| {
                    api_error(bilibi_base::agent_api::invalid(
                        "wait_seconds",
                        "must be a whole number from 0 to 25",
                    ))
                })?,
        };
        if !valid_review_id(&id) {
            return Err(api_error(bilibi_base::agent_api::invalid(
                "review_id",
                "must be a 32-character lowercase hexadecimal review_id",
            )));
        }
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        app.api
            .reviews
            .status_at(
                &app.api.plans,
                db,
                &agent.scope,
                &authority,
                &id,
                wait_seconds,
            )
            .await
            .map_err(api_error)
    }
    .await;
    let idle = result.as_ref().is_ok_and(|(_, idle)| *idle);
    let result = with_record_urls(&app, result.map(|(answer, _)| answer));
    let mut response = agent
        .answer(
            db,
            &["review_status"],
            Some("agent_api.review_status".into()),
            Vec::new(),
            result,
        )
        .await;
    if let Some(exchange) = response.extensions_mut().get_mut::<Exchange>() {
        exchange.idle_poll = idle;
    }
    response
}
