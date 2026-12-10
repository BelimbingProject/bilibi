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

/// One sentence naming this Bilibi once, then what a change here does. The
/// role is spoken only once: a label that is just the role's name (`Dev` on a
/// Dev copy) is not repeated.
pub fn identity(instance: &Instance) -> String {
    let role = instance.role;
    let text = if instance.label.eq_ignore_ascii_case(role.label()) {
        format!("This installation is {}. {}", role.kind(), role.effect())
    } else {
        format!(
            "This installation is called \"{}\" and is {}. {}",
            instance.label,
            role.kind(),
            role.effect()
        )
    };
    text.trim_end().to_owned()
}

/// Sign-in and recovery guidance shared by the copy box and exported setup skill.
// TODO(copy): the `core.agent.chat.show` sentence, the `ai_session_ended` sentence and the `chat_next` polling sentence.
pub(super) fn connection_guidance(instance: &Instance) -> String {
    let address = address(instance);
    let settings = format!("{}/settings/ai-connections", instance.origin);
    format!(
        "Reuse the host's saved Bilibi connection first. Keep renewable credentials in the host's secure store, if supported. Renew silently with the same client and resource; save the rotated credentials together. Do not ask for device approval again for an ordinary token expiry, a new chat or a restart when the grant can still be renewed.\n\
For a new connection, use the host's supported sign-in. Prefer device authorization when the host supports it; request it for the exact MCP resource `{address}`, using its registered device client or the built-in client ID `{client}`. Show the short `user_code` and the returned `verification_uri_complete` link so the person can check the code and approve in the browser on the device they are using. Manual entry at {device} is a fallback, not a required step. Keep `device_code` and tokens in the client; do not ask the person for a password or token. If the host requires browser OAuth with PKCE instead, use its supported callback. A callback on this computer is only for a client that can receive it here.\n\
Check with authenticated `hello`; a public handshake does not count. On any refusal, keep the person's draft and act on the exact answer instead of reconnecting blindly:\n\
- `401 invalid_token` with `reason: \"access_token_expired\"`: renew silently with the saved refresh token and retry without asking the person to reconnect.\n\
- `401 invalid_token` with `reason: \"connection_ended\"`: tell the person the recorded `end_reason` (password reset, revoked, replaced or refresh token reused), keep their draft, and ask them to reconnect. If your client handles the 401 internally and only says to sign in again without showing Bilibi's response body, tell the person the connection may have ended, point them to {settings} to see why, keep their draft, and ask them to reconnect.\n\
- `400 invalid_grant` from renewal: the refresh token may belong to an ended or replaced connection. Keep the draft, point the person to {settings} to see the recorded reason, and ask them to reconnect.\n\
- `403 ai_switched_off`: keep the existing connection and draft, direct the person to {settings} to turn it on, then retry. `403 ai_session_ended`: the browser session ended. Keep the connection and draft, ask the person to sign in again in the browser, then retry. Do not describe that as the connection being switched off. For `403 ai_tenant_off`, keep the connection and draft and tell the person a tenant administrator turned AI Connect off for this tenant.\n\
- Keep calling `chat_next` for as long as this conversation should receive messages. Wait up to 25 seconds, then call again. A call that returns no messages is still listening. Stopping the poll leaves new messages queued.\n\
- To show the person a page, call `core.agent.chat.show`. Use `place` `main` only when they asked to be shown a page, and pass that message's `message_id`: it moves the main tile of the workspace where this chat is open, and one Back step returns them to the previous page. Otherwise use `place` `link` (a Show link in the chat) or `place` `tile` (a new tile). Do not replace the page they are on unless they asked. Only a path on this Bilibi. If the answer says no chat window is open, say so once and do not keep retrying.\n\
- `409 tenant_unavailable`: keep the existing connection and draft, tell the person their access to that working tenant is unavailable, and ask them to restore access or switch tenant before retrying.\n\
- `429 rate_limited`: keep the existing connection and draft, wait for `Retry-After`, and retry without reconnecting.\n\
State the exact `permission_label` from `hello` or `plan` and never claim a higher level. Ask before saving needs the usual review for every write. Save without asking and Full access may commit valid plans with `without_review: true`. The person can ask you to run `core.agent.permission.set` to change the level up to their role's `permission_cap`; a raise returns a Bilibi link where they enter 2FA, and a lower level applies immediately. Wait on `core.agent.confirm.status`. Switching tenants keeps the connection’s permission level, subject to the destination tenant’s role limits. Actions that always need 2FA still ask for it. When any write returns `step_up_required` with a `confirm_url`, direct the person to enter their 2FA code there instead of chat (never ask for 2FA codes in chat), then wait on `core.agent.confirm.status` and retry.",
        client = crate::CLIENT_ID,
        device = device_page(instance),
    )
}

pub fn prompt(instance: &Instance) -> String {
    let (address, name) = (address(instance), server_name(instance));
    format!(
        "Connect to my business application over MCP.\n\n\
{identity}\n\
Server name: {name}\n\
Server URL: {address}\n\n\
{guidance}\n\n\
Tell me what `hello` returned, or the exact error.",
        identity = identity(instance),
        guidance = connection_guidance(instance),
    )
}
