//! Operator settings (Administration → Settings → Operator, P3), the platform
//! capability that edits them, and audit redaction for the stored digests.
use bilibi_audit::{Redaction, REDACTIONS};
use bilibi_authz::{
    CapabilityDefinition, RoleDefinition, SystemPrincipalDefinition, VocabularyContribution,
    VOCABULARY,
};
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Method, Moved, Route, EMBEDS, MOVED, ROUTES},
    Contribution, Provenance,
};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Validator, ValueType, DEFINITIONS};
use serde_json::json;

/// Operator settings are platform-only: a grant alone is not enough, the
/// persistent operator identity is required too.
pub const MANAGE: &str = "admin.system.agent-access.manage";
/// Tenant capability for AI Chat, held by Staff and Tenant Owner roles: it shows
/// the menu item and status-bar link, and the `/ai/chat` routes,
/// `start_conversation` and `send_chat_message` enforce it.
pub const CHAT_VIEW: &str = "agent.chat.view";
/// Tenant capability held by the `agent-chat-push` system principal to settle
/// AI chat messages whose push delivery job ended without finishing.
pub const CHAT_PUSH_SETTLE: &str = "agent.chat.push.settle";
/// System principal Queue's ending hook runs as for `core/agent-chat-push`.
pub const CHAT_PUSH_PRINCIPAL: &str = "agent-chat-push";
macro_rules! provenance {
    () => {
        Provenance {
            module: "core/agent",
            source: file!(),
            line: line!(),
        }
    };
}
const GLOBAL: &[ScopeKind] = &[ScopeKind::Global];
const TENANT: &[ScopeKind] = &[ScopeKind::Tenant];

inventory::submit! { Contribution::new(VOCABULARY, "core/agent", provenance!(), &VocabularyContribution {
    capabilities: &[
        CapabilityDefinition::platform(MANAGE),
        CapabilityDefinition::tenant(crate::MANAGE_PERMISSION_CAPS),
        CapabilityDefinition::tenant(crate::MANAGE_TENANT_SWITCH),
        CapabilityDefinition::tenant(CHAT_VIEW),
        CapabilityDefinition::tenant(CHAT_PUSH_SETTLE).describe("Mark undelivered AI chat messages"),
    ],
    domains: &["agent"], verbs: &[],
    roles: &[
        RoleDefinition {
            code: "tenant_owner",
            name: "Tenant Owner",
            description: "Contributed system role; reconciled explicitly",
            grant_all: false,
            capabilities: &[
                crate::MANAGE_PERMISSION_CAPS,
                crate::MANAGE_TENANT_SWITCH,
                CHAT_VIEW,
            ],
        },
        RoleDefinition::staff(&[CHAT_VIEW]),
    ],
    system_principals: &[SystemPrincipalDefinition {
        name: CHAT_PUSH_PRINCIPAL,
        capabilities: &[CHAT_PUSH_SETTLE],
    }],
}) }

inventory::submit! { Contribution::new(DEFINITIONS, crate::TENANT_AI_ENABLED, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Boolean,
    scopes: TENANT,
    default: || json!(true),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: None,
})) }

inventory::submit! { Contribution::new(DEFINITIONS, crate::ROLE_PERMISSION_CAPS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Mixed,
    scopes: TENANT,
    default: || json!({}),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: Some(Validator {
        accepts: crate::role_caps::setting_accepts,
        message: "must map role codes to review, skip_review or full",
    }),
    editor: None,
})) }

inventory::submit! { Contribution::new(DEFINITIONS, crate::AUTHORIZATION_CODE_SECONDS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(120), nullable: false, encrypted: false, minimum: Some(30.0), maximum: Some(600.0), validator: None,
    editor: Some(Editor { group: "Agent access", label: "OAuth authorization code lifetime (seconds)", help: "Seconds an app has to use its sign-in code after you approve it.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, crate::OAUTH_REQUESTS_PER_MINUTE, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(60), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(10_000.0), validator: None,
    editor: Some(Editor { group: "Agent access", label: "OAuth requests per minute", help: "Most connection requests one address can make per minute, on each server.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, crate::CHAT_RETENTION_DAYS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: TENANT, default: || json!(90), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(3_650.0), validator: None,
    editor: Some(Editor { group: "AI Connect", label: "AI chat message retention (days)", help: "Days to keep staff AI chat messages.", capability: Some(crate::MANAGE_TENANT_SWITCH), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, "agent_chat.standing_missed_hours", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: TENANT, default: || json!(4), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(168.0), validator: None,
    editor: Some(Editor { group: "AI Connect", label: "Hours before a missed request alert", help: "Tell me when my AI has not picked up a saved request.", capability: Some(crate::MANAGE_TENANT_SWITCH), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, crate::CHAT_REPLIES_PER_MINUTE, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: TENANT, default: || json!(30), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(1_000.0), validator: None,
    editor: Some(Editor { group: "AI Connect", label: "AI chat replies per minute", help: "Most chat replies one AI connection can send per minute, on each server.", capability: Some(crate::MANAGE_TENANT_SWITCH), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, crate::CHAT_MAX_QUEUED, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: TENANT, default: || json!(50), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(1_000.0), validator: None,
    editor: Some(Editor { group: "AI Connect", label: "AI chat queue depth per connection", help: "Most waiting messages queued for one AI connection at a time.", capability: Some(crate::MANAGE_TENANT_SWITCH), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, crate::CHAT_MAX_CONVERSATIONS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: TENANT, default: || json!(100), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(10_000.0), validator: None,
    editor: Some(Editor { group: "AI Connect", label: "AI chat conversations per person", help: "Most AI chat conversations one person can have in this tenant.", capability: Some(crate::MANAGE_TENANT_SWITCH), reveal_duration_ms: 5_000 }),
})) }

// Audit never receives a digest from this module, and the policy also masks the
// field names should a later change capture a whole row.
inventory::submit! { Contribution::new(REDACTIONS, "core/agent.devices", provenance!(), &Redaction { kind: "agent_device", fields: &["device_hash", "user_hash"] }) }
inventory::submit! { Contribution::new(REDACTIONS, "core/agent.tokens", provenance!(), &Redaction { kind: "agent_token", fields: &["token_hash"] }) }
inventory::submit! { Contribution::new(REDACTIONS, "core/agent.provider", provenance!(), &Redaction { kind: "agent_connection", fields: &["provider_token_hash", "enabled_session_id", "chat_push_secret", "signing_secret"] }) }
inventory::submit! { Contribution::new(REDACTIONS, "core/agent.codes", provenance!(), &Redaction { kind: "agent_authorization_code", fields: &["code_hash", "code_challenge", "enabled_session_id"] }) }
inventory::submit! { Contribution::new(REDACTIONS, "core/agent.chat_messages", provenance!(), &Redaction { kind: "agent_chat_message", fields: &["body", "text", "page_context"] }) }

// The three pages (E4). Every signed-in person may open them; `AgentAccess`
// keeps the self-service gate. The consent pages are never framed.
inventory::submit! { Contribution::new(ROUTES, "core/agent.device", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/oauth/device", service: "core/agent.pages", operation: "device", access: Access::SignedIn, framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.authorize", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/oauth/authorize", service: "core/agent.pages", operation: "authorize", access: Access::SignedIn, framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.connections", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/settings/ai-connections", service: "core/agent.pages", operation: "connections", access: Access::SignedIn, framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.reviews", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/ai/reviews", service: "core/agent.pages", operation: "reviews", access: Access::SignedIn, framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.review", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/ai/reviews/{review}", service: "core/agent.pages", operation: "review", access: Access::SignedIn, framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.confirm", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/ai/confirm/{confirm}", service: "core/agent.pages", operation: "confirm", access: Access::SignedIn, framed: false,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.chat_list", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/ai/chat", service: "core/agent.pages", operation: "chat_list", access: Access::Capability(CHAT_VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/agent.chat_detail", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: "/ai/chat/{id}", service: "core/agent.pages", operation: "chat_detail", access: Access::Capability(CHAT_VIEW), framed: true,
}) }
bilibi_menu::contribute!(
    "core/agent",
    bilibi_menu::MenuItem::page("core.agent.chat", "AI Chat", "/ai/chat")
        .icon("chat-bubble-left-right")
        .requires(bilibi_menu::Requirement::Capability(CHAT_VIEW))
        .order(35)
);
// The status bar's AI tag and its panel (`src/ai_status.rs`). Web renders
// every `EmbedContext::Shell` embed into the shell and mounts it as the panel
// `#app-ai`; the panel shows only the signed-in person's own connections and
// activity, so every signed-in account may see it.
inventory::submit! { Contribution::new(EMBEDS, "core/agent.ai_status", provenance!(), &Embed {
    slot: "shell.ai", context: EmbedContext::Shell, service: "core/agent.pages", operation: "ai_status", access: Access::SignedIn,
}) }
// The MCP page and the connections list are one tab. Old addresses keep working.
inventory::submit! { Contribution::new(MOVED, "core/agent.connections.moved", provenance!(), &Moved {
    from: "/settings/agent-connections", to: "/settings/ai-connections",
}) }
inventory::submit! { Contribution::new(MOVED, "core/agent.mcp.moved", provenance!(), &Moved {
    from: "/settings/mcp", to: "/settings/ai-connections",
}) }
inventory::submit! { Contribution::new(MOVED, "core/agent.chatgpt.moved", provenance!(), &Moved {
    from: "/settings/chatgpt-plugin", to: "/settings/ai-connections",
}) }
