//! The connection check every agent door answers.
use bilibi_system::Instance;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

/// The longest message `hello` echoes.
pub const HELLO_MESSAGE_LIMIT: usize = 200;
/// What `hello` answers at every agent door (`/mcp` tool, `GET
/// /api/v1/hello`, the CLI): the caller's message, which Bilibi this is, and
/// for an agent connection whether "Save without asking me" is currently on.
/// It reads no business data and needs no capability, so a working call
/// proves the transport and the session; a later refusal of a business
/// operation is then a permission answer. `None` when the message is longer
/// than [`HELLO_MESSAGE_LIMIT`] characters.
pub fn hello(instance: &Instance, scope: Option<&Scope>, message: Option<&str>) -> Option<Value> {
    let message = message.unwrap_or("hello");
    (message.chars().count() <= HELLO_MESSAGE_LIMIT).then(|| {
        let mut body = json!({
            "message": message,
            "server_name": instance.server_name(),
            "instance": instance.agent_json(),
        });
        if let Some(agent) = scope.and_then(Scope::agent) {
            body["save_without_asking"] = json!(agent.save_without_asking());
            body["save_without_asking_until"] = json!(agent
                .save_without_asking_until()
                .and_then(crate::utc_rfc3339));
            body["settings_url"] = json!(crate::settings_url(instance));
        }
        body
    })
}
