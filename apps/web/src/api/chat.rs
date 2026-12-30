//! The `/api/v1/chat` endpoints.
use super::*;

pub(super) fn chat_error(err: bilibi_base::agent_api::ChatError) -> Refusal {
    use bilibi_base::agent_api::ChatError;
    match err {
        ChatError::Refusal(refused) => {
            let status =
                StatusCode::from_u16(refused.status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
            refusal(
                status,
                json!({"error": refused.code, "message": refused.message}),
            )
        }
        ChatError::Unauthorized => refused(),
        ChatError::NotFound => error(StatusCode::NOT_FOUND, "not_found"),
        ChatError::Forbidden => error(StatusCode::FORBIDDEN, "forbidden"),
        ChatError::Invalid { field, message } => refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_input", "fields": [{"field": field, "message": message}]}),
        ),
        ChatError::Backend(err) => unavailable(&err),
    }
}

pub(super) async fn chat_next(State(app): State<App>, request: Request) -> Response {
    use bilibi_base::agent_api::{ChatNextInput, ChatTransport as _};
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
    let result = async {
        let fields = fields?;
        let input: ChatNextInput =
            serde_json::from_value(Value::Object(fields)).map_err(|_| invalid_request())?;
        app.api
            .access
            .next(db, &agent.scope, input)
            .await
            .map_err(chat_error)
    }
    .await;
    let idle = result.as_ref().is_ok_and(is_idle_poll);
    let mut response = agent
        .answer_chat(
            db,
            &["chat_next"],
            Some("agent_api.chat_next".into()),
            result,
        )
        .await;
    if let Some(exchange) = response.extensions_mut().get_mut::<Exchange>() {
        exchange.idle_poll = idle;
    }
    response
}

/// True when a `chat_next` answer carries empty `messages` and `acked` lists.
pub(crate) fn is_idle_poll(answer: &Value) -> bool {
    ["messages", "acked"]
        .iter()
        .all(|field| answer[*field].as_array().is_some_and(Vec::is_empty))
}

pub(super) async fn chat_reply(State(app): State<App>, request: Request) -> Response {
    use bilibi_base::agent_api::{ChatReplyInput, ChatTransport as _};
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
    let result = async {
        let fields = fields?;
        let input: ChatReplyInput =
            serde_json::from_value(Value::Object(fields)).map_err(|_| invalid_request())?;
        app.api
            .access
            .reply(db, &agent.scope, input)
            .await
            .map_err(chat_error)
    }
    .await;
    agent
        .answer_chat(
            db,
            &["chat_reply"],
            Some("agent_api.chat_reply".into()),
            result,
        )
        .await
}
