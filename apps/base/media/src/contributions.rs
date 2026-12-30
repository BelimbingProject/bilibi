//! Operator settings Media owns (Administration → Settings → Operator, P3),
//! its capabilities and the `media-scanner` and `media-purger` principals.
use crate::{
    quarantine::{MANAGE as QUARANTINE_MANAGE, PURGER, REMOVE, VIEW as QUARANTINE_VIEW},
    response::AUDIO,
    scan::{POLICY, PRINCIPAL, SCAN, TIMEOUT},
    staging::{DISK as STAGING_DISK, HOURS as STAGING_HOURS},
};
use bilibi_authz::{
    CapabilityDefinition, SystemPrincipalDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Validator, ValueType, DEFINITIONS};
use serde_json::{json, Value};

const MANAGE: &str = "admin.system.media.manage";
macro_rules! provenance {
    () => {
        Provenance {
            module: "base/media",
            source: file!(),
            line: line!(),
        }
    };
}
// Operator settings are platform-only: a grant alone is not enough, the
// persistent operator identity is required too. Quarantine is the tenant's.
inventory::submit! { Contribution::new(VOCABULARY, "base/media", provenance!(), &VocabularyContribution {
    capabilities: &[
        CapabilityDefinition::platform(MANAGE),
        CapabilityDefinition::tenant(QUARANTINE_VIEW),
        CapabilityDefinition::tenant(QUARANTINE_MANAGE),
        CapabilityDefinition::tenant(SCAN).describe("Scan uploaded files for malware"),
        CapabilityDefinition::tenant(REMOVE).describe("Delete quarantined and expired files"),
    ],
    domains: &["media"],
    verbs: &["scan", "purge"],
    roles: &[],
    system_principals: &[
        SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &[SCAN] },
        SystemPrincipalDefinition { name: PURGER, capabilities: &[REMOVE] },
    ],
}) }
inventory::submit! { Contribution::new(bilibi_module_registry::contributions::SEEDS, "base/media.storage-policy", provenance!(), &bilibi_module_registry::contributions::Seed {
    version: "media-storage-policy-v1", mode: bilibi_module_registry::contributions::SeedMode::Production,
    action: bilibi_module_registry::contributions::SeedAction::Service { service: "base/media.install-policy", operation: "initialize" },
}) }
const GLOBAL: &[ScopeKind] = &[ScopeKind::Global];
const ALLOWED: [&str; 11] = [
    "application/pdf",
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "text/plain",
    "text/csv",
    "application/msword",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
];

inventory::submit! { Contribution::new(DEFINITIONS, "media.disks", provenance!(), &Definition {
    value_type: ValueType::Array, scopes: GLOBAL, default: || json!({}), nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value| value.as_object().is_some_and(|disks| disks.len() <= 64 && disks.iter().all(|(name, root)| !name.is_empty() && name.len() <= 255 && name != "external" && root.as_str().is_some_and(|root| root.starts_with('/') && root.len() <= 1024))), message: "Map each disk name (not \"external\") to an absolute directory path" }),
    editor: Some(Editor { group: "Media", label: "Media storage disks", help: "JSON object mapping disk names to private 0700 folder paths that must not move while holding files.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
}.install_seeded()) }
inventory::submit! { Contribution::new(DEFINITIONS, "media.attachment_disk", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: GLOBAL, default: || json!("local"), nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value| value.as_str().is_some_and(|disk| !disk.is_empty() && disk.len() <= 255 && disk != "external"), message: "Name a configured disk" }),
    editor: Some(Editor { group: "Media", label: "Private attachment disk", help: "The disk where new attachments are stored.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, "media.max_bytes", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(10_485_760), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(536_870_912.0), validator: None,
    editor: Some(Editor { group: "Media", label: "Maximum upload bytes", help: "Maximum bytes for new uploads and attachments (resumable uploads may always reach 64 MiB). Streamed files like call recordings use Maximum streamed file bytes instead.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, "media.attachment_allowed_types", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: GLOBAL, default: || Value::from(ALLOWED.to_vec()), nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value| value.as_array().is_some_and(|types| types.len() <= 200 && types.iter().all(|kind| kind.as_str().is_some_and(|kind| kind.len() <= 255 && kind.contains('/')))), message: "Provide a JSON array of MIME types" }),
    editor: Some(Editor { group: "Media", label: "Attachment file types", help: "JSON array of allowed MIME types such as \"application/pdf\" (browser-runnable files such as HTML or SVG stay refused).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, "media.stream_max_bytes", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(268_435_456), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(536_870_912.0), validator: None,
    editor: Some(Editor { group: "Media", label: "Maximum streamed file bytes", help: "Maximum bytes for streamed files such as call recordings, up to 512 MiB (lowering keeps stored files readable).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, "media.audio_allowed_types", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: GLOBAL, default: || Value::from(AUDIO.to_vec()), nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value| value.as_array().is_some_and(|types| types.len() <= 50 && types.iter().all(|kind| kind.as_str().is_some_and(|kind| kind.len() <= 255 && kind.strip_prefix("audio/").is_some_and(|subtype| !subtype.is_empty() && subtype.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b)))))), message: "Provide a JSON array of audio types, such as \"audio/mpeg\"" }),
    editor: Some(Editor { group: "Media", label: "Audio file types", help: "JSON array of audio types such as \"audio/mpeg\" for audio-capable records such as call recordings (other records never accept them).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, "media.stream_ttl_seconds", provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(300), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(86_400.0), validator: None,
    editor: Some(Editor { group: "Media", label: "File link lifetime (seconds)", help: "Seconds a file link stays valid after it is issued.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, POLICY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: GLOBAL, default: || json!("when_available"), nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value| matches!(value.as_str(), Some("when_available" | "required")), message: "Choose \"when_available\" or \"required\"" }),
    editor: Some(Editor { group: "Media", label: "Malware scanning", help: "\"when_available\" scans new files when a scanner is installed, else stores them unscanned. \"required\" refuses uploads without a scanner and blocks unscanned files, including older ones (rescan them in Malware scan first).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, TIMEOUT, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(60), nullable: false, encrypted: false, minimum: Some(5.0), maximum: Some(600.0), validator: None,
    editor: Some(Editor { group: "Media", label: "Malware scan time limit", help: "Seconds per scan attempt before retry (marks failed after eight tries).", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, STAGING_DISK, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: GLOBAL, default: || json!("local"), nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value| value.as_str().is_some_and(|disk| !disk.is_empty() && disk.len() <= 255 && disk != "external"), message: "Name a configured disk" }),
    editor: Some(Editor { group: "Media", label: "Resumable upload disk", help: "Disk where resumable uploads wait while arriving, falling back to memory (up to 64 MiB) when unconfigured.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, STAGING_HOURS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: GLOBAL, default: || json!(24), nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(720.0), validator: None,
    editor: Some(Editor { group: "Media", label: "Unfinished upload lifetime (hours)", help: "Hours before hourly cleanup removes an unfinished upload.", capability: Some(MANAGE), reveal_duration_ms: 5_000 }),
})) }

bilibi_authz::page_history!(
    "base/media",
    crate::web::PAGES,
    ["index"],
    bilibi_authz::history::Shows::None(
        "Quarantined uploads are scanned again or removed, never edited."
    )
);
