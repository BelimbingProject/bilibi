//! `core.agent.chat.show`: the AI bot shows the person a page in the workspace
//! where their chat tile is open.
//!
//! A read, not a reviewed write: showing a page must not open a review card.
//! The exchange log is the history. The workspace checks the person's access
//! again when it applies the move.
use crate::contributions::CHAT_VIEW;
use bilibi_agent_api::{
    invalid, json::Output, Channels, Definitions, Error as AgentError, Handler, Operation,
    OperationFuture, ReadHandler, DEFINITIONS,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::Db;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::{Channel, Scope};
use bilibi_tiling::{admit_page, deliver, page_target, Admit, Delivery, Place};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const SHOW: &str = "core.agent.chat.show";
const ANCHOR: &str = "/ai/chat";
const ASK_WINDOW: Duration = Duration::from_secs(15 * 60);

const AGENT_ONLY: Channels = Channels::Only {
    channels: &[Channel::Api, Channel::Mcp],
    reason: "The calling AI bot shows a page in the person's open chat window.",
};

// TODO(copy): said when no workspace has the chat tile open.
const NO_WINDOW: &str = "No chat window is open. Open the chat beside the page, then ask again.";
// TODO(copy): said when place is main without a recent message from the person.
const NOT_ASKED: &str =
    "Move the main tile only after the person asks to be shown a page. Offer a Show link or open a new tile.";
// TODO(copy): said when the chat is the only tile, so the page opens in a new tile.
const OPENED_TILE: &str = "A new tile is opening that page. Back returns to the previous layout.";
// TODO(copy): said when the main tile will change.
const OPENED_MAIN: &str = "The main tile is opening that page. Back returns to the previous page.";
// TODO(copy): said when a Show link was added in the chat.
const OFFERED: &str = "A Show link is in the chat.";

static USED: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "A same-origin Bilibi page path, including its query when the page needs one. No other site, and not /workspace."
            },
            "place": {
                "type": "string",
                "enum": ["main", "tile", "link"],
                "description": "main replaces the main tile and requires message_id from a message the person just sent asking to be shown a page. tile opens a new tile. link puts a Show link in the chat and does not move the page they are on."
            },
            "message_id": {
                "type": "string",
                "description": "The id of the person's chat message that asked to be shown a page. Required for place main. Used once."
            }
        },
        "required": ["path", "place"],
        "additionalProperties": false
    })
}

fn output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "shown": {"type": "boolean"},
            "place": {"type": "string", "description": "main, tile or link when shown is true. The place actually used."},
            "reason": {"type": "string", "description": "no_chat_window, not_asked, forbidden or unserved when shown is false."},
            "path": {"type": "string"},
            "message": {"type": "string"}
        }
    })
}

fn answer(shown: bool, place: &str, reason: &str, path: &str, message: &str) -> Output {
    Output::from(json!({
        "shown": shown,
        "place": place,
        "reason": reason,
        "path": path,
        "message": message,
    }))
}

fn cannot(path: &str) -> String {
    format!("{path} cannot be opened in a tile.")
}

fn hex_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn forget(key: &str) {
    let mut used = USED.lock().unwrap_or_else(|poison| poison.into_inner());
    used.remove(key);
}

fn remember(key: &str) -> bool {
    let mut used = USED.lock().unwrap_or_else(|poison| poison.into_inner());
    let now = Instant::now();
    used.retain(|_, at| now.saturating_duration_since(*at) < ASK_WINDOW);
    if used.contains_key(key) {
        return false;
    }
    used.insert(key.to_owned(), now);
    true
}

struct ShowPage;

impl ReadHandler for ShowPage {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn on_unit(&self) -> bool {
        true
    }

    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let path = input
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let place = input.get("place").and_then(Value::as_str).unwrap_or("");
            if path.is_empty() {
                return Err(invalid("path", "Name the page path."));
            }
            let place = match place {
                "main" => Place::Main,
                "tile" => Place::Tile,
                "link" => Place::Link,
                _ => return Err(invalid("place", "Use main, tile or link.")),
            };
            if !page_target(path) {
                return Ok(answer(false, "", "unserved", path, &cannot(path)));
            }
            let Some(agent) = scope.agent() else {
                return Err(AgentError::Forbidden);
            };
            if scope.impersonator().is_some() {
                return Ok(answer(
                    false,
                    "",
                    "forbidden",
                    path,
                    "AI Chat is not available while viewing as someone else.",
                ));
            }
            let message_key = if place == Place::Main {
                let message_id = input
                    .get("message_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !hex_id(message_id) || !asked(db, scope, agent.connection(), message_id).await? {
                    return Ok(answer(false, "", "not_asked", path, NOT_ASKED));
                }
                Some(format!("{}:{message_id}", scope.tenant()))
            } else {
                None
            };
            let client = db
                .get()
                .await
                .map_err(bilibi_database::Error::from)
                .map_err(AgentError::Backend)?;
            let capabilities = effective_capabilities(&**client, scope)
                .await
                .map_err(AgentError::Backend)?;
            let operator = match bilibi_tenancy::prove_operator(&**client, scope).await {
                Ok(_) => true,
                Err(bilibi_database::Error::Forbidden) => false,
                Err(error) => return Err(AgentError::Backend(error)),
            };
            let owner = match bilibi_tenancy::prove_owner(&**client, scope).await {
                Ok(_) => true,
                Err(bilibi_database::Error::Forbidden) => false,
                Err(error) => return Err(AgentError::Backend(error)),
            };
            if let Some(key) = &message_key {
                if !remember(key) {
                    return Ok(answer(false, "", "not_asked", path, NOT_ASKED));
                }
            }
            match admit_page(&capabilities, operator, owner, path) {
                Admit::Open => {}
                other => {
                    if let Some(key) = &message_key {
                        forget(key);
                    }
                    let reason = match other {
                        Admit::Forbidden => "forbidden",
                        _ => "unserved",
                    };
                    return Ok(answer(false, "", reason, path, &cannot(path)));
                }
            }
            match deliver(scope.tenant(), scope.user(), ANCHOR, path, place) {
                Delivery::NoWindow => {
                    if let Some(key) = &message_key {
                        forget(key);
                    }
                    Ok(answer(false, "", "no_chat_window", path, NO_WINDOW))
                }
                Delivery::Accepted { place } => {
                    let message = match place {
                        "main" => OPENED_MAIN,
                        "tile" => OPENED_TILE,
                        _ => OFFERED,
                    };
                    Ok(answer(true, place, "", path, message))
                }
            }
        })
    }
}

async fn asked(
    db: &Db,
    scope: &Scope,
    connection: i64,
    message_id: &str,
) -> std::result::Result<bool, AgentError> {
    let client = db
        .get()
        .await
        .map_err(bilibi_database::Error::from)
        .map_err(AgentError::Backend)?;
    let row = client
        .query_opt(
            "SELECT connection_id FROM core_agent_chat_messages \
             WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND direction='staff' \
               AND erased_at IS NULL AND created_at > now() - interval '15 minutes'",
            &[&message_id, &scope.tenant(), &scope.user()],
        )
        .await
        .map_err(bilibi_database::Error::from)
        .map_err(AgentError::Backend)?;
    Ok(row.is_some_and(|row| row.get::<_, i64>(0) == connection))
}

// TODO(copy): the operation title and summary are shown in activity and to the AI bot.
inventory::submit! { Contribution::new(DEFINITIONS, "core/agent.chat.show", Provenance { module: "core/agent", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation {
            key: SHOW,
            title: "Show a page in the workspace",
            summary: "Show the person a Bilibi page in the workspace where their chat tile is open. Use place main only when they asked to be shown a page, and pass that message's message_id. Otherwise use link (a Show link in the chat) or tile (a new tile). One Back step returns them to the previous page. The page must be one they can open. If no chat window is open, the answer says so; do not retry in a loop.",
            keywords: &["show page", "workspace", "tile", "chat", "AI bot"],
            capability: CHAT_VIEW,
            input: input_schema,
            output: output_schema,
            handler: Handler::Read(&ShowPage),
            channels: AGENT_ONLY,
            step_up: &[],
        },
    ],
    guides: &[],
}) }
