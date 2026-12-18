//! Integration's contributed vocabulary, retention, webhook and connector
//! destination settings, scheduled payload retention and the audit redaction
//! for manually deleted exchanges.
use bilibi_audit::{Redaction, REDACTIONS};
use bilibi_authz::{
    CapabilityDefinition, RoleDefinition, StandingGrant, SystemPrincipalDefinition,
    VocabularyContribution, STANDING_GRANTS, VOCABULARY,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Validator, ValueType, DEFINITIONS};
use serde_json::json;

/// Belimbing's durable keys cover both directions. Tenant-usable: an ordinary
/// tenant sees its own exchanges; only the operator scope widens visibility.
pub const LIST: &str = "admin.system.outbound-exchange.list";
pub const PAYLOAD: &str = "admin.system.outbound-exchange.payload.view";
pub const DELETE: &str = "admin.system.outbound-exchange.delete";
/// Global operator setting: days to keep redacted previews (metadata stays).
pub const RETENTION_DAYS: &str = "integration.payload_retention_days";
pub(crate) const RETENTION_DEFAULT: i64 = 30;
pub(crate) const RETENTION_MAX: i64 = 3650;
/// Global operator setting: days to keep an exchange at all. Older rows are
/// deleted by the same daily job, except those a legal hold names.
pub const EXCHANGE_RETENTION_DAYS: &str = "integration.exchange_retention_days";
pub(crate) const EXCHANGE_RETENTION_DEFAULT: i64 = 180;

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/integration",
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! { Contribution::new(VOCABULARY, "base/integration", provenance!(), &VocabularyContribution {
    domains: &["integration"],
    verbs: &["ingest"],
    capabilities: &[CapabilityDefinition::tenant(LIST), CapabilityDefinition::tenant(PAYLOAD), CapabilityDefinition::tenant(DELETE), CapabilityDefinition::tenant(crate::reference_webhook::INGEST).describe("Receive incoming reference webhooks")],
    // Auditor and system viewer may list, never inspect payloads or delete.
    roles: &[
        RoleDefinition { code: "auditor", name: "Auditor", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[LIST] },
        RoleDefinition { code: "system_viewer", name: "System Viewer", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: &[LIST] },
    ],
    system_principals: &[SystemPrincipalDefinition { name: crate::reference_webhook::IDENTIFIER, capabilities: &[crate::reference_webhook::INGEST] }],
}) }
inventory::submit! { Contribution::new(STANDING_GRANTS, crate::reference_webhook::IDENTIFIER, provenance!(), &StandingGrant {
    principal: crate::reference_webhook::IDENTIFIER,
    capabilities: &[crate::reference_webhook::INGEST],
}) }
inventory::submit! { Contribution::new(DEFINITIONS, RETENTION_DAYS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!(RETENTION_DEFAULT), nullable: false, encrypted: false,
    minimum: Some(1.0), maximum: Some(RETENTION_MAX as f64), validator: None,
    editor: Some(Editor { group: "Integration", label: "API exchange payload retention (days)",
        help: "Days to keep the saved content of API calls; the call summary stays.", capability: Some(DELETE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, EXCHANGE_RETENTION_DAYS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!(EXCHANGE_RETENTION_DEFAULT), nullable: false, encrypted: false,
    minimum: Some(1.0), maximum: Some(RETENTION_MAX as f64), validator: None,
    editor: Some(Editor { group: "Integration", label: "API exchange retention (days)",
        help: "Days to keep the record of an API call. Older calls are deleted, except those under a legal hold.", capability: Some(DELETE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, crate::CONNECTOR_DESTINATIONS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: &[ScopeKind::Global], default: || json!([]), nullable: false, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(bilibi_settings::Validator {
        accepts: crate::scorer::valid_destination_policy,
        message: "Give distinct exact public HTTPS destination URLs in a JSON array.",
    }),
    editor: Some(Editor { group: "Integration", label: "Connector destinations",
        help: "Exact public HTTPS addresses customer-hosted connectors may call.", capability: Some(DELETE), reveal_duration_ms: 5_000 }),
})) }
// Deleting an exchange is audited with metadata only; these names never carry
// a second copy of a payload or a raw endpoint into the audit ledger.
inventory::submit! { Contribution::new(REDACTIONS, "base/integration.exchange", provenance!(), &Redaction {
    kind: "base/integration.exchange",
    fields: &["endpoint", "request_headers", "request_body", "response_headers", "response_body", "error_message"],
}) }

/// Global operator setting: whether a connector's own socket (a mailbox
/// server, a phone system a tenant configures) may reach private addresses.
pub const CONNECTOR_PRIVATE_NETWORKS: &str = "integration.connector_private_networks";
/// Global operator setting: hosts and address blocks a connector may reach
/// even when the address is not public, each on one port or any.
pub const CONNECTOR_ALLOWED_DESTINATIONS: &str = "integration.connector_allowed_destinations";
inventory::submit! { Contribution::new(DEFINITIONS, CONNECTOR_PRIVATE_NETWORKS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Boolean, scopes: &[ScopeKind::Global], default: || json!(false), nullable: false, encrypted: false,
    minimum: None, maximum: None, validator: None,
    editor: Some(Editor { group: "Connectors", label: "Connectors may reach private networks",
        help: "Yes lets the mail servers and phone systems that tenants set up be on private addresses (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, fc00::/7). Loopback and other local addresses still need an entry in the allowed destinations; link-local and cloud metadata addresses are always refused.",
        capability: None, reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, CONNECTOR_ALLOWED_DESTINATIONS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: &[ScopeKind::Global], default: || json!([]), nullable: false, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: crate::destination::valid_allowed,
        message: "Give a JSON array of at most 200 entries: \"host\", \"host:port\", an address or block such as \"10.0.0.0/8\" or \"10.0.0.5:5039\", or \"[fd00::5]:993\"" }),
    editor: Some(Editor { group: "Connectors", label: "Connector destinations allowed",
        help: "A JSON array of mail servers and phone systems that tenants' connectors may reach even on a private or local address, such as [\"pbx.internal:5039\", \"10.20.0.0/16\"]. A host name allows every address it resolves to; an entry without a port allows any port. Link-local and cloud metadata addresses are always refused.",
        capability: None, reveal_duration_ms: 5_000 }),
})) }

/// Platform-wide inbound webhook limits the host reads once per admission
/// window: bytes per body, verified deliveries per
/// handler per window, attempts per sender per handler per window before
/// verification, the window length and the body read timeout.
pub const WEBHOOK_SETTINGS: WebhookLimits<&str> = WebhookLimits {
    max_bytes: "webhooks.max_bytes",
    rate_limit: "webhooks.rate_limit",
    sender_rate_limit: "webhooks.sender_rate_limit",
    window_ms: "webhooks.window_ms",
    read_timeout_ms: "webhooks.read_timeout_ms",
};
/// The five webhook settings, as keys or as values read together.
#[derive(Clone, Copy, Debug)]
pub struct WebhookLimits<T> {
    pub max_bytes: T,
    pub rate_limit: T,
    pub sender_rate_limit: T,
    pub window_ms: T,
    pub read_timeout_ms: T,
}
macro_rules! webhook_setting {
    ($key:expr, $default:literal, $max:literal, $label:literal, $help:literal) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, provenance!(), &Setting::Definition(Definition {
            value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!($default), nullable: false, encrypted: false,
            minimum: Some(1.0), maximum: Some($max), validator: None,
            editor: Some(Editor { group: "Webhooks", label: $label, help: $help, capability: None, reveal_duration_ms: 5_000 }),
        })) }
    };
}
webhook_setting!(
    WEBHOOK_SETTINGS.max_bytes,
    1_048_576,
    67_108_864.0,
    "Webhook body limit (bytes)",
    "Maximum bytes per inbound webhook."
);
webhook_setting!(
    WEBHOOK_SETTINGS.rate_limit,
    120,
    1_000_000.0,
    "Webhook delivery limit",
    "Most webhooks each receiver accepts per tenant per rate window, on each server."
);
webhook_setting!(
    WEBHOOK_SETTINGS.sender_rate_limit,
    120,
    1_000_000.0,
    "Webhook sender limit",
    "Most webhook attempts one sender can make to each receiver per tenant per rate window, on each server."
);
webhook_setting!(
    WEBHOOK_SETTINGS.window_ms,
    60_000,
    3_600_000.0,
    "Webhook rate window",
    "Rate window in milliseconds."
);
webhook_setting!(
    WEBHOOK_SETTINGS.read_timeout_ms,
    15_000,
    120_000.0,
    "Webhook read timeout",
    "Longest wait, in milliseconds, to receive a webhook's content."
);
