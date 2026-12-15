//! Paste-ready connection prompt.
//! Public installation details only; apps discover their own OAuth identity.
//!
//! Keep the connection contract here without tying it to host-specific commands.
use bilibi_system::Instance;

/// The MCP address of this Bilibi.
pub fn address(instance: &Instance) -> String {
    format!("{}/mcp", instance.origin)
}

/// The name a tool saves the connection under (`Instance::server_name`): dots
/// become hyphens and existing hyphens double, so two deployments never share
/// one saved sign-in.
pub fn server_name(instance: &Instance) -> String {
    instance.server_name()
}

/// Where a person types the code a device-flow app shows them.
pub fn device_page(instance: &Instance) -> String {
    format!("{}{}", instance.origin, crate::DEVICE_PAGE)
}

/// Concise connection guidance shared by the copy box and exported setup skill.
pub(super) fn connection_guidance(instance: &Instance) -> String {
    let address = address(instance);
    format!(
        "Reuse your saved connection if you already have one. Otherwise sign in via OAuth or device flow for `{address}` (built-in client ID: `{client}`, pass your name as `agent_id`, approval page: {device}) and save the credentials for reuse. Never ask me for my password or 2FA code in chat — send me the approval or confirmation link instead.",
        client = crate::CLIENT_ID,
        device = device_page(instance),
    )
}

pub fn prompt(instance: &Instance) -> String {
    let (address, name) = (address(instance), server_name(instance));
    format!(
        "Connect to my Bilibi workspace over MCP.\n\n\
Server name: {name}\n\
Server URL: {address}\n\n\
{guidance}\n\n\
Once connected, call `hello` and tell me what it returned. Then keep listening for Bilibi AI Chat messages with `chat_next`.",
        guidance = connection_guidance(instance),
    )
}
