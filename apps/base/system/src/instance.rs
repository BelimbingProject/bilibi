//! Settings definitions, step-up declarations, 2FA enforcement and explicit
//! production install seed for [`Instance`].
//!
//! `instance.role` is initialized by the explicit production seed from
//! `BILIBI_ENV`; later environment changes cannot override the stored role.
//! The pure [`Instance`], [`InstallationMode`] and [`Instances`] types live in
//! `bilibi-system-instance`.
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Settings, Validator, ValueType, DEFINITIONS};
use bilibi_system_instance::{
    InstallationMode, Instance, Role, CHANGE_INSTALLATION, CHANGE_ROLE, INSTALLATION_MODE_KEY,
    INSTANCE_MANAGE, INSTANCE_ROLE_KEY,
};
use serde_json::{json, Value};
use std::sync::Arc;

bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(CHANGE_ROLE, "Change the server role")
        .always()
        .guards_setting(INSTANCE_ROLE_KEY)
);
bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(CHANGE_INSTALLATION, "Change installation policy")
        .always()
        .guards_setting(INSTALLATION_MODE_KEY)
);

pub(super) struct EnforcementPolicy {
    pub settings: Arc<Settings>,
}

impl bilibi_step_up::Enforcement for EnforcementPolicy {
    fn enforced<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
    ) -> bilibi_tenancy::ProofFuture<'a, bool> {
        Box::pin(
            async move { Ok(Instance::resolve(&self.settings, client).await?.role != Role::Dev) },
        )
    }
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/system",
            source: file!(),
            line: line!(),
        }
    };
}
const GLOBAL: &[ScopeKind] = &[ScopeKind::Global];
inventory::submit! { Contribution::new(DEFINITIONS, INSTALLATION_MODE_KEY, provenance!(), &Definition {
    value_type: ValueType::String, scopes: GLOBAL, default: || json!("shared"), nullable: false, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value: &Value| value.as_str().is_some_and(|mode| InstallationMode::parse(mode).is_some()), message: "Choose Shared service or Isolated installation." }),
    editor: Some(Editor {
        group: "System",
        label: "Installation mode",
        help: "Choose whether this installation runs only reviewed Extensions or also customer code Extensions.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.install_seeded()) }
inventory::submit! { Contribution::new(DEFINITIONS, INSTANCE_ROLE_KEY, provenance!(), &Definition {
    value_type: ValueType::String, scopes: GLOBAL, default: || json!("production"), nullable: false, encrypted: false,
    minimum: None, maximum: None,
    validator: Some(Validator { accepts: |value: &Value| matches!(value.as_str(), Some("development" | "staging" | "production")), message: "Choose Dev, Staging or Production." }),
    editor: Some(Editor {
        group: "System",
        label: "Server role",
        help: "Stored server role: Dev, Staging, or Production.",
        capability: Some(INSTANCE_MANAGE),
        reveal_duration_ms: 5_000,
    }),
}.install_seeded()) }

pub(super) struct InstallRole;
impl bilibi_database::seeds::SeedExecutor for InstallRole {
    fn execute<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        operation: &'a str,
    ) -> bilibi_database::seeds::SeedFuture<'a> {
        Box::pin(async move {
            if operation != "initialize" {
                return Err(bilibi_database::Error::Invalid);
            }
            // Explicit install seed, on the seed runner's transaction. Never on boot.
            // Repeated installation preserves an operator's saved role.
            if tx.query_opt("SELECT id FROM base_settings WHERE key=$1 AND tenant_id=0 AND scope_type='global' AND scope_id=0", &[&INSTANCE_ROLE_KEY]).await?.is_none() {
                let role = Role::from_env()?;
                tx.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES($1,0,'global',0,$2,false) ON CONFLICT DO NOTHING", &[&INSTANCE_ROLE_KEY, &json!(role.env_value())]).await?;
            }
            Ok(())
        })
    }
}
inventory::submit! { Contribution::new(bilibi_module_registry::contributions::SEEDS, "base/system.instance-role", provenance!(), &bilibi_module_registry::contributions::Seed {
    version: "system-instance-role-v1", mode: bilibi_module_registry::contributions::SeedMode::Production,
    action: bilibi_module_registry::contributions::SeedAction::Service { service: "base/system.install-role", operation: "initialize" },
}) }
