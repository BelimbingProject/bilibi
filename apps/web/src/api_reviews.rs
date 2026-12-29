//! Open an editable review and check its receipt through the same operations as MCP.
use super::*;
use bilibi_base::agent_api::{mcp::Session, open_review};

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
    let agent = match authenticate(db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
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

pub(super) async fn status(State(app): State<App>, request: Request) -> Response {
    let mut db = app.pool.open();
    let trace = trace(&request);
    let headers = request.headers().clone();
    let agent = match authenticate(&mut db, &app, &headers, &trace, None).await {
        Ok(agent) => agent,
        Err(refusal) => return refusal.into_response(),
    };
    db.release();
    let fields = body(request).await;
    let result = async {
        let authority = Grant {
            records: &app.api.records,
            access: &app.api.access,
            claims: &agent.claims,
            trace: &agent.trace,
        };
        app.api
            .reviews
            .status(&mut db, &agent.scope, &fields?, &app.api.plans, &authority)
            .await
            .map_err(api_error)
    }
    .await;
    agent
        .answer(
            &mut db,
            &["review_status"],
            Some("agent_api.review_status".into()),
            Vec::new(),
            with_record_urls(&app, result),
        )
        .await
}
