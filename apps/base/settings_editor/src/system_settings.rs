//! Special visibility, choices, validation and write hooks for global system
//! settings (`base/locale`, `bilibi-system-instance`).
use crate::{
    choices::{ChoiceOption, FieldChoices},
    operator_schemas::{require_setting_step_up, Bound},
};
use bilibi_agent_api::invalid;
use bilibi_authz::authorize_operator;
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_locale::{LOCALE_KEY, LOCALIZATION_MANAGE, SUPPORTED};
use bilibi_settings::Target;
use bilibi_system_instance::{
    core_administrator, InstallationMode, InstanceSettings, Instances, Role, INSTALLATION_MODE_KEY,
    INSTANCE_ROLE_KEY,
};
use bilibi_tenancy::Scope;
use serde_json::Value;
use tokio_postgres::GenericClient;

const CUSTOMER_CODE_REFUSED: &str =
    "Remove customer code in a new release before switching to shared mode.";

fn parse_role(value: &Value) -> Option<Role> {
    match value.as_str() {
        Some("development") => Some(Role::Dev),
        Some("staging") => Some(Role::Staging),
        Some("production") => Some(Role::Production),
        _ => None,
    }
}

/// Additional standing beyond capability grants for global system settings:
/// `installation.mode` is visible only to the installation owner, and
/// `instance.role` only to a non-impersonated Core Administrator.
pub(crate) async fn visible(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
    key: &str,
) -> Result<bool> {
    if !matches!(target, Target::Global) {
        return Ok(true);
    }
    match key {
        INSTALLATION_MODE_KEY => match bilibi_tenancy::prove_owner(client, scope).await {
            Ok(_) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        },
        INSTANCE_ROLE_KEY => core_administrator(client, scope).await,
        _ => Ok(true),
    }
}

/// Choice controls for the global system settings whose owners sit below
/// `base/settings_editor`.
pub(crate) fn choices(target: Target, key: &str) -> Option<FieldChoices> {
    if !matches!(target, Target::Global) {
        return None;
    }
    match key {
        LOCALE_KEY => {
            let mut options: Vec<ChoiceOption> = SUPPORTED
                .iter()
                .map(|entry| ChoiceOption {
                    label: format!("{} ({})", entry.label, entry.code),
                    value: entry.code.to_owned(),
                })
                .collect();
            options.sort_by(|left, right| left.label.cmp(&right.label));
            Some(FieldChoices::Select(options))
        }
        INSTALLATION_MODE_KEY => Some(FieldChoices::Select(vec![
            ChoiceOption {
                label: "Shared service".into(),
                value: "shared".into(),
            },
            ChoiceOption {
                label: "Isolated installation".into(),
                value: "isolated".into(),
            },
        ])),
        INSTANCE_ROLE_KEY => Some(FieldChoices::Select(vec![
            ChoiceOption {
                label: "Dev".into(),
                value: "development".into(),
            },
            ChoiceOption {
                label: "Staging".into(),
                value: "staging".into(),
            },
            ChoiceOption {
                label: "Production".into(),
                value: "production".into(),
            },
        ])),
        _ => None,
    }
}

/// Extra authorization and composition checks during `setting.set` preview.
pub(crate) async fn preview_set(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
    key: &str,
    value: &Value,
) -> bilibi_agent_api::Result<()> {
    if !matches!(target, Target::Global) {
        return Ok(());
    }
    match key {
        INSTALLATION_MODE_KEY => {
            bilibi_tenancy::prove_owner(client, scope).await?;
            let mode = value
                .as_str()
                .and_then(InstallationMode::parse)
                .ok_or_else(|| {
                    invalid("value", "Choose Shared service or Isolated installation.")
                })?;
            let before = bound.instances.installation_mode_in(client).await?;
            if mode != before && bound.instances.validate_installation_mode(mode).is_err() {
                return Err(invalid("value", CUSTOMER_CODE_REFUSED));
            }
        }
        INSTANCE_ROLE_KEY => {
            Instances::authorize_in(client, scope).await?;
        }
        LOCALE_KEY => {
            authorize_operator(client, scope, LOCALIZATION_MANAGE).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Writes a setting, routing global system settings through their owner locks,
/// authorization and 2FA checks, and falling back to default settings storage.
pub(crate) async fn put_setting(
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    target: Target,
    key: &str,
    value: Value,
) -> bilibi_agent_api::Result<()> {
    if matches!(target, Target::Global) {
        match key {
            LOCALE_KEY => {
                authorize_operator(tx.sql(), scope, LOCALIZATION_MANAGE).await?;
                let locale = value
                    .as_str()
                    .ok_or_else(|| invalid("value", "Choose a supported locale."))?;
                bound.locales.put_global(tx, scope, locale).await?;
                return Ok(());
            }
            INSTALLATION_MODE_KEY => {
                let mode = value
                    .as_str()
                    .and_then(InstallationMode::parse)
                    .ok_or_else(|| {
                        invalid("value", "Choose Shared service or Isolated installation.")
                    })?;
                bilibi_tenancy::prove_owner(tx.sql(), scope).await?;
                let before = bound
                    .instances
                    .installation_mode_for_update_in(tx.sql())
                    .await?;
                if mode != before && bound.instances.validate_installation_mode(mode).is_err() {
                    return Err(invalid("value", CUSTOMER_CODE_REFUSED));
                }
                bound
                    .instances
                    .change_installation_mode_in(tx, scope, before, mode)
                    .await?;
                return Ok(());
            }
            INSTANCE_ROLE_KEY => {
                let role = parse_role(&value)
                    .ok_or_else(|| invalid("value", "Choose Dev, Staging or Production."))?;
                Instances::authorize_in(tx.sql(), scope).await?;
                tx.sql()
                    .execute(
                        "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                        &[&"base/system.instance"],
                    )
                    .await
                    .map_err(bilibi_database::Error::from)?;
                let before = bound.instances.read_stored(tx.sql()).await?.role;
                bound
                    .instances
                    .save_in(
                        tx,
                        scope,
                        InstanceSettings {
                            expected_role: before,
                            role,
                        },
                    )
                    .await?;
                return Ok(());
            }
            _ => {}
        }
    }
    require_setting_step_up(bound, scope, key).await?;
    bound.settings.put(tx, scope, target, key, value).await?;
    Ok(())
}

/// Clears a setting override, clearing global locale provenance when `ui.locale`
/// is cleared. When `check_step_up` is true, enforces any guarding step-up op.
pub(crate) async fn clear_setting(
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    target: Target,
    key: &str,
    check_step_up: bool,
) -> bilibi_agent_api::Result<()> {
    if matches!(target, Target::Global) && key == LOCALE_KEY {
        authorize_operator(tx.sql(), scope, LOCALIZATION_MANAGE).await?;
        bound.locales.delete_global(tx, scope).await?;
        return Ok(());
    }
    if check_step_up {
        require_setting_step_up(bound, scope, key).await?;
    }
    bound.settings.delete(tx, scope, target, key).await?;
    Ok(())
}
