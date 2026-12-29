//! A person's OAuth grants, never a second identity. Codes and tokens are stored
//! only as SHA-256 digests. Row locks serialize approval, redemption, rotation,
//! replay and revocation; spent refresh digests remain so a replay after the
//! grace period ends the grant. Authentication is proven afresh at the Web edge: this module returns
//! claims, not an authenticated scope. A stated agent ID labels a request and
//! never authenticates it. The granting account and its party facets are
//! reproved through the injected Tenancy providers on every issuance
//! (`base/tenancy.authentication`, `base/tenancy.parties`); this module runs no
//! SQL against Core account, company or person tables.
mod ai_status;
mod auto_save;
mod bot_state;
mod chat;
mod chat_about;
mod chat_panels;
mod chat_privacy;
mod chat_push;
mod chat_push_ops;
mod chat_push_ui;
mod chat_shutoff;
mod chat_thread;
mod chat_transport;
mod chat_wake;
mod chat_web;
mod confirm_page;
mod confirmations;
mod connect_log;
mod connections_ops;
mod contributions;
mod current_page;
mod device_page;
mod directory;
mod oauth_client;
mod plugin;
mod portable;
mod provider;
mod standing;
mod working;
use provider::prove_provider;
mod registration;
mod retention;
mod reviews_ui;
mod role_caps;
mod role_caps_ui;
mod save_without_asking_ui;
mod secrets;
mod setup_prompt;
mod show_page;
mod tenant_switch;
mod tenant_switch_ui;
mod throttle;
mod web;
pub use auto_save::SET_HANDLE;
pub use chat::{
    chat_app_listening, AddressableApp, ChatMessage, ConversationDetail, ConversationSummary,
    Outgoing, CHAT_LISTENING, CHAT_MAX_CONVERSATIONS, CHAT_MAX_QUEUED, CHAT_REPLIES_PER_MINUTE,
    CHAT_RETENTION_DAYS,
};
pub use chat_push_ops::SET_CHAT_PUSH;
pub use connections_ops::{LIST_CONNECTIONS, REVOKE_CONNECTION, SWITCH_OFF_CONNECTION};
pub use contributions::MANAGE;
pub use current_page::CURRENT_PAGE;
pub use oauth_client::{proof, AuthorizationRequest, AuthorizeParams, ClientRegistration};
pub use plugin::{
    AgentPlugins, Archive, ExportError, Harness, PackageFile, PluginError, PLUGIN_SERVICE, USAGE,
};
pub use role_caps::{LIST_ROLE_CAPS, MANAGE_PERMISSION_CAPS, ROLE_PERMISSION_CAPS, SET_ROLE_CAP};
/// `code_challenge` is the S256 form a public client sends for its verifier.
pub use secrets::{digest_base64 as code_challenge, normalize_user_code};
pub use tenant_switch::{MANAGE_TENANT_SWITCH, SWITCH_OFF_TENANT_AI, TENANT_AI_ENABLED};
pub use throttle::Throttle;

use connect_log::{Trail, Who};

use bilibi_database::{
    Change, Context, Db, Error, MutationBoundary, MutationTransaction, Principal, Result,
};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_settings::Settings;
use bilibi_tenancy::{
    AccountKind, Authentication, ClientIdentity, PartyProofs, ProofClient, Scope, SelfReport,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::SystemTime};
use tokio_postgres::{GenericClient, Row, Transaction};

/// The built-in public client: no secret and no installation registration.
pub const CLIENT_ID: &str = "bilibi-native";
/// The ChatGPT plugin ZIP, served by `core/agent`. It lives here so the
/// AI Connect page and the status bar link the address the download owns.
pub const PLUGIN_DOWNLOAD: &str = "/settings/chatgpt-plugin/download";
/// The page where a person types the code a device-flow app shows; the
/// `verification_uri` of a device authorization.
pub const DEVICE_PAGE: &str = "/oauth/device";
pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const OAUTH_SCOPE: &str = "bilibi";
/// Protocol contracts, not operator settings.
pub const DEVICE_SECONDS: i64 = 600;
pub const POLL_INTERVAL_SECONDS: i32 = 5;
pub const SLOW_DOWN_SECONDS: i32 = 5;
/// User codes one account may look up in a minute on each node. A code has 40
/// random bits and lasts ten minutes, so this bound makes guessing one
/// hopeless while leaving room for mistyped codes.
pub const DEVICE_LOOKUPS_PER_MINUTE: u32 = 30;
/// The name shown for a device request that stated none, as for a
/// registration without `client_name`.
pub const DEFAULT_APP: &str = "AI bot";
/// Base Step-up operation: approving an AI connection, on either consent
/// page. Tenants turn it on; the policy decides, never this module.
pub const STEP_UP_APPROVE: &str = "core.agent.connection.approve";
bilibi_step_up::declare!(
    "core/agent",
    bilibi_step_up::Operation::new(STEP_UP_APPROVE, "Approve an AI connection").off_by_default()
);
/// Base Step-up operation: raising an AI connection permission. Tenants turn
/// it on if they want 2FA when raising a connection's permission level.
pub const STEP_UP_PERMISSION: &str = "core.agent.connection.permission";
bilibi_step_up::declare!(
    "core/agent",
    bilibi_step_up::Operation::new(STEP_UP_PERMISSION, "Raise an AI connection permission")
        .off_by_default()
);
pub const ACCESS_TOKEN_SECONDS: i64 = 86_400;
/// Seconds after a refresh token's first rotation during which the same client
/// and resource may present it again (covering concurrent client processes and
/// network retries) without triggering replay revocation.
pub const REFRESH_REUSE_GRACE_SECONDS: i64 = 60;
/// Associated-data owner for the sealed successor pair of a rotation.
const GRACE_SUCCESSOR: &str = "core/agent.refresh-successor";
pub const SEEN_LIMIT: usize = 20;
pub const UNSTATED: &str = "(not stated)";
/// How long a registration outlives its last use or its last connection.
pub const UNUSED_CLIENT_DAYS: i32 = 30;
pub const AUTHORIZATION_CODE_SECONDS: &str = "agent_access.authorization_code_seconds";
pub const OAUTH_REQUESTS_PER_MINUTE: &str = "agent_access.oauth_requests_per_minute";
pub const MIGRATION: (&str, &str) = (
    "core-agent-access-001",
    include_str!("../migrations/001-agent-access.sql"),
);
pub const SELF_REPORT_MIGRATION: (&str, &str) = (
    "core-agent-access-002-self-reported-agent",
    include_str!("../migrations/002-self-reported-agent.sql"),
);

/// OAuth error codes (RFC 6749, RFC 8628, RFC 6750) plus the consent-page
/// refusals. `Display` is the wire code; `Other` keeps the storage failure.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("invalid_request")]
    InvalidRequest,
    #[error("invalid_client")]
    InvalidClient,
    /// A client ID metadata document that Bilibi cannot use. The words finish
    /// "The app's client metadata document ..." on the consent page.
    #[error("invalid_client")]
    ClientDocument(&'static str),
    #[error("unauthorized_client")]
    UnauthorizedClient,
    #[error("invalid_client_metadata")]
    InvalidClientMetadata,
    #[error("invalid_grant")]
    InvalidGrant,
    #[error("authorization_pending")]
    AuthorizationPending,
    #[error("slow_down")]
    SlowDown,
    #[error("expired_token")]
    ExpiredToken,
    #[error("access_denied")]
    AccessDenied,
    #[error("invalid_redirect_uri")]
    InvalidRedirectUri,
    #[error("unsupported_response_type")]
    UnsupportedResponseType,
    #[error("invalid_target")]
    InvalidTarget,
    #[error("invalid_scope")]
    InvalidScope,
    #[error("invalid_token")]
    InvalidToken,
    /// The presented access token belongs to a connection that has ended.
    /// Returned only to the holder of that connection's token for the matching
    /// resource, so clients can tell the person why it ended instead of
    /// treating it as a normal token expiry.
    #[error("invalid_token")]
    ConnectionEnded {
        connection: i64,
        end_reason: Option<String>,
    },
    /// The presented access token has expired while its connection is still
    /// live, so the client should renew silently with its saved refresh token.
    #[error("invalid_token")]
    AccessTokenExpired,
    #[error("invalid_user_code")]
    InvalidUserCode,
    #[error("person_required")]
    PersonRequired,
    #[error("not_found")]
    NotFound,
    #[error("handle_taken")]
    HandleTaken,
    /// The other tenant the connection worked in is no longer available to
    /// its person; the connection remains in its working tenant.
    #[error("tenant_unavailable")]
    TenantUnavailable,
    /// An administrator turned AI Connect off in the working or target tenant.
    #[error("ai_tenant_off")]
    TenantOff,
    /// The requested AI Connect permission exceeds the account's live role cap.
    #[error("permission_capped")]
    PermissionCapped(bilibi_tenancy::AgentPermission),
    #[error(transparent)]
    Other(#[from] Error),
}
impl From<tokio_postgres::Error> for OAuthError {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}
impl From<bilibi_database::PoolError> for OAuthError {
    fn from(error: bilibi_database::PoolError) -> Self {
        Error::from(error).into()
    }
}
/// A refused identity proof is an invalid grant; storage failures stay visible.
pub(crate) fn refused(error: Error) -> OAuthError {
    match error {
        Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid => {
            OAuthError::InvalidGrant
        }
        other => OAuthError::Other(other),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Approve,
    Deny,
}
/// The raw codes leave the service only here.
#[derive(Clone, Debug)]
pub struct DeviceStart {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: i64,
    pub interval: i32,
}
/// What the consent page shows for a pending user code.
#[derive(Clone, Debug)]
pub struct DeviceReview {
    pub agent_id: String,
    pub expires_at: SystemTime,
}
/// The raw tokens leave the service only here.
#[derive(Clone, Debug)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: &'static str,
    pub expires_in: i64,
    pub scope: Option<String>,
}
/// The pair a rotation issued, kept sealed on the spent token for the grace
/// window so a concurrent reuse, from any process, returns the same grant.
#[derive(Deserialize)]
struct GraceSuccessor {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
    scope: Option<String>,
}

/// Stable claims of a live access token, before any tenant scope exists. The
/// host's agent authentication (E5) seals these into a scope with an agent
/// facet; they are never a scope themselves.
#[derive(Clone, Debug)]
pub struct AgentClaims {
    pub connection: i64,
    pub tenant: i64,
    pub user: i64,
    pub identity: Option<i64>,
    pub organisation: Option<OrganisationId>,
    pub person: Option<PersonId>,
    /// The browser session currently holding this connection's switch.
    pub enabled_session: Option<String>,
}
/// A live tenant-bound connection in another active staff membership, read-only.
#[derive(Clone, Debug)]
pub struct MembershipConnection {
    pub id: i64,
    pub label: String,
    pub tenant: String,
    pub enabled: bool,
    pub tenant_ai_enabled: bool,
}

/// Latest refusal recorded for an AI connection.
#[derive(Clone, Debug)]
pub struct ConnectionRefusal {
    pub code: String,
    pub occurred_at: SystemTime,
    /// The tenant where the refusal occurred (never shown after a tenant switch).
    pub tenant: Option<i64>,
}

/// Single source mapping recorded `end_reason` values to `(wire_category, words)`.
pub(crate) fn end_reason_info(reason: Option<&str>) -> (&'static str, &'static str) {
    match reason {
        Some("password_reset") => ("password_reset", "you reset your password"),
        Some("password_changed") => ("password_changed", "you changed your password"),
        Some("signed_out") => ("signed_out", "you signed out"),
        Some("turned_off") => ("revoked", "you revoked it"),
        Some("replaced") => ("replaced", "replaced by a newer connection"),
        Some("admin_action") => ("admin_action", "an administrator revoked it"),
        Some("account_change") => ("account_change", "your account was changed"),
        Some("security_event") => (
            "refresh_token_reused",
            "someone reused the connection credentials",
        ),
        _ => ("revoked", "it was revoked"),
    }
}

/// Revoked connection status text for the AI Connect page. The person's own
/// Revoke (stored as `turned_off`) reads "Revoked by you": the page also has a
/// Switch off action, which pauses a connection and never ends it.
pub(crate) fn end_reason_status(reason: Option<&str>) -> String {
    match reason {
        Some("turned_off") => "Revoked by you".to_owned(),
        Some(raw) => format!("Revoked: {}", end_reason_info(Some(raw)).1),
        None => "Revoked".to_owned(),
    }
}

/// Plain-English refusal reason in lower case (keeping proper names), for the
/// AI Connect "Latest refusal" cell (which raises the first letter) and
/// [`refusal_words`].
pub(crate) fn refusal_reason(code: &str) -> &'static str {
    match code {
        "ai_switched_off" => "app is switched off",
        "ai_tenant_off" => "AI Connect is turned off for this tenant",
        "tenant_unavailable" => "working tenant is unavailable",
        "forbidden" => "permission denied",
        "channel_not_allowed" => "this action is not available to this AI bot",
        "review_required" => "requires review before saving",
        "step_up_required" => "2FA confirmation required",
        "connection_ended:password_reset" => "connection ended (you reset your password)",
        "connection_ended:password_changed" => "connection ended (you changed your password)",
        "connection_ended:signed_out" => "connection ended (you signed out)",
        "connection_ended:revoked" => "connection ended (revoked)",
        "connection_ended:replaced" => "connection ended (replaced by a newer connection)",
        "connection_ended:admin_action" => "connection ended (an administrator revoked it)",
        "connection_ended:account_change" => "connection ended (your account was changed)",
        "connection_ended:refresh_token_reused" => {
            "connection ended (someone reused the connection credentials)"
        }
        _ => "refused",
    }
}

/// Plain-English label for a connection's latest refusal in the status-bar AI
/// panel.
pub(crate) fn refusal_words(code: &str) -> String {
    match refusal_reason(code) {
        "refused" => "Refused".to_owned(),
        reason => format!("Refused: {reason}"),
    }
}

impl OAuthError {
    /// Structured `401 invalid_token` payload for a known-token refusal, plus
    /// `(connection_id, refusal_code)` when the refusal should be recorded on
    /// the connection. Ordinary access-token expiry is not recorded so healthy
    /// connections do not appear refused during normal hourly renewal.
    pub fn invalid_token_refusal(&self) -> Option<(Option<(i64, String)>, Value)> {
        match self {
            Self::ConnectionEnded {
                connection,
                end_reason,
            } => {
                let (category, words) = end_reason_info(end_reason.as_deref());
                let code = format!("connection_ended:{category}");
                Some((
                    Some((*connection, code)),
                    json!({
                        "error": "invalid_token",
                        "reason": "connection_ended",
                        "end_reason": category,
                        "error_description": format!(
                            "This AI connection ended: {words}. Connect again to continue; keep the person's draft."
                        ),
                    }),
                ))
            }
            Self::AccessTokenExpired => Some((
                None,
                json!({
                    "error": "invalid_token",
                    "reason": "access_token_expired",
                    "error_description": "This access token has expired. Renew it with your saved refresh token and retry without reconnecting.",
                }),
            )),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionSummary {
    pub id: i64,
    pub agent_id: String,
    /// The name the person chose. Defaults to the name reported at connection.
    pub label: String,
    /// The `@handle` used to address this connection in AI Chat.
    pub handle: String,
    /// Other IDs this connection stated, with the UTC time each was first seen.
    pub seen_agent_ids: BTreeMap<String, String>,
    /// Distinct self-reported `harness/model-version-effort` values, with the
    /// UTC time each was first seen: what the agent says it is. Shown labelled
    /// self-reporting; never authority.
    pub self_reported_agents: BTreeMap<String, String>,
    pub observed_clients: BTreeMap<String, String>,
    pub approved_client: String,
    pub enabled: bool,
    /// Live effective permission (stored permission capped by active roles).
    pub permission: bilibi_tenancy::AgentPermission,
    /// Stored permission chosen by the person for this connection.
    pub stored_permission: bilibi_tenancy::AgentPermission,
    /// Highest permission allowed by the account's live roles in the working tenant and company.
    pub permission_cap: bilibi_tenancy::AgentPermission,
    pub working_available: bool,
    /// Whether AI Connect is currently enabled in this connection's working tenant.
    pub working_tenant_ai_enabled: bool,
    pub revoked_at: Option<SystemTime>,
    pub end_reason: Option<String>,
    pub last_refusal: Option<ConnectionRefusal>,
    pub created_at: SystemTime,
    /// The other tenant this connection works in (`core.agent.tenant.switch`),
    /// by name; `None` while it works in the viewer's current tenant.
    pub working_in: Option<String>,
    /// Whether signed push webhook delivery is configured for AI Chat.
    pub chat_push_configured: bool,
    /// Sanitized origin+path of the configured push address (never query or secret).
    pub chat_push_url: Option<String>,
    /// Optional deep link used for the Open button when push delivery is off.
    pub chat_app_url: Option<String>,
    pub chat_push_last_status: Option<i16>,
    pub chat_push_last_error: Option<String>,
    pub chat_push_last_at: Option<SystemTime>,
}

pub(crate) struct ConnectionWriteOutcome {
    pub id: i64,
    pub agent_id: String,
    pub label: String,
}
/// Form fields of a PKCE code redemption, as the host decodes them.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct CodeExchange {
    pub code: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_verifier: String,
    pub resource: String,
}

/// Revoke only the live, matching grants the person reviewed, in the approval
/// transaction. The third value is the permission the replacement starts
/// with: the lowest the person had left a replaced connection at, so
/// connecting again never raises what they lowered; `Full` when nothing is
/// replaced (ADR 43).
async fn replace_connections(
    sql: &Transaction<'_>,
    tenant: i64,
    user: i64,
    identity: Option<i64>,
    name: &str,
    ids: &[i64],
) -> Result<(Vec<Change>, Vec<String>, bilibi_tenancy::AgentPermission)> {
    let rows = sql.query(
        "WITH replaced AS (SELECT id,permission_level FROM core_agent_connections WHERE (($5::bigint IS NOT NULL AND identity_id=$5) OR (identity_id IS NULL AND tenant_id=$1 AND user_id=$2)) AND agent_id=$3 AND id=ANY($4) AND revoked_at IS NULL FOR UPDATE) UPDATE core_agent_connections c SET revoked_at=now(),end_reason='replaced',enabled_session_id=NULL,permission_level='review',chat_push_url=NULL,chat_push_secret=NULL,updated_at=now() FROM replaced WHERE c.id=replaced.id RETURNING c.id,replaced.permission_level",
        &[&tenant, &user, &name, &ids, &identity],
    ).await?;
    let revoked_ids: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    let mut level = bilibi_tenancy::AgentPermission::Full;
    for row in &rows {
        let kept = permission_from_code(row.get(1)).map_err(|_| Error::Internal)?;
        level = level.min(kept);
    }
    if revoked_ids.is_empty() {
        return Ok((Vec::new(), Vec::new(), level));
    }
    bilibi_agent_api::Reviews::end_connections_in(
        sql,
        &revoked_ids,
        "The AI connection was revoked.",
    )
    .await?;
    let cancelled = confirmations::cancel_pending_in(sql, &revoked_ids).await?;
    let (_, chat_changes) = crate::chat_shutoff::fail_queued_for_connections_in(
        sql,
        &revoked_ids,
        None,
        crate::chat::REASON_REVOKED,
    )
    .await?;
    let mut changes = delete_connection_tokens(sql, &revoked_ids).await?;
    changes.extend(chat_changes);
    changes.extend(revoked_ids.into_iter().map(|id| {
        change(
            "agent_connection",
            id,
            json!({"revoked":false}),
            json!({"revoked":true,"reason":"replaced"}),
        )
    }));
    Ok((changes, cancelled, level))
}
enum GrantLock {
    None,
    Shared,
    Exclusive,
}

/// `core/agent.grants`: the owner API behind the device, consent,
/// token and connection pages and the host OAuth endpoints.
pub struct AgentAccess {
    notices: Arc<bilibi_notifications::NotificationBoundary>,
    mutations: Arc<MutationBoundary>,
    settings: Arc<Settings>,
    authentication: Arc<Authentication>,
    parties: Arc<PartyProofs>,
    integration: Arc<bilibi_integration::Integration>,
    sessions: Arc<bilibi_session::Sessions>,
    users: Arc<bilibi_user::UserService>,
    reviews: Arc<bilibi_agent_api::Reviews>,
    step_up: Arc<bilibi_step_up::StepUp>,
    queue: Arc<bilibi_queue::Queue>,
    records: Arc<bilibi_records::Records>,
    metadata_throttle: Throttle,
    /// User-code lookups per account, so a signed-in person cannot guess
    /// another person's pending code.
    device_lookups: Throttle,
    /// Wakes the person's own live panels (the status bar's AI tag) after a
    /// connection of theirs is approved or revoked, once that commit stands.
    connections: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
    /// Wakes waiting `core.agent.confirm.status` long-polls when the person
    /// confirms or cancels `/ai/confirm/{id}`.
    confirmations: tokio::sync::broadcast::Sender<String>,
    /// Wakes open Chat pages when messages are sent, delivered, read, replied,
    /// or marked Not delivered.
    chat_changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
    /// Per-connection reply rate limiter for `chat_reply`.
    chat_reply_throttle: Throttle,
    /// Host-provided PostgreSQL LISTEN/NOTIFY relay for `chat_next` waits.
    notifications: Option<Arc<bilibi_database::Notifications>>,
    session_bridge: std::sync::Once,
    /// The listener that hears ended sessions runs on a unit of its own.
    background: Arc<bilibi_database::Background>,
}

struct Connection {
    id: i64,
    tenant: i64,
    user: i64,
    identity: Option<i64>,
    organisation: Option<i64>,
    person: Option<i64>,
    agent_id: String,
    client_id: String,
    resource: Option<String>,
    oauth_scope: Option<String>,
    seen: Value,
    reports: Value,
    clients: Value,
    live: bool,
    enabled_session: Option<String>,
    /// The other membership this connection works in, if any.
    acting: Option<(i64, i64)>,
    /// The company this connection works in, if it chose one.
    acting_company: Option<i64>,
    permission: bilibi_tenancy::AgentPermission,
    /// The chat `@handle` without the `@`, when one is allocated.
    handle: Option<String>,
}

pub(crate) fn permission_from_code(
    code: &str,
) -> std::result::Result<bilibi_tenancy::AgentPermission, OAuthError> {
    match code {
        "review" => Ok(bilibi_tenancy::AgentPermission::Review),
        "skip_review" => Ok(bilibi_tenancy::AgentPermission::SkipReview),
        "full" => Ok(bilibi_tenancy::AgentPermission::Full),
        _ => Err(OAuthError::Other(Error::Internal)),
    }
}

const ACCOUNT_GONE: &str = "the account or the connection is no longer available";
/// Why a code does not fit its redemption request, if it does not.
fn code_mismatch(
    params: &CodeExchange,
    resource: &str,
    client_id: &str,
    bound_resource: &str,
    auth: &Row,
) -> Option<&'static str> {
    if client_id != params.client_id {
        Some("the code was issued to another app")
    } else if bound_resource != resource || params.resource != resource {
        Some("the request does not name this server's MCP address as its resource")
    } else if auth.get::<_, String>("redirect_uri") != params.redirect_uri {
        Some("the return address differs from the approved one")
    } else if !oauth_client::proof(&params.code_verifier, auth.get("code_challenge")) {
        Some("the PKCE code verifier does not match")
    } else if !auth.get::<_, bool>("live") {
        Some("the code expired")
    } else {
        None
    }
}

struct PendingAuthorization {
    tenant: i64,
    user: i64,
    identity: Option<i64>,
    organisation: Option<i64>,
    person: Option<i64>,
    sign_in_link: Option<i64>,
    agent_id: String,
    client_id: String,
    resource: String,
    oauth_scope: String,
    approved_client: String,
    enabled_session: String,
    replace: Vec<i64>,
}
impl PendingAuthorization {
    fn from_row(row: &Row) -> Self {
        Self {
            tenant: row.get("tenant_id"),
            user: row.get("user_id"),
            identity: row.get("identity_id"),
            organisation: row.get("organisation_id"),
            person: row.get("person_id"),
            sign_in_link: row.get("sign_in_link_id"),
            agent_id: row.get("agent_id"),
            client_id: row.get("client_id"),
            resource: row.get("resource"),
            oauth_scope: row.get("oauth_scope"),
            approved_client: row.get("approved_client"),
            enabled_session: row.get("enabled_session_id"),
            replace: row.get("replace_connection_ids"),
        }
    }
    fn agent_context(&self, action: &str) -> Context {
        Context {
            tenant: self.tenant,
            actor: Principal {
                kind: "agent".into(),
                id: self.user.to_string(),
            },
            impersonator: None,
            actor_role: None,
            action: action.into(),
            trace_id: uuid::Uuid::new_v4().to_string(),
            agent_self_report: None,
            client_identity: None,
            agent_connection: None,
            actor_tenant: None,
            agent_permission: None,
        }
    }
}
/// Where a connection works for the transaction reading it: a switch written
/// in this same transaction (`switched_at` at or after its start) is not yet
/// in force, so its previous working place answers (migration 013).
const ACTING_TENANT: &str =
    "(CASE WHEN switched_at >= now() THEN previous_tenant_id ELSE acting_tenant_id END)";
const ACTING_USER: &str =
    "(CASE WHEN switched_at >= now() THEN previous_user_id ELSE acting_user_id END)";
const CONNECTION_COLUMNS: &str = "id,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,seen_agent_ids,self_reported_agents,observed_clients,revoked_at IS NULL AS live,enabled_session_id,(CASE WHEN switched_at >= now() THEN previous_tenant_id ELSE acting_tenant_id END) AS acting_tenant_id,(CASE WHEN switched_at >= now() THEN previous_user_id ELSE acting_user_id END) AS acting_user_id,(CASE WHEN switched_at >= now() THEN previous_company_id ELSE acting_company_id END) AS acting_company_id,permission_level,handle";
impl Connection {
    fn from_row(row: &Row) -> Self {
        Self {
            id: row.get("id"),
            tenant: row.get("tenant_id"),
            user: row.get("user_id"),
            identity: row.get("identity_id"),
            organisation: row.get("organisation_id"),
            person: row.get("person_id"),
            agent_id: row.get("agent_id"),
            client_id: row.get("client_id"),
            resource: row.get("resource"),
            oauth_scope: row.get("oauth_scope"),
            seen: row.get("seen_agent_ids"),
            reports: row.get("self_reported_agents"),
            clients: row.get("observed_clients"),
            live: row.get("live"),
            enabled_session: row.get("enabled_session_id"),
            acting: row
                .get::<_, Option<i64>>("acting_tenant_id")
                .zip(row.get::<_, Option<i64>>("acting_user_id")),
            acting_company: row.get("acting_company_id"),
            permission: permission_from_code(row.get("permission_level"))
                .unwrap_or(bilibi_tenancy::AgentPermission::Review),
            handle: row.get("handle"),
        }
    }
    /// Token requests have no session: the account acts through its grant.
    fn agent_context(&self, action: &str) -> Context {
        Context {
            tenant: self.tenant,
            actor: Principal {
                kind: "agent".into(),
                id: self.user.to_string(),
            },
            impersonator: None,
            actor_role: None,
            action: action.into(),
            trace_id: uuid::Uuid::new_v4().to_string(),
            agent_self_report: None,
            client_identity: None,
            agent_connection: Some(self.id),
            actor_tenant: None,
            agent_permission: None,
        }
    }
    fn knows(&self, label: &str) -> bool {
        label == self.agent_id || self.seen.get(label).is_some()
    }
    /// A report not seen before; no report changes nothing.
    fn reports_anew(&self, report: Option<&SelfReport>) -> bool {
        report.is_some_and(|report| self.reports.get(report.as_str()).is_none())
    }
}
/// `entries` (name to first-seen UTC time) plus `name`, keeping the newest
/// `SEEN_LIMIT`, so a connection's recorded identities stay bounded.
fn newest(entries: &Value, name: String, now: &str) -> Value {
    let mut entries: Vec<(String, String)> =
        serde_json::from_value::<BTreeMap<String, String>>(entries.clone())
            .unwrap_or_default()
            .into_iter()
            .collect();
    entries.sort_by(|a, b| (&b.1, &b.0).cmp(&(&a.1, &a.0)));
    entries.truncate(SEEN_LIMIT - 1);
    entries.push((name, now.to_owned()));
    Value::Object(
        entries
            .into_iter()
            .map(|(name, at)| (name, Value::String(at)))
            .collect(),
    )
}
pub(crate) fn change(kind: &str, id: i64, old: Value, new: Value) -> Change {
    Change {
        kind: kind.into(),
        id,
        old,
        new,
    }
}
/// A label is self-reported and grants no authority; it only has to be
/// showable as what it is: a short name on one line, read in the order it
/// was typed. So no control character, no character that reorders or hides
/// text (the bidirectional marks, overrides and isolates, the zero-width
/// space, the word joiner and the byte order mark), and at most
/// [`LABEL_CHARS`] characters. The joiners that scripts and emoji need
/// (U+200C, U+200D) stay.
pub fn valid_label(label: &str) -> bool {
    (1..=LABEL_CHARS).contains(&label.chars().count())
        && !label.trim().is_empty()
        && !label.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061C}'
                        | '\u{200B}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
}
/// The most characters an app name or connection label holds.
pub const LABEL_CHARS: usize = 64;
/// Impersonated, delegated, setup-operator and non-staff scopes are refused
/// from managing a person's own connections (ADR 16). Shared AI Connect
/// operations allow a staff agent facet here; `self_service` below also
/// refuses agent facets for browser-only connection actions.
pub(crate) fn own_connection_access(scope: &Scope) -> std::result::Result<(), OAuthError> {
    if scope.impersonator().is_some()
        || scope.principal().is_some()
        || scope.setup_operator().is_some()
        || scope.actor().kind() != AccountKind::Staff
    {
        return Err(OAuthError::AccessDenied);
    }
    Ok(())
}
fn self_service(scope: &Scope) -> std::result::Result<(), OAuthError> {
    if scope.agent().is_some() {
        return Err(OAuthError::AccessDenied);
    }
    own_connection_access(scope)
}
/// `https://host[:port]` with nothing else: no credentials, path, query or
/// fragment. A trailing `/` is accepted.
pub fn https_origin(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("https://") else {
        return false;
    };
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    !authority.is_empty()
        && !authority.starts_with(':')
        && !authority.contains(['/', '?', '#', '@', '\\'])
        && !authority
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
}
/// Whether to offer the plugin download: the person's own staff session and an
/// HTTPS `APP_ORIGIN`, the two checks the download makes on every request.
fn offers_plugin(scope: &Scope, origin: &str) -> bool {
    self_service(scope).is_ok() && https_origin(origin)
}
fn secret_shaped(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Resource audience check for access and refresh tokens: an endpoint requiring
/// a resource (`Some(r)`) matches only a grant bound to that exact resource; an
/// endpoint without a resource (`None`, such as `/api/v1` or a refresh omitting
/// `resource`) accepts grants whether or not they also carry a resource.
fn resource_matches(stored: Option<&str>, required: Option<&str>) -> bool {
    match (stored, required) {
        (Some(s), Some(r)) => s == r,
        (None, Some(_)) => false,
        (_, None) => true,
    }
}

impl AgentAccess {
    /// Validates a registered authorization-code request before displaying consent.
    pub async fn authorization_request(
        &self,
        db: &mut Db,
        params: &AuthorizeParams,
        resource: &str,
    ) -> std::result::Result<AuthorizationRequest, OAuthError> {
        let metadata = self.client_metadata(db, &params.client_id).await?;
        oauth_client::request(&metadata, params, resource)
    }
    /// Creates a person-owned MCP grant only after explicit browser consent,
    /// returning the one-time authorization code for the registered callback.
    pub async fn authorize(
        &self,
        db: &mut Db,
        scope: &Scope,
        params: &AuthorizeParams,
        resource: &str,
    ) -> std::result::Result<String, OAuthError> {
        self.authorize_reviewed(db, scope, params, resource, None, &[])
            .await
    }
    /// Keep the app's currently declared facts equal to what the person saw.
    pub(crate) async fn authorize_reviewed(
        &self,
        db: &mut Db,
        scope: &Scope,
        params: &AuthorizeParams,
        resource: &str,
        reviewed: Option<&AuthorizationRequest>,
        replace: &[i64],
    ) -> std::result::Result<String, OAuthError> {
        let result = self
            .issue_code(db, scope, params, resource, reviewed, replace)
            .await;
        if let Err(error) = &result {
            let (who, trail) = (Who::Person(scope), Trail::default());
            self.record_refused(
                db,
                connect_log::APPROVE,
                who,
                &params.client_id,
                trail,
                error,
            )
            .await;
        }
        result
    }
    async fn issue_code(
        &self,
        db: &mut Db,
        scope: &Scope,
        params: &AuthorizeParams,
        resource: &str,
        reviewed: Option<&AuthorizationRequest>,
        replace: &[i64],
    ) -> std::result::Result<String, OAuthError> {
        self_service(scope)?;
        let request = self.authorization_request(db, params, resource).await?;
        if reviewed.is_some_and(|reviewed| reviewed != &request) {
            return Err(OAuthError::InvalidRequest);
        }
        self.step_up
            .require(
                scope,
                STEP_UP_APPROVE,
                &format!("oauth_client:{}", request.client_id),
            )
            .await?;
        let browser = {
            let client = db.get().await?;
            self.sessions.client(&**client, scope).await?
        };
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("agent_access.connection.authorize"),
            )
            .await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let resource = resource.to_owned();
        // Serialize the same PKCE approval, then take its code rows before
        // the browser session. Account-wide revocation takes all pending code
        // rows before sessions in the same order.
        let request_lock = format!(
            "{tenant}\u{1f}{user}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            request.client_id, request.redirect_uri, resource, request.code_challenge
        );
        tx.sql()
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&request_lock],
            )
            .await?;
        tx.sql()
            .query(
                "SELECT id FROM core_agent_authorization_codes WHERE tenant_id=$1 AND user_id=$2 AND client_id=$3 AND redirect_uri=$4 AND resource=$5 AND code_challenge=$6 AND connection_id IS NULL AND used_at IS NULL AND expires_at>now() ORDER BY id FOR UPDATE",
                &[&tenant,&user,&request.client_id,&request.redirect_uri,&resource,&request.code_challenge],
            )
            .await?;
        self.sessions.hold_current(tx.sql(), scope).await?;
        let code_seconds = self
            .settings
            .get_global(tx.sql(), AUTHORIZATION_CODE_SECONDS)
            .await?
            .as_f64()
            .ok_or(Error::Invalid)?;
        let code = secrets::secret()?;
        let code_hash = secrets::digest(&code);
        let identity = if browser.authority.is_portable() {
            self.users
                .portable_identity_of(tx.sql(), tenant, user)
                .await?
        } else {
            None
        };
        let organisation = scope.actor().organisation().map(OrganisationId::get);
        let person = scope.actor().person().map(PersonId::get);
        let sign_in_link = self.users.sign_in_link(tx.sql(), scope).await?;
        let replace = replace.to_vec();
        let enabled_session = browser.id.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                // The later approval expires the earlier code before
                // publishing its replacement.
                let replaced = sql.query(
                    "UPDATE core_agent_authorization_codes SET expires_at=now() WHERE tenant_id=$1 AND user_id=$2 AND client_id=$3 AND redirect_uri=$4 AND resource=$5 AND code_challenge=$6 AND connection_id IS NULL AND used_at IS NULL AND expires_at>now() RETURNING id",
                    &[&tenant,&user,&request.client_id,&request.redirect_uri,&resource,&request.code_challenge],
                ).await?;
                let auth = sql.query_one(
                    "INSERT INTO core_agent_authorization_codes(connection_id,code_hash,code_challenge,redirect_uri,expires_at,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,approved_client,replace_connection_ids,enabled_session_id,sign_in_link_id) VALUES(NULL,$1,$2,$3,now()+make_interval(secs => $4::double precision),$5,$6,$16,$7,$8,$9,$10,$11,$12,$13,$14,$15,$17) RETURNING id,expires_at::text",
                    &[&code_hash,&request.code_challenge,&request.redirect_uri,&code_seconds,&tenant,&user,&organisation,&person,&request.client_name,&request.client_id,&resource,&OAUTH_SCOPE,&browser.name,&replace,&enabled_session,&identity,&sign_in_link],
                ).await?;
                let mut changes = replaced
                    .iter()
                    .map(|row| change("agent_authorization_code", row.get(0), json!({"live":true}), json!({"live":false,"reason":"replaced by later approval"})))
                    .collect::<Vec<_>>();
                changes.push(change("agent_authorization_code", auth.get(0), json!({}), json!({"agent_id":request.client_name,"client_id":request.client_id,"resource":resource,"oauth_scope":OAUTH_SCOPE,"approved_client":browser.name,"redirect_uri":request.redirect_uri,"expires_at":auth.get::<_,String>(1)})));
                Ok(((), changes))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(code)
    }
    /// Redeems a short-lived code once, bound to client, callback, resource and
    /// the S256 verifier. A second redemption revokes the whole connection.
    pub async fn exchange_code(
        &self,
        db: &mut Db,
        params: &CodeExchange,
        resource: &str,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        self.exchange_code_from(db, params, resource, None).await
    }
    /// `exchange_code` for a host that observed the transport client: its
    /// label is recorded on the action audit.
    pub async fn exchange_code_from(
        &self,
        db: &mut Db,
        params: &CodeExchange,
        resource: &str,
        client_identity: Option<&ClientIdentity>,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        let mut trail = Trail::default();
        let result = self
            .redeem_code(db, params, resource, client_identity, &mut trail)
            .await;
        if let Err(error) = &result {
            let who = Who::Nobody;
            self.record_refused(
                db,
                connect_log::CODE_EXCHANGE,
                who,
                &params.client_id,
                trail,
                error,
            )
            .await;
        }
        result
    }
    async fn redeem_code(
        &self,
        db: &mut Db,
        params: &CodeExchange,
        resource: &str,
        client_identity: Option<&ClientIdentity>,
        trail: &mut Trail,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        if !secret_shaped(&params.code) {
            return Err(trail.refuse(OAuthError::InvalidGrant, "the code is malformed"));
        }
        loop {
            let client = db.get_mut().await?;
            let found = client
                .query_opt(
                    "SELECT id,connection_id,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,approved_client,replace_connection_ids,enabled_session_id,sign_in_link_id FROM core_agent_authorization_codes WHERE code_hash=$1",
                    &[&secrets::digest(&params.code)],
                )
                .await?
                .ok_or_else(|| trail.refuse(OAuthError::InvalidGrant, "the code is unknown"))?;
            let code_id: i64 = found.get("id");
            trail.account(
                found.get("tenant_id"),
                found.get("user_id"),
                found.get("connection_id"),
            );
            if let Some(connection_id) = found.get::<_, Option<i64>>("connection_id") {
                // A spent code keeps its connection binding so replay can end
                // the whole grant. Lock the parent before the child as every
                // other token path does.
                let unlocked = self.connection(&**client, connection_id, false).await?;
                // This branch only refuses or ends the connection, so what it
                // commits is never recorded as tokens issued.
                let mut context = unlocked.agent_context(connect_log::CONNECTION_END);
                context.client_identity = client_identity.map(|client| client.as_str().to_owned());
                let mut tx = self.mutations.begin(&mut *client, context).await?;
                let connection = self.connection(tx.sql(), connection_id, true).await?;
                let auth = match tx.sql().query_opt(
                    "SELECT code_challenge,redirect_uri,expires_at>now() AS live,used_at IS NOT NULL AS used FROM core_agent_authorization_codes WHERE id=$1 FOR UPDATE",
                    &[&code_id],
                ).await? {
                    Some(auth) => auth,
                    None => {
                        tx.rollback().await?;
                        return Err(trail.refuse(OAuthError::InvalidGrant, "the code is unknown"));
                    }
                };
                let mismatch = code_mismatch(
                    params,
                    resource,
                    &connection.client_id,
                    connection.resource.as_deref().unwrap_or_default(),
                    &auth,
                );
                if let Some(why) = mismatch {
                    tx.rollback().await?;
                    return Err(trail.refuse(OAuthError::InvalidGrant, why));
                }
                if auth.get::<_, bool>("used") && connection.live {
                    let cancelled = self
                        .revoke_connection(&mut tx, &connection, "security_event")
                        .await?;
                    tx.commit().await?;
                    self.notify_confirmations(cancelled);
                    return Err(trail.refuse(
                        OAuthError::InvalidGrant,
                        "the code was used twice, so the connection was ended",
                    ));
                }
                tx.rollback().await?;
                return Err(trail.refuse(OAuthError::InvalidGrant, "the code was already used"));
            }

            let pending = PendingAuthorization::from_row(&found);
            let mut context = pending.agent_context("agent_access.code.exchange");
            context.client_identity = client_identity.map(|client| client.as_str().to_owned());
            let mut tx = self.mutations.begin(&mut *client, context).await?;
            let auth = match tx.sql().query_opt(
                "SELECT id,connection_id,tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,client_id,resource,oauth_scope,approved_client,replace_connection_ids,enabled_session_id,sign_in_link_id,code_challenge,redirect_uri,expires_at>now() AS live,used_at IS NOT NULL AS used FROM core_agent_authorization_codes WHERE id=$1 FOR UPDATE",
                &[&code_id],
            ).await? {
                Some(auth) => auth,
                None => {
                    tx.rollback().await?;
                    return Err(trail.refuse(OAuthError::InvalidGrant, "the code is unknown"));
                }
            };
            // A concurrent redemption may have activated the receipt while we
            // waited. Restart so replay follows connection-before-code locks.
            if auth.get::<_, Option<i64>>("connection_id").is_some() {
                tx.rollback().await?;
                continue;
            }
            let pending = PendingAuthorization::from_row(&auth);
            let mismatch = code_mismatch(
                params,
                resource,
                &pending.client_id,
                &pending.resource,
                &auth,
            )
            .or_else(|| {
                auth.get::<_, bool>("used")
                    .then_some("the code was already used")
            });
            if let Some(why) = mismatch {
                tx.rollback().await?;
                return Err(trail.refuse(OAuthError::InvalidGrant, why));
            }
            let tenant = pending.tenant;
            let user = pending.user;
            let identity = pending.identity;
            let agent_id = pending.agent_id.clone();
            let client_id = pending.client_id.clone();
            let resource = pending.resource.clone();
            let oauth_scope = pending.oauth_scope.clone();
            let approved_client = pending.approved_client.clone();
            let enabled_session = pending.enabled_session.clone();
            let organisation = pending.organisation;
            let person = pending.person;
            let sign_in_link = pending.sign_in_link;
            let replace = pending.replace.clone();
            let (connection_id, cancelled) = tx.mutate(move |sql| {
                Box::pin(async move {
                    let (mut changes, cancelled, level) =
                        replace_connections(sql, tenant, user, identity, &agent_id, &replace).await?;
                    let handle = crate::chat::allocate_handle_in(sql, tenant, user, identity, &agent_id).await?;
                    let row = sql.query_one(
                        "INSERT INTO core_agent_connections(tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,handle,client_id,resource,oauth_scope,expires_at,approved_client,enabled_session_id,permission_level,sign_in_link_id) VALUES($1,$2,$11,$3,$4,$5,$12,$6,$7,$8,'infinity',$9,$10,$14,$13) RETURNING id",
                        &[&tenant,&user,&organisation,&person,&agent_id,&client_id,&resource,&oauth_scope,&approved_client,&enabled_session,&identity,&handle,&sign_in_link,&level.code()],
                    ).await?;
                    let connection_id: i64 = row.get(0);
                    sql.execute(
                        "UPDATE core_agent_authorization_codes SET connection_id=$2,used_at=now() WHERE id=$1",
                        &[&code_id,&connection_id],
                    ).await?;
                    changes.extend([
                        change("agent_connection", connection_id, json!({}), json!({"agent_id":agent_id,"client_id":client_id,"resource":resource,"oauth_scope":oauth_scope,"approved_client":approved_client,"enabled":true,"session_bound":true})),
                        change("agent_authorization_code", code_id, json!({"used":false}), json!({"used":true,"connection_id":connection_id})),
                    ]);
                    Ok(((connection_id, cancelled), changes))
                })
            }).await?;
            let connection = self.connection(tx.sql(), connection_id, true).await?;
            self.live(tx.sql(), &connection)
                .await
                .map_err(|error| trail.refuse(error, ACCOUNT_GONE))?;
            let tokens = self.issue(&mut tx, &connection).await?;
            let recipients = self
                .connection_owner_recipients(tx.sql(), tenant, user, identity)
                .await?;
            tx.commit().await?;
            self.notify_confirmations(cancelled);
            self.notify_recipients(recipients);
            return Ok(tokens);
        }
    }

    /// Starts device authorization for the built-in client. The receipt knows
    /// no tenant yet; it is a pre-authentication credential like a reset token.
    /// Its tokens are for `/api/v1`.
    pub async fn start_device(
        &self,
        db: &Db,
        client_id: &str,
        agent_id: &str,
    ) -> std::result::Result<DeviceStart, OAuthError> {
        self.start_device_for(db, client_id, Some(agent_id), None, "")
            .await
    }
    /// `start_device` as the host's endpoint takes it. The client is the
    /// built-in one or one registered through `POST /oauth/register` that
    /// asked for the device grant in its `grant_types`; a registered client
    /// that did not is `unauthorized_client`. A metadata-document client ID
    /// (an HTTPS address) is not taken here: this endpoint answers callers
    /// nobody signed in, and must not fetch an address for them. `agent_id` is the name
    /// the app states for itself; without one it is the registered
    /// `client_name`, else [`DEFAULT_APP`]. `resource` is the RFC 8707
    /// audience the app asked for: none for `/api/v1`, or exactly
    /// `mcp_resource` for `/mcp`, so a cloud app with no browser callback can
    /// still reach the MCP edge.
    pub async fn start_device_for(
        &self,
        db: &Db,
        client_id: &str,
        agent_id: Option<&str>,
        resource: Option<&str>,
        mcp_resource: &str,
    ) -> std::result::Result<DeviceStart, OAuthError> {
        let result = self
            .issue_device_code(db, client_id, agent_id, resource, mcp_resource)
            .await;
        if let Err(error) = &result {
            let (who, trail) = (Who::Nobody, Trail::default());
            self.record_refused(db, connect_log::DEVICE_START, who, client_id, trail, error)
                .await;
        }
        result
    }
    async fn issue_device_code(
        &self,
        db: &Db,
        client_id: &str,
        agent_id: Option<&str>,
        resource: Option<&str>,
        mcp_resource: &str,
    ) -> std::result::Result<DeviceStart, OAuthError> {
        let registered = if client_id == CLIENT_ID {
            None
        } else {
            let metadata = self.registered_client(db, client_id).await?;
            if !oauth_client::device_client(&metadata) {
                return Err(OAuthError::UnauthorizedClient);
            }
            metadata
                .get("client_name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let agent_id = agent_id.or(registered.as_deref()).unwrap_or(DEFAULT_APP);
        if !valid_label(agent_id) {
            return Err(OAuthError::InvalidRequest);
        }
        let resource = match resource {
            Some(r) if r != mcp_resource => return Err(OAuthError::InvalidTarget),
            Some(r) => Some(r),
            None if !mcp_resource.is_empty() => Some(mcp_resource),
            None => None,
        };
        let device_code = secrets::secret()?;
        let user_code = secrets::user_code()?;
        let client = db.get().await?;
        client.execute(
            "INSERT INTO core_agent_devices(device_hash,user_hash,client_id,agent_id,resource,expires_at,next_poll_at,interval,status) VALUES($1,$2,$3,$4,$5,now()+make_interval(secs => $6::double precision),now(),$7,'pending')",
            &[&secrets::digest(&device_code),&secrets::digest(&user_code),&client_id,&agent_id,&resource,&(DEVICE_SECONDS as f64),&POLL_INTERVAL_SECONDS],
        ).await?;
        self.record_step(
            db,
            connect_log::DEVICE_START,
            Who::Nobody,
            client_id,
            agent_id,
        )
        .await?;
        Ok(DeviceStart {
            device_code,
            user_code,
            expires_in: DEVICE_SECONDS,
            interval: POLL_INTERVAL_SECONDS,
        })
    }
    /// What a signed-in person reviews for a pending user code. Each account
    /// may look up [`DEVICE_LOOKUPS_PER_MINUTE`] codes; past that the answer
    /// is `slow_down` whatever the code.
    pub async fn device(
        &self,
        db: &Db,
        scope: &Scope,
        user_code: &str,
    ) -> std::result::Result<DeviceReview, OAuthError> {
        self_service(scope)?;
        let account = format!("{}:{}", scope.tenant(), scope.user());
        if !self
            .device_lookups
            .allow(&account, DEVICE_LOOKUPS_PER_MINUTE)
        {
            return Err(OAuthError::SlowDown);
        }
        let client = db.get().await?;
        let row = client
            .query_opt(
                "SELECT agent_id,expires_at FROM core_agent_devices WHERE user_hash=$1 AND status='pending' AND expires_at>now()",
                &[&secrets::digest(user_code)],
            )
            .await?
            .ok_or(OAuthError::InvalidUserCode)?;
        Ok(DeviceReview {
            agent_id: row.get(0),
            expires_at: row.get(1),
        })
    }
    /// Explicit approval creates the connection; refusal ends the receipt.
    /// Both are the person's audited action.
    pub async fn decide(
        &self,
        db: &mut Db,
        scope: &Scope,
        user_code: &str,
        decision: Decision,
    ) -> std::result::Result<(), OAuthError> {
        self.decide_replacing(db, scope, user_code, decision, &[])
            .await
    }
    /// `decide` that also revokes the reviewed matching connections.
    pub(crate) async fn decide_replacing(
        &self,
        db: &mut Db,
        scope: &Scope,
        user_code: &str,
        decision: Decision,
        replace: &[i64],
    ) -> std::result::Result<(), OAuthError> {
        let result = self
            .settle_device(db, scope, user_code, decision, replace)
            .await;
        if let Err(error) = &result {
            let (who, trail) = (Who::Person(scope), Trail::default());
            self.record_refused(db, connect_log::DEVICE_DECIDE, who, "", trail, error)
                .await;
        }
        result
    }
    async fn settle_device(
        &self,
        db: &mut Db,
        scope: &Scope,
        user_code: &str,
        decision: Decision,
        replace: &[i64],
    ) -> std::result::Result<(), OAuthError> {
        self_service(scope)?;
        if decision == Decision::Approve {
            // The tenant's 2FA policy for approving a connection, asked only
            // for a code that is still waiting, and before any write.
            let pending = {
                let client = db.get().await?;
                client
                    .query_opt(
                        "SELECT id FROM core_agent_devices WHERE user_hash=$1 AND status='pending' AND expires_at>now()",
                        &[&secrets::digest(user_code)],
                    )
                    .await?
            };
            let device: i64 = pending.ok_or(OAuthError::InvalidUserCode)?.get(0);
            self.step_up
                .require(scope, STEP_UP_APPROVE, &format!("agent_device:{device}"))
                .await?;
        }
        let browser = {
            let client = db.get().await?;
            self.sessions.client(&**client, scope).await?
        };
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("agent_access.device.decide"),
            )
            .await?;
        let device = tx
            .sql()
            .query_opt(
                "SELECT id,agent_id,client_id,resource,expires_at>now() AS live FROM core_agent_devices WHERE user_hash=$1 AND status='pending' FOR UPDATE",
                &[&secrets::digest(user_code)],
            )
            .await?;
        let Some(device) = device else {
            tx.rollback().await?;
            return Err(OAuthError::InvalidUserCode);
        };
        let (device_id, agent_id): (i64, String) = (device.get(0), device.get(1));
        // A receipt bound to the MCP resource carries the scope its tokens
        // state, as an authorization-code connection does.
        let resource: Option<String> = device.get("resource");
        let oauth_scope = resource.as_ref().map(|_| OAUTH_SCOPE);
        // The connection belongs to the client that started the request, so
        // only that client can redeem and refresh it.
        let client_id: String = device.get("client_id");
        if !device.get::<_, bool>("live") {
            tx.rollback().await?;
            return Err(OAuthError::ExpiredToken);
        }
        let (tenant, user) = (scope.tenant(), scope.user());
        let identity = if decision == Decision::Approve && browser.authority.is_portable() {
            self.users
                .portable_identity_of(tx.sql(), tenant, user)
                .await?
        } else {
            None
        };
        let organisation = scope.actor().organisation().map(OrganisationId::get);
        let person = scope.actor().person().map(PersonId::get);
        let sign_in_link = self.users.sign_in_link(tx.sql(), scope).await?;
        let replace = replace.to_vec();
        let enabled_session = browser.id.clone();
        let denied = (decision == Decision::Deny).then(|| (client_id.clone(), agent_id.clone()));
        let cancelled = tx.mutate(move |sql| {
            Box::pin(async move {
                if decision == Decision::Deny {
                    sql.execute(
                        "UPDATE core_agent_devices SET status='denied',updated_at=now() WHERE id=$1",
                        &[&device_id],
                    )
                    .await?;
                    return Ok((
                        Vec::new(),
                        vec![change(
                            "agent_device",
                            device_id,
                            json!({"status":"pending"}),
                            json!({"status":"denied"}),
                        )],
                    ));
                }
                let (mut changes, cancelled, level) =
                    replace_connections(sql, tenant, user, identity, &agent_id, &replace).await?;
                let handle = crate::chat::allocate_handle_in(sql, tenant, user, identity, &agent_id).await?;
                let row = sql.query_one(
                    "INSERT INTO core_agent_connections(tenant_id,user_id,identity_id,organisation_id,person_id,agent_id,handle,client_id,resource,oauth_scope,expires_at,approved_client,enabled_session_id,permission_level,sign_in_link_id) VALUES($1,$2,$11,$3,$4,$5,$12,$6,$7,$8,'infinity',$9,$10,$14,$13) RETURNING id,expires_at::text",
                    &[&tenant,&user,&organisation,&person,&agent_id,&client_id,&resource,&oauth_scope,&browser.name,&enabled_session,&identity,&handle,&sign_in_link,&level.code()],
                ).await?;
                let connection: i64 = row.get(0);
                sql.execute(
                    "UPDATE core_agent_devices SET status='approved',connection_id=$2,updated_at=now() WHERE id=$1",
                    &[&device_id, &connection],
                )
                .await?;
                changes.extend(vec![
                        change("agent_connection", connection, json!({}), json!({"agent_id":agent_id,"client_id":client_id,"resource":resource,"oauth_scope":oauth_scope,"approved_client":browser.name,"enabled":true,"session_bound":true})),
                        change("agent_device", device_id, json!({"status":"pending"}), json!({"status":"approved","connection_id":connection})),
                    ]);
                Ok((cancelled, changes))
            })
        })
        .await?;
        let recipients = if decision == Decision::Approve {
            self.connection_owner_recipients(tx.sql(), tenant, user, identity)
                .await?
        } else {
            Vec::new()
        };
        tx.commit().await?;
        self.notify_confirmations(cancelled);
        self.notify_recipients(recipients);
        if let Some((client_id, agent_id)) = denied {
            let who = Who::Person(scope);
            self.record_step(db, connect_log::CONSENT_DENY, who, &client_id, &agent_id)
                .await?;
        }
        Ok(())
    }
    /// The client's poll. Pending, slow_down and refusals commit their state;
    /// an approved receipt is spent once and tokens are issued under audit.
    pub async fn exchange(
        &self,
        db: &mut Db,
        client_id: &str,
        device_code: &str,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        let mut trail = Trail::default();
        let result = self
            .poll_device(db, client_id, device_code, &mut trail)
            .await;
        if let Err(error) = &result {
            let who = Who::Nobody;
            self.record_refused(
                db,
                connect_log::DEVICE_EXCHANGE,
                who,
                client_id,
                trail,
                error,
            )
            .await;
        }
        result
    }
    async fn poll_device(
        &self,
        db: &mut Db,
        client_id: &str,
        device_code: &str,
        trail: &mut Trail,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        if !secret_shaped(device_code) {
            return Err(if client_id == CLIENT_ID {
                OAuthError::InvalidRequest
            } else {
                OAuthError::InvalidClient
            });
        }
        let client = db.get_mut().await?;
        // Receipt state is pre-authentication housekeeping; the lock serializes
        // concurrent polls so slow_down counts every early one.
        let tx = client.transaction().await?;
        let device = tx
            .query_opt(
                "SELECT id,status,expires_at>now() AS live,next_poll_at>now() AS early,interval,connection_id,client_id FROM core_agent_devices WHERE device_hash=$1 FOR UPDATE",
                &[&secrets::digest(device_code)],
            )
            .await?;
        let Some(device) = device else {
            tx.rollback().await?;
            return Err(trail.refuse(OAuthError::InvalidGrant, "the device code is unknown"));
        };
        // A device code is redeemed by the client it was issued to.
        if device.get::<_, String>("client_id") != client_id {
            tx.rollback().await?;
            return Err(trail.refuse(
                OAuthError::InvalidClient,
                "the device code was issued to another app",
            ));
        }
        let (id, status): (i64, String) = (device.get(0), device.get(1));
        let connection_id: Option<i64> = device.get(5);
        let refusal = if !device.get::<_, bool>("live") {
            Some(OAuthError::ExpiredToken)
        } else if status == "denied" {
            Some(OAuthError::AccessDenied)
        } else if status == "used" {
            Some(trail.refuse(OAuthError::InvalidGrant, "the code was already used"))
        } else if device.get::<_, bool>("early") {
            let interval = device.get::<_, i32>("interval") + SLOW_DOWN_SECONDS;
            tx.execute(
                "UPDATE core_agent_devices SET interval=$2::int,next_poll_at=now()+make_interval(secs => ($2::int)::double precision),updated_at=now() WHERE id=$1",
                &[&id, &interval],
            )
            .await?;
            Some(OAuthError::SlowDown)
        } else if status == "pending" {
            tx.execute(
                "UPDATE core_agent_devices SET next_poll_at=now()+make_interval(secs => interval::double precision),updated_at=now() WHERE id=$1",
                &[&id],
            )
            .await?;
            Some(OAuthError::AuthorizationPending)
        } else {
            None
        };
        tx.commit().await?;
        if let Some(error) = refusal {
            return Err(error);
        }
        let connection_id = connection_id.ok_or(OAuthError::InvalidGrant)?;
        let unlocked = self.connection(&**client, connection_id, false).await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                unlocked.agent_context("agent_access.device.exchange"),
            )
            .await?;
        // Lock the parent before the receipt everywhere, so refresh and
        // redemption never invert lock order.
        let connection = self.connection(tx.sql(), connection_id, true).await?;
        trail.account(connection.tenant, connection.user, Some(connection_id));
        self.live(tx.sql(), &connection)
            .await
            .map_err(|error| trail.refuse(error, ACCOUNT_GONE))?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                // Spending the receipt is the single-use claim; a racing poll loses.
                let spent = sql
                    .execute(
                        "UPDATE core_agent_devices SET status='used',updated_at=now() WHERE id=$1 AND status='approved' AND expires_at>now()",
                        &[&id],
                    )
                    .await?;
                if spent != 1 {
                    return Err(Error::NotFound);
                }
                Ok((
                    (),
                    vec![change(
                        "agent_device",
                        id,
                        json!({"status":"approved"}),
                        json!({"status":"used"}),
                    )],
                ))
            })
        })
        .await
        .map_err(refused)?;
        let tokens = self.issue(&mut tx, &connection).await?;
        tx.commit().await?;
        Ok(tokens)
    }
    /// Rotates a refresh token. A spent token presented again by the same
    /// client and resource within `REFRESH_REUSE_GRACE_SECONDS` of its first
    /// rotation returns the same successor pair the first rotation issued,
    /// without extending the window or starting another chain, covering
    /// concurrent client processes and retries; any reuse after the grace
    /// window revokes the whole connection, committing before the refusal.
    pub async fn refresh(
        &self,
        db: &mut Db,
        client_id: &str,
        refresh_token: &str,
        resource: Option<&str>,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        let mut trail = Trail::default();
        let result = self
            .rotate(db, client_id, refresh_token, resource, &mut trail)
            .await;
        if let Err(error) = &result {
            let who = Who::Nobody;
            self.record_refused(db, connect_log::REFRESH, who, client_id, trail, error)
                .await;
        }
        result
    }
    async fn rotate(
        &self,
        db: &mut Db,
        client_id: &str,
        refresh_token: &str,
        resource: Option<&str>,
        trail: &mut Trail,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        if !secret_shaped(refresh_token) {
            return Err(if client_id == CLIENT_ID {
                OAuthError::InvalidRequest
            } else {
                OAuthError::InvalidClient
            });
        }
        let digest = secrets::digest(refresh_token);
        let client = db.get_mut().await?;
        // Locate the immutable parent first, then lock parent before token.
        let found = client
            .query_opt(
                "SELECT id,connection_id,coalesce(used_at<now()-make_interval(secs => $2::double precision),false) FROM core_agent_tokens WHERE token_hash=$1 AND kind='refresh'",
                &[&digest, &(REFRESH_REUSE_GRACE_SECONDS as f64)],
            )
            .await?
            .ok_or_else(|| {
                trail.refuse(OAuthError::InvalidGrant, "the refresh token is unknown")
            })?;
        let (token_id, connection_id): (i64, i64) = (found.get(0), found.get(1));
        let unlocked = self.connection(&**client, connection_id, false).await?;
        trail.account(unlocked.tenant, unlocked.user, Some(connection_id));
        // Reuse past the window stays past it, and ends the connection.
        let event = if found.get::<_, bool>(2) {
            connect_log::CONNECTION_END
        } else {
            connect_log::REFRESH
        };
        let mut tx = self
            .mutations
            .begin(&mut *client, unlocked.agent_context(event))
            .await?;
        let connection = self.connection(tx.sql(), connection_id, true).await?;
        let token = tx
            .sql()
            .query_opt(
                "SELECT used_at IS NOT NULL AS used,used_at>=now()-make_interval(secs => $2::double precision) AS within_grace,expires_at>now() AS live,successor_sealed,successor_expires_at>now() AS successor_live FROM core_agent_tokens WHERE id=$1 FOR UPDATE",
                &[&token_id, &(REFRESH_REUSE_GRACE_SECONDS as f64)],
            )
            .await?;
        let Some(token) = token else {
            tx.rollback().await?;
            return Err(trail.refuse(OAuthError::InvalidGrant, "the refresh token is unknown"));
        };
        if connection.client_id != client_id
            || !resource_matches(connection.resource.as_deref(), resource)
        {
            tx.rollback().await?;
            return Err(trail.refuse(
                OAuthError::InvalidGrant,
                "the refresh token belongs to another app or server",
            ));
        }
        let used = token.get::<_, bool>("used");
        if used
            && !token
                .get::<_, Option<bool>>("within_grace")
                .unwrap_or(false)
        {
            let cancelled = self
                .revoke_connection(&mut tx, &connection, "security_event")
                .await?;
            tx.commit().await?;
            self.notify_confirmations(cancelled);
            return Err(trail.refuse(
                OAuthError::InvalidGrant,
                "the refresh token was used twice, so the connection was ended",
            ));
        }
        if !token.get::<_, bool>("live") {
            tx.rollback().await?;
            return Err(trail.refuse(OAuthError::InvalidGrant, "the refresh token expired"));
        }
        self.live(tx.sql(), &connection)
            .await
            .map_err(|error| trail.refuse(error, ACCOUNT_GONE))?;
        if used {
            // A reuse inside the window returns the pair the first rotation
            // issued, so it starts no second chain. Without a live stored pair
            // refuse rather than chain.
            let successor = match token.get::<_, Option<Value>>("successor_sealed") {
                Some(sealed) if token.get::<_, bool>("successor_live") => Some(sealed),
                _ => None,
            };
            let Some(sealed) = successor else {
                tx.rollback().await?;
                return Err(trail.refuse(
                    OAuthError::InvalidGrant,
                    "the refresh token was already used",
                ));
            };
            let successor =
                self.settings
                    .open_owned(GRACE_SUCCESSOR, connection.tenant, token_id, &sealed)?;
            let successor: GraceSuccessor = serde_json::from_value(successor)
                .map_err(|_| OAuthError::Other(Error::Internal))?;
            tx.commit().await?;
            return Ok(TokenResponse {
                access_token: successor.access_token,
                refresh_token: successor.refresh_token,
                token_type: "Bearer",
                expires_in: successor.expires_in,
                scope: successor.scope,
            });
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE core_agent_tokens SET used_at=now() WHERE id=$1",
                    &[&token_id],
                )
                .await?;
                sql.execute(
                    "UPDATE core_agent_tokens SET successor_sealed=NULL,successor_expires_at=NULL WHERE connection_id=$1 AND successor_expires_at<=now()",
                    &[&connection_id],
                )
                .await?;
                Ok((
                    (),
                    vec![change(
                        "agent_token",
                        token_id,
                        json!({"used":false}),
                        json!({"used":true}),
                    )],
                ))
            })
        })
        .await?;
        let tokens = self.issue(&mut tx, &connection).await?;
        // Without an installation key, renewal still works but a concurrent
        // reuse has no stored successor to return, so it is refused.
        if self.settings.encryption_available() {
            let sealed = self.settings.seal_owned(
                GRACE_SUCCESSOR,
                connection.tenant,
                token_id,
                &json!({
                    "access_token": tokens.access_token.clone(),
                    "refresh_token": tokens.refresh_token.clone(),
                    "expires_in": tokens.expires_in,
                    "scope": tokens.scope.clone(),
                }),
            )?;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_agent_tokens SET successor_sealed=$2,successor_expires_at=now()+make_interval(secs => $3::double precision) WHERE id=$1",
                        &[&token_id, &sealed, &(REFRESH_REUSE_GRACE_SECONDS as f64)],
                    )
                    .await?;
                    Ok((
                        (),
                        vec![change(
                            "agent_token",
                            token_id,
                            json!({"grace_successor":false}),
                            json!({"grace_successor":true,"connection_id":connection_id}),
                        )],
                    ))
                })
            })
            .await?;
        }
        tx.commit().await?;
        Ok(tokens)
    }
    /// Opaque credential lookup before a tenant is known: the one unscoped
    /// connection read. Returns stable claims only, never a scope.
    pub async fn authenticate(
        &self,
        db: &Db,
        access_token: &str,
        resource: Option<&str>,
    ) -> std::result::Result<AgentClaims, OAuthError> {
        if !secret_shaped(access_token) {
            return Err(OAuthError::InvalidToken);
        }
        let digest = secrets::digest(access_token);
        let client = db.get().await?;
        if let Some(row) = client
            .query_opt(
                "SELECT c.id,c.tenant_id,c.user_id,c.identity_id,c.organisation_id,c.person_id,c.resource,c.enabled_session_id,c.revoked_at IS NOT NULL AS revoked,c.end_reason,t.expires_at>now() AS unexpired FROM core_agent_tokens t JOIN core_agent_connections c ON c.id=t.connection_id WHERE t.token_hash=$1 AND t.kind='access'",
                &[&digest],
            )
            .await?
        {
            if !resource_matches(
                row.get::<_, Option<String>>("resource").as_deref(),
                resource,
            ) {
                return Err(OAuthError::InvalidToken);
            }
            if row.get::<_, bool>("revoked") {
                return Err(OAuthError::ConnectionEnded {
                    connection: row.get("id"),
                    end_reason: row.get("end_reason"),
                });
            }
            if !row.get::<_, bool>("unexpired") {
                return Err(OAuthError::AccessTokenExpired);
            }
            let organisation = row
                .get::<_, Option<i64>>("organisation_id")
                .map(|id| OrganisationId::new(id).map_err(|_| Error::Internal))
                .transpose()?;
            let person = row
                .get::<_, Option<i64>>("person_id")
                .map(|id| PersonId::new(id).map_err(|_| Error::Internal))
                .transpose()?;
            return Ok(AgentClaims {
                connection: row.get("id"),
                tenant: row.get("tenant_id"),
                user: row.get("user_id"),
                identity: row.get("identity_id"),
                organisation,
                person,
                enabled_session: row.get("enabled_session_id"),
            });
        }
        if let Some(ended) = client
            .query_opt(
                "SELECT c.id,c.resource,c.end_reason FROM core_agent_ended_tokens e JOIN core_agent_connections c ON c.id=e.connection_id WHERE e.token_hash=$1 AND c.revoked_at IS NOT NULL",
                &[&digest],
            )
            .await?
        {
            if resource_matches(
                ended.get::<_, Option<String>>("resource").as_deref(),
                resource,
            ) {
                return Err(OAuthError::ConnectionEnded {
                    connection: ended.get("id"),
                    end_reason: ended.get("end_reason"),
                });
            }
        }
        Err(OAuthError::InvalidToken)
    }
    /// Record the latest refusal for a known connection (bounded to one row
    /// per connection) and wake the owner's live AI Connect and AI panel views.
    /// Tenant and owner are derived from `core_agent_connections` so callers
    /// never pass raw tenant or user IDs. The row names the tenant the request
    /// worked in, so its views there compare it with that tenant's last use;
    /// a `tenant_unavailable` refusal is the exception, recorded in the home
    /// tenant because the person cannot open the tenant they lost, and
    /// cleared once the connection proves itself again.
    pub async fn record_refusal(&self, db: &Db, connection: i64, code: &str) -> Result<()> {
        let client = db.get().await?;
        let Some(owner) = client
            .query_opt(
                "SELECT tenant_id,user_id,identity_id,COALESCE(acting_tenant_id,tenant_id) FROM core_agent_connections WHERE id=$1",
                &[&connection],
            )
            .await?
        else {
            return Ok(());
        };
        let (tenant, user): (i64, i64) = (owner.get(0), owner.get(1));
        let shown_in = if code == "tenant_unavailable" {
            tenant
        } else {
            owner.get::<_, i64>(3)
        };
        client
            .execute(
                "INSERT INTO core_agent_connection_refusals(connection_id,tenant_id,reason,occurred_at) VALUES($1,$2,$3,now()) ON CONFLICT (connection_id) DO UPDATE SET tenant_id=EXCLUDED.tenant_id,reason=EXCLUDED.reason,occurred_at=EXCLUDED.occurred_at",
                &[&connection, &shown_in, &code],
            )
            .await?;
        let recipients = self
            .connection_owner_recipients(&**client, tenant, user, owner.get(2))
            .await?;
        self.notify_recipients(recipients);
        Ok(())
    }
    /// Clear the refusal recorded for a connection, whichever tenant stored
    /// it, after a successful idle poll proves the app recovered, and wake the
    /// owner's views only when a row was removed.
    pub async fn clear_refusal(&self, db: &Db, scope: &Scope) -> Result<()> {
        let Some(agent) = scope.agent() else {
            return Ok(());
        };
        let client = db.get().await?;
        let Some(owner) = client
            .query_opt(
                "SELECT tenant_id,user_id,identity_id FROM core_agent_connections WHERE id=$1",
                &[&agent.connection()],
            )
            .await?
        else {
            return Ok(());
        };
        let removed = client
            .execute(
                "DELETE FROM core_agent_connection_refusals WHERE connection_id=$1",
                &[&agent.connection()],
            )
            .await?;
        if removed == 0 {
            return Ok(());
        }
        let recipients = self
            .connection_owner_recipients(&**client, owner.get(0), owner.get(1), owner.get(2))
            .await?;
        self.notify_recipients(recipients);
        Ok(())
    }
    /// Drop a `tenant_unavailable` refusal once the connection proved itself
    /// again, and wake its owner only when a row went.
    async fn clear_recovered_tenant_refusal(&self, db: &Db, connection: i64) -> Result<()> {
        let client = db.get().await?;
        let Some(owner) = client
            .query_opt(
                "SELECT tenant_id,user_id,identity_id FROM core_agent_connections WHERE id=$1",
                &[&connection],
            )
            .await?
        else {
            return Ok(());
        };
        let removed = client
            .execute(
                "DELETE FROM core_agent_connection_refusals WHERE connection_id=$1 AND reason='tenant_unavailable'",
                &[&connection],
            )
            .await?;
        if removed == 0 {
            return Ok(());
        }
        let recipients = self
            .connection_owner_recipients(&**client, owner.get(0), owner.get(1), owner.get(2))
            .await?;
        self.notify_recipients(recipients);
        Ok(())
    }
    /// Live actor proof for one bearer request: the grant named by the claims
    /// must still be live in their tenant and account, the account must still
    /// authenticate and each recorded party facet must still be proven, all on
    /// the caller's transaction. Returns that fresh scope sealed with the agent
    /// facet. `lock` holds the grant row until the caller's commit, so a plan
    /// commit cannot race revocation. Expiry is read against the wall clock.
    pub async fn prove(
        &self,
        tx: &Transaction<'_>,
        claims: &AgentClaims,
        lock: bool,
        trace: &str,
        self_report: Option<&SelfReport>,
    ) -> std::result::Result<Scope, OAuthError> {
        let unproven = |error| match error {
            OAuthError::InvalidGrant => OAuthError::InvalidToken,
            other => other,
        };
        let connection = self
            .own_connection(
                tx,
                claims,
                if lock {
                    GrantLock::Shared
                } else {
                    GrantLock::None
                },
            )
            .await
            .map_err(unproven)?;
        let Some(session) = claims.enabled_session.as_deref() else {
            return Err(OAuthError::InvalidToken);
        };
        if connection.enabled_session.as_deref() != Some(session)
            || !self
                .holder_live(
                    tx,
                    connection.tenant,
                    connection.user,
                    connection.identity,
                    session,
                )
                .await?
        {
            return Err(OAuthError::InvalidToken);
        }
        let scope = self.live(tx, &connection).await.map_err(unproven)?;
        let scope = self.working(tx, &connection, scope).await?;
        if lock {
            self.settings
                .lock_tenant_override_shared(tx, scope.tenant(), tenant_switch::TENANT_AI_ENABLED)
                .await?;
        }
        if !tenant_switch::is_enabled_for_request(tx, &self.settings, scope.tenant()).await? {
            return Err(OAuthError::TenantOff);
        }
        let cap = role_caps::effective_cap(tx, &self.settings, &scope).await?;
        let permission = connection.permission.min(cap);
        Ok(scope
            .for_agent(
                connection.id,
                claims.enabled_session.as_deref(),
                trace.to_owned(),
                self_report.cloned(),
            )
            .with_agent_handle(connection.handle.clone())
            .with_agent_permission(permission)
            .with_agent_permission_cap(cap))
    }
    /// `prove` in its own read transaction, for a request with no other work
    /// to share it with.
    pub async fn seal(
        &self,
        db: &mut Db,
        claims: &AgentClaims,
        trace: &str,
        self_report: Option<&SelfReport>,
    ) -> std::result::Result<Scope, OAuthError> {
        let scope = {
            let client = db.get_mut().await?;
            let tx = client.transaction().await?;
            tx.batch_execute("SET LOCAL lock_timeout = '150ms'").await?;
            let scope = self.prove(&tx, claims, false, trace, self_report).await?;
            tx.batch_execute("SET LOCAL lock_timeout = DEFAULT").await?;
            tx.commit().await?;
            scope
        };
        // A later proved request from this connection means it reached its
        // app again, so a tenant_unavailable refusal it recorded is recovered.
        let _ = self
            .clear_recovered_tenant_refusal(db, claims.connection)
            .await;
        Ok(scope)
    }
    /// Records the identity an authenticated agent request stated for its
    /// claims. A request that stated none is recorded as `(not stated)`. A
    /// changed identity is flagged, never refused; only the newest
    /// `SEEN_LIMIT` distinct ones are kept. Self-reports are kept the same
    /// way; a request without one, or with a known one, writes nothing.
    pub async fn observe(
        &self,
        db: &mut Db,
        claims: &AgentClaims,
        stated: Option<&str>,
        self_report: Option<&SelfReport>,
        client_identity: Option<&ClientIdentity>,
    ) -> std::result::Result<(), OAuthError> {
        let label = match stated {
            Some(value) if valid_label(value) => value.to_owned(),
            Some(_) => return Err(OAuthError::InvalidRequest),
            None => UNSTATED.to_owned(),
        };
        let client = db.get_mut().await?;
        let connection = self
            .own_connection(&**client, claims, GrantLock::None)
            .await?;
        let client_anew = |connection: &Connection| {
            client_identity.is_some_and(|client| connection.clients.get(client.as_str()).is_none())
        };
        if connection.knows(&label)
            && !connection.reports_anew(self_report)
            && !client_anew(&connection)
        {
            return Ok(());
        }
        let mut context = connection.agent_context("agent_access.connection.observe");
        context.client_identity = client_identity.map(|client| client.as_str().to_owned());
        context.agent_self_report = self_report.map(|report| report.as_str().to_owned());
        let mut tx = self.mutations.begin(&mut *client, context).await?;
        let connection = self
            .own_connection(tx.sql(), claims, GrantLock::Exclusive)
            .await?;
        let seen_anew = !connection.knows(&label);
        let report = self_report
            .filter(|_| connection.reports_anew(self_report))
            .map(|report| report.as_str().to_owned());
        let observed = client_identity
            .filter(|_| client_anew(&connection))
            .map(|client| client.as_str().to_owned());
        if !seen_anew && report.is_none() && observed.is_none() {
            tx.rollback().await?;
            return Ok(());
        }
        let (old_seen, old_reports) = (connection.seen.clone(), connection.reports.clone());
        let old_clients = connection.clients.clone();
        let id = connection.id;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let now: String = sql
                    .query_one("SELECT to_char(now() AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')", &[])
                    .await?
                    .get(0);
                let seen = if seen_anew { newest(&old_seen, label, &now) } else { old_seen.clone() };
                let reports = match report {
                    Some(report) => newest(&old_reports, report, &now),
                    None => old_reports.clone(),
                };
                let clients = match observed { Some(client) => newest(&old_clients, client, &now), None => old_clients.clone() };
                sql.execute(
                    "UPDATE core_agent_connections SET seen_agent_ids=$2,self_reported_agents=$3,observed_clients=$4,updated_at=now() WHERE id=$1 AND tenant_id=$5",
                    &[&id, &seen, &reports, &clients, &connection.tenant],
                )
                .await?;
                Ok(((), vec![change(
                    "agent_connection",
                    id,
                    json!({"seen_agent_ids":old_seen,"self_reported_agents":old_reports,"observed_clients":old_clients}),
                    json!({"seen_agent_ids":seen,"self_reported_agents":reports,"observed_clients":clients}),
                )]))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Prove the browser may use the review's originating connection. When
    /// the working membership differs from the browser's, only the exact
    /// session that holds the AI switch may open that review. The connection
    /// must still work in the review's tenant and account.
    pub async fn review_claims(
        &self,
        db: &Db,
        scope: &Scope,
        connection: i64,
        tenant: i64,
        user: i64,
    ) -> std::result::Result<AgentClaims, OAuthError> {
        self_service(scope)?;
        let session = scope
            .browser_session_fingerprint()
            .ok_or(OAuthError::InvalidGrant)?;
        let client = db.get().await?;
        if !tenant_switch::is_enabled(&**client, &self.settings, tenant).await? {
            return Err(OAuthError::TenantOff);
        }
        let owner = self.viewer_connections_owner(&**client, scope).await?;
        let row = client
            .query_opt(
                "SELECT tenant_id,user_id,organisation_id,person_id,enabled_session_id,identity_id FROM core_agent_connections WHERE id=$1 AND COALESCE(acting_tenant_id,tenant_id)=$2 AND COALESCE(acting_user_id,user_id)=$3 AND revoked_at IS NULL AND enabled_session_id IS NOT NULL AND (($2=$4 AND $3=$5) OR enabled_session_id=encode($6,'hex'))",
                &[&connection, &tenant, &user, &scope.tenant(), &scope.user(), &session],
            )
            .await?
            .ok_or(OAuthError::InvalidGrant)?;
        let conn_tenant: i64 = row.get(0);
        let conn_user: i64 = row.get(1);
        let conn_identity: Option<i64> = row.get(5);
        if (tenant, user) != (scope.tenant(), scope.user())
            && !owner.owns_connection(conn_tenant, conn_user, conn_identity)
        {
            return Err(OAuthError::InvalidGrant);
        }
        let enabled_session: String = row.get(4);
        if !self
            .holder_live(
                &**client,
                conn_tenant,
                conn_user,
                conn_identity,
                &enabled_session,
            )
            .await?
        {
            return Err(OAuthError::InvalidGrant);
        }
        let organisation = row
            .get::<_, Option<i64>>(2)
            .map(|id| OrganisationId::new(id).map_err(|_| OAuthError::InvalidGrant))
            .transpose()?;
        let person = row
            .get::<_, Option<i64>>(3)
            .map(|id| PersonId::new(id).map_err(|_| OAuthError::InvalidGrant))
            .transpose()?;
        Ok(AgentClaims {
            connection,
            tenant: conn_tenant,
            user: conn_user,
            identity: conn_identity,
            organisation,
            person,
            enabled_session: Some(enabled_session),
        })
    }

    pub(crate) async fn set_permission_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        connection: &Connection,
        requested: bilibi_tenancy::AgentPermission,
    ) -> Result<()> {
        let (id, tenant, user) = (connection.id, connection.tenant, connection.user);
        let old = connection.permission.code();
        let new = requested.code();
        let cancelled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_agent_connections SET permission_level=$4,updated_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL",
                        &[&id, &tenant, &user, &new],
                    )
                    .await?;
                    let cancelled = confirmations::cancel_pending_in(sql, &[id]).await?;
                    Ok((
                        cancelled,
                        vec![change(
                            "agent_connection",
                            id,
                            json!({"permission":old}),
                            json!({"permission":new}),
                        )],
                    ))
                })
            })
            .await?;
        let recipients = self
            .connection_owner_recipients(tx.sql(), tenant, user, connection.identity)
            .await?;
        let confirmations = self.confirmations.clone();
        let connections = self.connections.clone();
        tx.after_commit(move || {
            for id in cancelled {
                let _ = confirmations.send(id);
            }
            for (tenant, user) in recipients {
                let _ = connections.send(bilibi_ui::page::Change {
                    tenant,
                    user: Some(user),
                });
            }
        });
        Ok(())
    }

    pub(crate) async fn rename_connection_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        connection: &Connection,
        expected: Option<&str>,
        label: &str,
    ) -> Result<Option<String>> {
        if !valid_label(label) {
            return Err(Error::Invalid);
        }
        let (id, tenant, user) = (connection.id, connection.tenant, connection.user);
        let old: String = tx
            .sql()
            .query_one(
                "SELECT COALESCE(display_label,agent_id) FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL FOR UPDATE",
                &[&id, &tenant, &user],
            )
            .await?
            .get(0);
        if expected.is_some_and(|expected| expected != old) {
            return Ok(Some(old));
        }
        let label = label.to_owned();
        tx.mutate(move |sql| Box::pin(async move {
            sql.execute("UPDATE core_agent_connections SET display_label=$4,updated_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3", &[&id,&tenant,&user,&label]).await?;
            Ok(((), vec![change("agent_connection", id, json!({"label":old}), json!({"label":label}))]))
        })).await?;
        let recipients = self
            .connection_owner_recipients(tx.sql(), tenant, user, connection.identity)
            .await?;
        let connections = self.connections.clone();
        tx.after_commit(move || {
            for (tenant, user) in recipients {
                let _ = connections.send(bilibi_ui::page::Change {
                    tenant,
                    user: Some(user),
                });
            }
        });
        Ok(None)
    }

    /// Changes one owned connection from the browser. A lower level commits
    /// immediately; a higher level returns the 2FA confirmation to open.
    pub(crate) async fn change_permission(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        requested: bilibi_tenancy::AgentPermission,
    ) -> std::result::Result<Option<confirmations::CreatedConfirmation>, OAuthError> {
        self_service(scope)?;
        if id <= 0 {
            return Err(OAuthError::InvalidRequest);
        }
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("agent_access.connection.permission"),
            )
            .await?;
        let owner = self.viewer_connections_owner(tx.sql(), scope).await?;
        let connection = self.connection(tx.sql(), id, true).await?;
        if !connection.live
            || !owner.owns_connection(connection.tenant, connection.user, connection.identity)
        {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        }
        let cap_scope = if requested > connection.permission {
            Some(self.working_for_connection(tx.sql(), &connection).await?)
        } else if requested > bilibi_tenancy::AgentPermission::Review {
            match self.working_for_connection(tx.sql(), &connection).await {
                Ok(target) => Some(target),
                Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => None,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        if let Some(cap_scope) = cap_scope.as_ref() {
            let cap = role_caps::effective_cap(tx.sql(), &self.settings, cap_scope).await?;
            if requested > cap {
                tx.rollback().await?;
                return Err(OAuthError::PermissionCapped(cap));
            }
        }
        if requested == connection.permission {
            tx.rollback().await?;
            return Ok(None);
        }
        if requested < connection.permission {
            self.set_permission_in(&mut tx, &connection, requested)
                .await?;
            tx.commit().await?;
            return Ok(None);
        }
        let Some(session) = connection.enabled_session.as_deref() else {
            tx.rollback().await?;
            return Err(OAuthError::InvalidRequest);
        };
        if !self
            .holder_live(
                tx.sql(),
                connection.tenant,
                connection.user,
                connection.identity,
                session,
            )
            .await?
        {
            tx.rollback().await?;
            return Err(OAuthError::InvalidRequest);
        }
        let cap_scope = cap_scope.as_ref().unwrap_or(scope);
        self.settings
            .lock_tenant_override_shared(
                tx.sql(),
                cap_scope.tenant(),
                tenant_switch::TENANT_AI_ENABLED,
            )
            .await?;
        if !tenant_switch::is_enabled_for_request(tx.sql(), &self.settings, cap_scope.tenant())
            .await?
        {
            tx.rollback().await?;
            return Err(OAuthError::TenantOff);
        }
        let (created, cancelled) = self
            .create_permission_confirmation_in(&tx, scope, cap_scope, &connection, requested)
            .await?;
        tx.commit().await?;
        self.notify_confirmations(cancelled);
        Ok(Some(created))
    }

    pub(crate) async fn rename_connection(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        expected: &str,
        label: &str,
    ) -> std::result::Result<Option<String>, OAuthError> {
        self_service(scope)?;
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("agent_access.connection.rename"),
            )
            .await?;
        let owner = self.viewer_connections_owner(tx.sql(), scope).await?;
        let connection = self.connection(tx.sql(), id, true).await?;
        if !connection.live
            || !owner.owns_connection(connection.tenant, connection.user, connection.identity)
        {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        }
        let conflict = self
            .rename_connection_in(&mut tx, &connection, Some(expected), label)
            .await?;
        if conflict.is_some() {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok(conflict)
    }
    /// Ends one of the person's live connections and every token under it.
    pub async fn revoke(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
    ) -> std::result::Result<(), OAuthError> {
        self_service(scope)?;
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("agent_access.connection.revoke"),
            )
            .await?;
        match self.revoke_in_tx(&mut tx, scope, id).await {
            Ok(_) => {
                tx.commit().await?;
                Ok(())
            }
            Err(OAuthError::NotFound) => {
                tx.rollback().await?;
                Err(OAuthError::NotFound)
            }
            Err(error) => Err(error),
        }
    }
    pub(crate) fn ensure_session_bridge(&self) {
        self.session_bridge.call_once(|| {
            let chat_changes = self.chat_changes.clone();
            let mutations = self.mutations.clone();
            let users = self.users.clone();
            let sessions = self.sessions.clone();
            // AI connections stay independent of browser sessions (ADR 43), so
            // browser sign-outs and idle timeouts do not cancel connections,
            // reviews, confirmations or chat messages. Keep the periodic sweep
            // for explicitly revoked or switched-off connections.
            self.background.spawn(
                "sweeping orphaned agent chat messages",
                move |mut db| async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        db.release();
                        tick.tick().await;
                        crate::chat_shutoff::sweep_orphaned_chat(
                            &mut db,
                            &sessions,
                            &users,
                            &mutations,
                            &chat_changes,
                        )
                        .await;
                    }
                },
            );
        });
    }
    /// Whether a capability link issued by AI connection `connection` may
    /// still be redeemed. The connection must still belong to the same tenant
    /// and person, be unrevoked and unexpired, keep the browser session that
    /// enabled it, still work in the same tenant and company, keep at least the
    /// effective permission it held when it issued the link, and find AI
    /// Connect still on in the tenant. A refusal is `Unauthorized` and names
    /// nothing; the caller decides how to answer it.
    pub async fn upload_link_standing<C: GenericClient + Sync>(
        &self,
        client: &C,
        scope: &Scope,
        connection: i64,
        company: Option<i64>,
        issued: bilibi_tenancy::AgentPermission,
    ) -> Result<()> {
        let row = client
            .query_opt(
                "SELECT identity_id,enabled_session_id,revoked_at,expires_at>now() AS unexpired,permission_level,COALESCE(acting_tenant_id,tenant_id) AS working_tenant,COALESCE(acting_company_id,organisation_id) AS working_company FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 FOR SHARE",
                &[&connection, &scope.tenant(), &scope.user()],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        if row
            .get::<_, Option<std::time::SystemTime>>("revoked_at")
            .is_some()
            || !row.get::<_, bool>("unexpired")
        {
            return Err(Error::Unauthorized);
        }
        let session: Option<String> = row.get("enabled_session_id");
        let session = session.ok_or(Error::Unauthorized)?;
        if !self
            .holder_live(
                client,
                scope.tenant(),
                scope.user(),
                row.get("identity_id"),
                &session,
            )
            .await?
        {
            return Err(Error::Unauthorized);
        }
        if row.get::<_, i64>("working_tenant") != scope.tenant() {
            return Err(Error::Unauthorized);
        }
        if let (Some(wanted), Some(working)) =
            (company, row.get::<_, Option<i64>>("working_company"))
        {
            if wanted != working {
                return Err(Error::Unauthorized);
            }
        }
        let stored: String = row.get("permission_level");
        let stored = permission_from_code(&stored).map_err(|_| Error::Unauthorized)?;
        let cap = role_caps::effective_cap(client, &self.settings, scope).await?;
        if stored.min(cap) < issued {
            return Err(Error::Unauthorized);
        }
        if !tenant_switch::is_enabled_for_request(client, &self.settings, scope.tenant()).await? {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    /// Whether AI Connect is currently turned on for `tenant` (defaults to `true`).
    pub async fn tenant_ai_enabled(&self, db: &Db, tenant: i64) -> Result<bool> {
        let client = db.get().await?;
        tenant_switch::is_enabled(&**client, &self.settings, tenant).await
    }

    /// Browser-only re-enable of AI Connect for `scope.tenant()`.
    pub async fn enable_tenant_ai(
        &self,
        db: &mut Db,
        scope: &Scope,
    ) -> std::result::Result<bool, OAuthError> {
        tenant_switch::enable_in_browser(self, db, scope).await
    }

    /// A live panel's subscription to this account's connection changes
    /// (approved, revoked); with `Integration::subscribe_agent_activity` it
    /// keeps the status bar's AI tag current without a refresh.
    pub fn subscribe_connections(&self) -> bilibi_ui::page::Subscription {
        self.ensure_session_bridge();
        bilibi_ui::page::Subscription {
            receiver: self.connections.subscribe(),
        }
    }
    /// A once-a-minute wake for one person's live panel, so a holder session
    /// that lapsed without an announcement still turns the tag grey. It ends
    /// with the panel: the send fails once the subscription is dropped.
    pub fn subscribe_liveness(&self, scope: &Scope) -> bilibi_ui::page::Subscription {
        let (sender, receiver) = tokio::sync::broadcast::channel(1);
        let (tenant, user) = (scope.tenant(), scope.user());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let change = bilibi_ui::page::Change {
                    tenant,
                    user: Some(user),
                };
                if sender.send(change).is_err() {
                    break;
                }
            }
        });
        bilibi_ui::page::Subscription { receiver }
    }
    /// After commit only; a send with no live subscriber is not a failure.
    pub(crate) fn connections_changed_for(&self, tenant: i64, user: i64) {
        let _ = self.connections.send(bilibi_ui::page::Change {
            tenant,
            user: Some(user),
        });
    }

    async fn connection(
        &self,
        client: &impl tokio_postgres::GenericClient,
        id: i64,
        lock: bool,
    ) -> std::result::Result<Connection, OAuthError> {
        let sql = format!(
            "SELECT {CONNECTION_COLUMNS} FROM core_agent_connections WHERE id=$1{}",
            if lock { " FOR UPDATE" } else { "" }
        );
        client
            .query_opt(&sql, &[&id])
            .await?
            .map(|row| Connection::from_row(&row))
            .ok_or(OAuthError::InvalidGrant)
    }
    /// The grant named by sealed claims, in their tenant and account only.
    async fn own_connection(
        &self,
        client: &impl tokio_postgres::GenericClient,
        claims: &AgentClaims,
        lock: GrantLock,
    ) -> std::result::Result<Connection, OAuthError> {
        let sql = format!(
            "SELECT {CONNECTION_COLUMNS} FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3{}",
            match lock {
                GrantLock::None => "",
                GrantLock::Shared => " FOR SHARE",
                GrantLock::Exclusive => " FOR UPDATE",
            }
        );
        let connection = client
            .query_opt(&sql, &[&claims.connection, &claims.tenant, &claims.user])
            .await?
            .map(|row| Connection::from_row(&row))
            .ok_or(OAuthError::InvalidGrant)?;
        if !connection.live {
            return Err(OAuthError::InvalidGrant);
        }
        Ok(connection)
    }
    /// Token issuance has no caller scope. The grant must be live and its
    /// account must still authenticate as the same identity it consented
    /// with: the fresh actor's customer-only organisation facet and Person
    /// facet must equal the recorded values exactly, absence included. A
    /// provider-backed connection also re-proves its exact workplace. Each
    /// recorded facet must still be proven by its injected provider.
    async fn live(
        &self,
        client: &Transaction<'_>,
        connection: &Connection,
    ) -> std::result::Result<Scope, OAuthError> {
        if !connection.live {
            return Err(OAuthError::InvalidGrant);
        }
        let scope = self
            .connection_own_scope(client, connection.id, connection.tenant, connection.user)
            .await?;
        if scope.actor().kind() != AccountKind::Staff
            || scope.actor().organisation().map(OrganisationId::get) != connection.organisation
            || scope.actor().person().map(PersonId::get) != connection.person
        {
            return Err(OAuthError::InvalidGrant);
        }
        let proofs: &dyn ProofClient = client;
        if let Some(id) = connection.organisation {
            let id = OrganisationId::new(id).map_err(|_| OAuthError::InvalidGrant)?;
            self.parties
                .organisation(proofs, &scope, id)
                .await
                .map_err(refused)?;
        }
        if let Some(id) = connection.person {
            let id = PersonId::new(id).map_err(|_| OAuthError::InvalidGrant)?;
            self.parties
                .person(proofs, &scope, id)
                .await
                .map_err(refused)?;
        }
        Ok(scope)
    }
    async fn revoke_connection(
        &self,
        tx: &mut MutationTransaction<'_>,
        connection: &Connection,
        reason: &'static str,
    ) -> std::result::Result<Vec<String>, OAuthError> {
        let (id, tenant, user) = (connection.id, connection.tenant, connection.user);
        let queue = self.queue.clone();
        let cancelled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let (changes, cancelled) =
                        revoke_rows(&queue, sql, tenant, user, Revoked::One(id), reason).await?;
                    Ok((cancelled, changes))
                })
            })
            .await?;
        Ok(cancelled)
    }
    /// One access token bounded by `ACCESS_TOKEN_SECONDS` and the grant, one
    /// refresh token bounded by the grant. Digests are stored; the raw values
    /// are returned.
    async fn issue(
        &self,
        tx: &mut MutationTransaction<'_>,
        connection: &Connection,
    ) -> std::result::Result<TokenResponse, OAuthError> {
        let access_token = secrets::secret()?;
        let refresh_token = secrets::secret()?;
        let (access_hash, refresh_hash) = (
            secrets::digest(&access_token),
            secrets::digest(&refresh_token),
        );
        let id = connection.id;
        let expires_in = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let access = sql.query_one(
                        "INSERT INTO core_agent_tokens(connection_id,token_hash,kind,expires_at) VALUES($1,$2,'access',date_trunc('second',now()+make_interval(secs => $3::double precision))) RETURNING id,expires_at::text,GREATEST(0,floor(EXTRACT(EPOCH FROM expires_at-now())))::bigint",
                        &[&id,&access_hash,&(ACCESS_TOKEN_SECONDS as f64)],
                    ).await?;
                    let refresh = sql.query_one(
                        "INSERT INTO core_agent_tokens(connection_id,token_hash,kind,expires_at) VALUES($1,$2,'refresh','infinity') RETURNING id,expires_at::text",
                        &[&id,&refresh_hash],
                    ).await?;
                    Ok((access.get::<_, i64>(2), vec![
                        change("agent_token", access.get(0), json!({}), json!({"connection_id":id,"kind":"access","expires_at":access.get::<_,String>(1)})),
                        change("agent_token", refresh.get(0), json!({}), json!({"connection_id":id,"kind":"refresh","expires_at":refresh.get::<_,String>(1)})),
                    ]))
                })
            })
            .await?;
        Ok(TokenResponse {
            access_token,
            refresh_token,
            token_type: "Bearer",
            expires_in,
            scope: connection.oauth_scope.clone(),
        })
    }
}

/// Which of an account's connections a revocation ends.
#[derive(Clone, Copy)]
pub(crate) enum Revoked {
    One(i64),
    /// Every live connection, except the one that asked.
    All {
        keep: Option<i64>,
    },
}

/// The one token-and-connection revocation path, used by owner revocation,
/// refresh-token replay and account-wide credential reset. The jobs the
/// connections started stop with them (`Queue::hold_ai_for_connections_in`).
pub(crate) async fn revoke_rows(
    queue: &bilibi_queue::Queue,
    sql: &Transaction<'_>,
    tenant: i64,
    user: i64,
    which: Revoked,
    reason: &'static str,
) -> Result<(Vec<Change>, Vec<String>)> {
    let (id, keep) = match which {
        Revoked::One(id) => (Some(id), None),
        Revoked::All { keep } => (None, keep),
    };
    let rows = sql
        .query(
            "UPDATE core_agent_connections SET revoked_at=now(),end_reason=$4,enabled_session_id=NULL,permission_level='review',chat_push_url=NULL,chat_push_secret=NULL,updated_at=now() WHERE tenant_id=$1 AND user_id=$2 AND ($3::bigint IS NULL OR id=$3) AND id IS DISTINCT FROM $5::bigint AND revoked_at IS NULL RETURNING id",
            &[&tenant, &user, &id, &reason, &keep],
        )
        .await?;
    if rows.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let ids: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    bilibi_agent_api::Reviews::end_connections_in(sql, &ids, "The AI connection was revoked.")
        .await?;
    let cancelled = confirmations::cancel_pending_in(sql, &ids).await?;
    let mut changes = delete_connection_tokens(sql, &ids).await?;
    let (_, chat_changes) = crate::chat_shutoff::fail_queued_for_connections_in(
        sql,
        &ids,
        None,
        crate::chat::REASON_REVOKED,
    )
    .await?;
    changes.extend(chat_changes);
    let (_, job_changes) = queue
        .hold_ai_for_connections_in(sql, &ids, bilibi_queue::AiConnectionEnd::Revoked)
        .await?;
    changes.extend(job_changes);
    changes.extend(ids.into_iter().map(|id| {
        change(
            "agent_connection",
            id,
            json!({"revoked": false}),
            json!({"revoked": true, "reason": reason}),
        )
    }));
    Ok((changes, cancelled))
}

/// Records the account's first Person on its live connections and on approvals
/// an app has yet to redeem, when the holder linked that Person themselves. A
/// connection works only while its account is the identity that approved it
/// (`AgentAccess::live`), and here the same person approved both. It only
/// fills in a first Person, never replaces one, and leaves the connections of
/// another membership alone.
pub(crate) async fn follow_person(
    sql: &Transaction<'_>,
    tenant: i64,
    user: i64,
) -> Result<Vec<Change>> {
    let connections = sql
        .query(
            "UPDATE core_agent_connections c SET person_id=u.person_id,updated_at=now() FROM users u WHERE c.tenant_id=$1 AND c.user_id=$2 AND c.revoked_at IS NULL AND c.person_id IS NULL AND u.tenant_id=c.tenant_id AND u.id=c.user_id AND u.person_id IS NOT NULL RETURNING c.id,u.person_id",
            &[&tenant, &user],
        )
        .await?;
    let codes = sql
        .query(
            "UPDATE core_agent_authorization_codes c SET person_id=u.person_id FROM users u WHERE c.tenant_id=$1 AND c.user_id=$2 AND c.connection_id IS NULL AND c.used_at IS NULL AND c.expires_at>now() AND c.person_id IS NULL AND u.tenant_id=c.tenant_id AND u.id=c.user_id AND u.person_id IS NOT NULL RETURNING c.id,u.person_id",
            &[&tenant, &user],
        )
        .await?;
    let followed = |kind: &'static str, rows: Vec<tokio_postgres::Row>| {
        rows.into_iter().map(move |row| {
            change(
                kind,
                row.get(0),
                json!({"person_id": null}),
                json!({"person_id": row.get::<_, i64>(1)}),
            )
        })
    };
    Ok(followed("agent_connection", connections)
        .chain(followed("agent_authorization_code", codes))
        .collect())
}

/// Keep ended access-token digests so later bearer calls from that token's
/// holder get the recorded end reason, then delete every live token row. Every
/// unexpired access digest is kept, plus each connection's newest access digest
/// even when it had already expired: an app idle past the token's hour still
/// learns why its connection ended instead of a bare `invalid_token`.
async fn delete_connection_tokens(sql: &Transaction<'_>, ids: &[i64]) -> Result<Vec<Change>> {
    sql.execute(
        "INSERT INTO core_agent_ended_tokens(token_hash,connection_id) SELECT token_hash,connection_id FROM core_agent_tokens WHERE connection_id=ANY($1) AND kind='access' AND expires_at>now() ON CONFLICT (token_hash) DO NOTHING",
        &[&ids],
    )
    .await?;
    sql.execute(
        "INSERT INTO core_agent_ended_tokens(token_hash,connection_id) SELECT DISTINCT ON (connection_id) token_hash,connection_id FROM core_agent_tokens WHERE connection_id=ANY($1) AND kind='access' ORDER BY connection_id,id DESC ON CONFLICT (token_hash) DO NOTHING",
        &[&ids],
    )
    .await?;
    let tokens = sql
        .query(
            "DELETE FROM core_agent_tokens WHERE connection_id=ANY($1) RETURNING id,connection_id,kind,expires_at::text",
            &[&ids],
        )
        .await?;
    Ok(tokens
        .into_iter()
        .map(|row| {
            change(
                "agent_token",
                row.get(0),
                json!({
                    "connection_id": row.get::<_, i64>(1),
                    "kind": row.get::<_, String>(2),
                    "expires_at": row.get::<_, String>(3),
                }),
                json!({}),
            )
        })
        .collect())
}

// Tenancy reproofs use the same durable connection standing as the bearer
// edge, including the actor's recorded party bindings and live role cap.
struct GrantVerifier {
    users: Arc<bilibi_user::UserService>,
    settings: Arc<Settings>,
}
impl bilibi_tenancy::AgentVerifier for GrantVerifier {
    fn verify<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> bilibi_tenancy::ProofFuture<'a, bilibi_tenancy::AgentStanding> {
        Box::pin(async move {
            if scope.impersonator().is_some() || scope.actor().kind() != AccountKind::Staff {
                return Err(Error::Unauthorized);
            }
            let agent = scope.agent().ok_or(Error::Unauthorized)?;
            self.settings
                .lock_tenant_override_shared(
                    client,
                    scope.tenant(),
                    tenant_switch::TENANT_AI_ENABLED,
                )
                .await?;
            if !tenant_switch::is_enabled_for_request(client, &self.settings, scope.tenant())
                .await?
            {
                return Err(Error::Refused("ai_tenant_off".into()));
            }
            let cap = role_caps::effective_cap(client, &self.settings, scope).await?;
            // A connection working in another membership is proved there by
            // `AgentAccess::prove` on every request (Core User re-proves the
            // shared identity); its own membership's facets do not apply.
            let stored_code: String = if let Some(row) = client
                .query_opt(
                    &format!("SELECT permission_level FROM core_agent_connections WHERE id=$1 AND {ACTING_TENANT}=$2 AND {ACTING_USER}=$3 AND revoked_at IS NULL"),
                    &[&agent.connection(), &scope.tenant(), &scope.user()],
                )
                .await?
            {
                row.get(0)
            } else {
                let row = client
                    .query_opt(
                        &format!("SELECT organisation_id,person_id,permission_level FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL AND {ACTING_TENANT} IS NULL"),
                        &[&agent.connection(), &scope.tenant(), &scope.user()],
                    )
                    .await?
                    .ok_or(Error::Unauthorized)?;
                if row.get::<_, Option<i64>>(0)
                    != scope.actor().organisation().map(OrganisationId::get)
                    || row.get::<_, Option<i64>>(1) != scope.actor().person().map(PersonId::get)
                {
                    return Err(Error::Unauthorized);
                }
                if prove_provider(&self.users, client, scope, agent.connection())
                    .await?
                    .is_some_and(|company| scope.current_company() != Some(company))
                {
                    return Err(Error::Unauthorized);
                }
                row.get(2)
            };
            let stored = permission_from_code(&stored_code).map_err(|_| Error::Unauthorized)?;
            let effective = stored.min(cap);
            if let Some(saved) = agent.saved_permission() {
                if saved > effective {
                    return Err(Error::Unauthorized);
                }
            }
            Ok(bilibi_tenancy::AgentStanding {
                permission: effective,
                permission_cap: cap,
            })
        })
    }
}

inventory::submit! {
    bilibi_module_registry::Module {
        id: "core/agent", layer: bilibi_module_registry::Layer::Core,
        dependencies: &["base/notifications", "base/table_columns", "base/database", "base/settings", "base/session", "base/tenancy", "base/integration", "base/agent_api", "base/records", "base/audit", "base/authz", "base/grid", "base/party_ids", "base/ui", "base/menu", "base/personal_data", "base/principal_directory", "base/datetime", "base/locale", "base/step_up", "base/queue", "base/schedule", "base/tiling", "core/user", "core/company"],
        migrations: &[MIGRATION, SELF_REPORT_MIGRATION, ("core-agent-access-003-client-identity", include_str!("../migrations/003-client-identity.sql")), ("core-agent-access-004-client-registration", include_str!("../migrations/004-client-registration.sql")), ("core-agent-access-005-provider-access", include_str!("../migrations/005-provider-access.sql")), ("core-agent-access-006-session-switch", include_str!("../migrations/006-session-switch.sql")), ("core-agent-access-007-session-holder-id", include_str!("../migrations/007-session-holder-id.sql")), ("core-agent-access-008-pending-authorization", include_str!("../migrations/008-pending-authorization.sql")), ("core-agent-access-009-connection-end-reason", include_str!("../migrations/009-connection-end-reason.sql")), ("core-agent-access-010-approved-session", include_str!("../migrations/010-approved-session.sql")), ("core-agent-access-011-device-resource", include_str!("../migrations/011-device-resource.sql")), ("core-agent-access-012-device-expiry-index", include_str!("../migrations/012-device-expiry-index.sql")), ("core-agent-access-013-acting-membership", include_str!("../migrations/013-acting-membership.sql")), ("core-agent-access-014-save-without-asking", include_str!("../migrations/014-save-without-asking.sql")), ("core-agent-access-015-confirmations", include_str!("../migrations/015-confirmations.sql")), ("core-agent-access-016-connection-permissions", include_str!("../migrations/016-connection-permissions.sql")), ("core-agent-access-017-portable-identity", include_str!("../migrations/017-portable-identity.sql")), ("core-agent-access-018-confirmation-target", include_str!("../migrations/018-confirmation-target.sql")), ("core-agent-access-019-confirmation-cancelled-by", include_str!("../migrations/019-confirmation-cancelled-by.sql")), ("core-agent-access-020-agent-chat", include_str!("../migrations/020-agent-chat.sql")), ("core-agent-access-021-chat-view-grant", include_str!("../migrations/021-chat-view-grant.sql")), ("core-agent-access-022-refusal-details", include_str!("../migrations/022-refusal-details.sql")), ("core-agent-access-023-chat-title-derived", include_str!("../migrations/023-chat-title-derived.sql")), ("core-agent-access-024-refresh-successor", include_str!("../migrations/024-refresh-successor.sql")), ("core-agent-access-025-chat-heard", include_str!("../migrations/025-chat-heard.sql")), ("core-agent-access-026-backfill-handles", include_str!("../migrations/026-backfill-handles.sql")), ("core-agent-access-027-chat-push", include_str!("../migrations/027-chat-push.sql")), ("core-agent-access-028-company-sign-in", include_str!("../migrations/028-company-sign-in.sql")), ("core-agent-029-standing-requests", include_str!("../migrations/029-standing-requests.sql")), ("core-agent-030-standing-retry", include_str!("../migrations/030-standing-retry.sql")), ("core-agent-031-revoked-reviews", include_str!("../migrations/031-revoked-reviews.sql")), ("core-agent-032-chat-about", include_str!("../migrations/032-chat-about.sql")), ("core-agent-033-jobs-of-ended-connections", include_str!("../migrations/033-jobs-of-ended-connections.sql"))],
        services: &[bilibi_module_registry::Service { id: "core/agent.grants", factory: |services| {
            let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
            let users = services.get::<bilibi_user::UserService>("core/user.accounts")?;
            let settings = services.get::<Settings>("base/settings.store")?;
            authentication.bind_agents(Arc::new(GrantVerifier { users: users.clone(), settings: settings.clone() }))?;
            directory::bind(services)?;
            let access = Arc::new(AgentAccess {
            notices: services.get("base/notifications.sink")?,
            users,
            reviews: services.get("base/agent_api.reviews")?,
            mutations: services.get("base/database.mutations")?,
            settings,
            authentication: services.get("base/tenancy.authentication")?,
            parties: services.get("base/tenancy.parties")?,
            integration: services.get(bilibi_integration::SERVICE)?,
            sessions: services.get("base/session.sessions")?,
            step_up: services.get(bilibi_step_up::SERVICE)?,
            queue: services.get(bilibi_queue::SERVICE)?,
            records: services.get(bilibi_records::SERVICE)?,
            metadata_throttle: Throttle::default(),
            device_lookups: Throttle::default(),
            connections: tokio::sync::broadcast::channel(128).0,
            confirmations: tokio::sync::broadcast::channel(128).0,
            chat_changes: tokio::sync::broadcast::channel(128).0,
            chat_reply_throttle: Throttle::default(),
            notifications: services.get(bilibi_database::NOTIFICATIONS).ok(),
            session_bridge: std::sync::Once::new(),
            background: services.get(bilibi_database::BACKGROUND)?,
            });
            services.get::<bilibi_session::Sessions>("base/session.sessions")?.register_credential_revoker("core.agent", access.clone())?;
            let contracts = services.get::<bilibi_agent_api::page::PageContracts>(bilibi_agent_api::page::SERVICE)?;
            access.users.bind_tenant_switch(access.clone())?;
            working::bind(access.clone())?;
            auto_save::bind(access.clone())?;
            connections_ops::bind(access.clone(), contracts.clone())?;
            chat_push_ops::bind(access.clone(), contracts.clone())?;
            current_page::bind(access.clone())?;
            reviews_ui::bind(services, access.clone())?;
            role_caps::bind(access.clone(), contracts.clone())?;
            tenant_switch::bind(access.clone(), contracts)?;
            Ok(access) } }, bilibi_module_registry::Service { id: "core/agent.pages", factory: |services| Ok(Arc::new(bilibi_ui::page::PageService(Arc::new(web::Pages {
            access: services.get("core/agent.grants")?,
            views: services.get(bilibi_grid::PAGE_VIEWS)?,
            display: services.get("base/datetime.display")?,
            locales: services.get("base/locale.locales")?,
            settings: services.get("base/settings.store")?,
            origin: std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into()).trim_end_matches('/').to_owned(),
            integration: services.get(bilibi_integration::SERVICE)?,
            registry: services.get("base/agent_api.registry")?,
            plans: services.get("base/agent_api.plans")?,
            reviews: services.get("base/agent_api.reviews")?,
            step_up: services.get(bilibi_step_up::SERVICE)?,
            records: services.get(bilibi_records::SERVICE)?,
        })))) },
        bilibi_module_registry::Service { id: retention::SERVICE, factory: |services| Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(retention::DeviceRetention {
            schedule: services.get("base/schedule.store")?,
            access: services.get("core/agent.grants")?,
        })))) },
        bilibi_module_registry::Service { id: standing::SERVICE, factory: |services| Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(standing::Sweep {
            schedule: services.get("base/schedule.store")?,
            access: services.get("core/agent.grants")?,
        })))) },
        bilibi_module_registry::Service { id: chat_privacy::RETENTION_SERVICE, factory: |services| Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(chat_privacy::ChatRetention {
            schedule: services.get("base/schedule.store")?,
            access: services.get("core/agent.grants")?,
        })))) },
        bilibi_module_registry::Service { id: chat_push::PUSH_SERVICE, factory: |services| Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(chat_push::ChatPushHandler {
            access: services.get("core/agent.grants")?,
        })))) },
        bilibi_module_registry::Service { id: chat_push::PUSH_ENDED_SERVICE, factory: |services| Ok(Arc::new(bilibi_queue::EndingService(Arc::new(chat_push::ChatPushEnding {
            access: services.get("core/agent.grants")?,
        })))) },
        bilibi_module_registry::Service { id: plugin::PLUGIN_SERVICE, factory: |services| Ok(Arc::new(AgentPlugins {
            registry: services.get("base/agent_api.registry")?,
            settings: services.get("base/settings.store")?,
            origin: std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into()).trim_end_matches('/').to_owned(),
        })) },
        bilibi_module_registry::Service { id: plugin::web::FILES, factory: |services| Ok(Arc::new(bilibi_ui::download::DownloadService(Arc::new(plugin::web::Pages {
            plugins: services.get(plugin::PLUGIN_SERVICE)?,
        })))) }],
    }
}
