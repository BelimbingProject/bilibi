//! The connection check every agent door answers.
use bilibi_system::Instance;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

/// The longest message `hello` echoes.
pub const HELLO_MESSAGE_LIMIT: usize = 200;
/// What `hello` answers at every agent door (`/mcp` tool, `GET
/// /api/v1/hello`, the CLI): the caller's message, which Bilibi this is,
/// the active working context (`tenant_id`, and `work_company_id` when a
/// working company is active on the scope), and for an agent connection the
/// live AI Connect permission and role cap.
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
        });
        if let Some(scope) = scope {
            body["tenant_id"] = json!(scope.tenant());
            if let Some(company) = scope.current_company() {
                body["work_company_id"] = json!(company.get());
            }
            if let Some(agent) = scope.agent() {
                body["permission"] = json!(agent.permission().code());
                body["permission_label"] = json!(agent.permission().label());
                body["permission_cap"] = json!(agent.permission_cap().code());
                body["permission_cap_label"] = json!(agent.permission_cap().label());
                body["settings_url"] = json!(crate::settings_url(instance));
            }
        }
        if let Some(company) = scope.and_then(Scope::current_company) {
            body["work_company_id"] = json!(company.get());
        }
        body
    })
}
