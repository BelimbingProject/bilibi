//! Safe-write operation handlers for `base/system_agent`.
use crate::{
    reads::{instance_snapshot, locale_source},
    Bound,
};
use bilibi_agent_api::{invalid, text_field, OperationClient, OperationFuture, WriteHandler};
use bilibi_authz::authorize_operator;
use bilibi_database::MutationTransaction;
use bilibi_system::{
    valid_instance_label, Colour, InstallationMode, InstanceSettings, Instances, Role,
    LOCALIZATION_MANAGE,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

pub(crate) enum Write {
    Locale,
    Instance,
    InstallationMode,
    DiagnosticsClear,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let facts = if let Some(tx) = client.transaction() {
                preview(self, bound, tx, scope, input, true).await?
            } else {
                let sql = client.sql_client().await?;
                preview(self, bound, sql, scope, input, false).await?
            };
            Ok(facts.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let facts = commit(self, bound, tx, scope, input).await?;
            Ok(facts.into())
        })
    }
}

fn parse_locale(input: &Value) -> bilibi_agent_api::Result<String> {
    let locale = text_field(input, "locale");
    if !bilibi_locale::supports(&locale) {
        return Err(invalid("locale", "must be a supported locale code"));
    }
    Ok(locale)
}

fn parse_role(field: &str, raw: &str) -> bilibi_agent_api::Result<Role> {
    match raw.trim() {
        "development" => Ok(Role::Dev),
        "staging" => Ok(Role::Staging),
        "production" => Ok(Role::Production),
        _ => Err(invalid(
            field,
            "must be 'development', 'staging', or 'production'",
        )),
    }
}

fn parse_instance(input: &Value) -> bilibi_agent_api::Result<InstanceSettings> {
    let expected_role = parse_role("expected_role", &text_field(input, "expected_role"))?;
    let role = parse_role("role", &text_field(input, "role"))?;
    let label = input
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if label
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty() && !valid_instance_label(value))
    {
        return Err(invalid("label", "must be at most 40 bytes"));
    }
    let colour = input
        .get("colour")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_owned());
    if expected_role != Role::Production
        && colour
            .as_deref()
            .is_some_and(|value| !value.is_empty() && Colour::parse(value).is_none())
    {
        return Err(invalid(
            "colour",
            "must be '', 'info', 'success', 'warning', or 'danger'",
        ));
    }
    Ok(InstanceSettings {
        expected_role,
        role,
        label,
        colour,
    })
}

fn parse_mode(field: &str, raw: &str) -> bilibi_agent_api::Result<InstallationMode> {
    InstallationMode::parse(raw.trim())
        .ok_or_else(|| invalid(field, "must be 'shared' or 'isolated'"))
}

async fn preview(
    kind: &Write,
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
    transactional: bool,
) -> bilibi_agent_api::Result<Value> {
    match kind {
        Write::Locale => {
            authorize_operator(client, scope, LOCALIZATION_MANAGE).await?;
            let locale = parse_locale(input)?;
            let before = bound.locales.resolve_global(client, scope, None).await?;
            Ok(json!({
                "before_locale": before.locale,
                "before_source": locale_source(before.source),
                "locale": locale,
                "label": bilibi_locale::label(&locale),
            }))
        }
        Write::Instance => {
            Instances::authorize_in(client, scope).await?;
            let settings = parse_instance(input)?;
            let (before, stored_label, stored_colour) = bound.instances.read_stored(client).await?;
            if before.role != settings.expected_role {
                return Err(invalid(
                    "expected_role",
                    format!(
                        "expected_role does not match current role '{}'",
                        before.role.env_value()
                    ),
                ));
            }
            let label = settings
                .label
                .as_deref()
                .or(stored_label.as_deref())
                .unwrap_or("")
                .trim();
            let effective_label = if label.is_empty() {
                settings.role.label().to_owned()
            } else {
                label.to_owned()
            };
            let colour = if before.role == Role::Production {
                stored_colour.as_deref()
            } else {
                settings.colour.as_deref().or(stored_colour.as_deref())
            }
            .and_then(Colour::parse);
            let effective_colour = colour.unwrap_or_else(|| settings.role.colour()).as_str();
            Ok(json!({
                "before": {
                    "role": before.role.env_value(),
                    "label": before.label,
                    "colour": before.colour.as_str(),
                    "stored_label": stored_label,
                    "stored_colour": stored_colour,
                },
                "after": {
                    "role": settings.role.env_value(),
                    "label": effective_label,
                    "colour": effective_colour,
                },
                "requires_step_up": settings.role != before.role,
            }))
        }
        Write::InstallationMode => {
            bilibi_tenancy::prove_owner(client, scope).await?;
            let expected = parse_mode("expected_mode", &text_field(input, "expected_mode"))?;
            let mode = parse_mode("mode", &text_field(input, "mode"))?;
            let before = if transactional {
                bound
                    .instances
                    .installation_mode_for_update_in(client)
                    .await?
            } else {
                bound.instances.installation_mode_in(client).await?
            };
            if before != expected {
                return Err(invalid(
                    "expected_mode",
                    format!(
                        "expected_mode does not match current mode '{}'",
                        before.as_str()
                    ),
                ));
            }
            if mode != before {
                bound
                    .instances
                    .validate_installation_mode(mode)
                    .map_err(|_| {
                        invalid(
                            "mode",
                            "Shared service requires a code-free build with no customer extensions.",
                        )
                    })?;
            }
            Ok(json!({
                "before_mode": before.as_str(),
                "mode": mode.as_str(),
                "label": mode.label(),
                "customer_extensions": bound.instances.customer_extensions(),
                "requires_step_up": mode != before,
            }))
        }
        Write::DiagnosticsClear => {
            authorize_operator(client, scope, bilibi_perf::MANAGE).await?;
            let rows = bound.recorder.read_recorded_diagnostics(client).await?;
            let errors: i64 = rows
                .iter()
                .filter(|row| row.severity == "error")
                .map(|row| row.count)
                .sum();
            let warnings: i64 = rows
                .iter()
                .filter(|row| row.severity == "warning")
                .map(|row| row.count)
                .sum();
            let groups = rows.len() as i64;
            Ok(json!({
                "recorded_groups": groups,
                "recorded_errors": errors,
                "recorded_warnings": warnings,
                "already_clear": groups == 0,
            }))
        }
    }
}

async fn commit(
    kind: &Write,
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    match kind {
        Write::Locale => {
            let locale = parse_locale(input)?;
            // Reauthorize on the same transaction that persists the manual choice.
            authorize_operator(tx.sql(), scope, LOCALIZATION_MANAGE).await?;
            bound.locales.put_global(tx, scope, &locale).await?;
            let after = bound.locales.resolve_global(tx.sql(), scope, None).await?;
            Ok(json!({
                "locale": after.locale,
                "label": bilibi_locale::label(after.locale),
                "language": after.language,
                "source": locale_source(after.source),
            }))
        }
        Write::Instance => {
            let settings = parse_instance(input)?;
            bound.instances.save_in(tx, scope, settings).await?;
            instance_snapshot(bound, tx.sql()).await
        }
        Write::InstallationMode => {
            let expected = parse_mode("expected_mode", &text_field(input, "expected_mode"))?;
            let mode = parse_mode("mode", &text_field(input, "mode"))?;
            bound
                .instances
                .change_installation_mode_in(tx, scope, expected, mode)
                .await?;
            let after = bound.instances.installation_mode_in(tx.sql()).await?;
            Ok(json!({
                "mode": after.as_str(),
                "label": after.label(),
                "customer_extensions": bound.instances.customer_extensions(),
            }))
        }
        Write::DiagnosticsClear => {
            let cleared = bound.recorder.clear_diagnostics_in(tx, scope).await?;
            Ok(json!({
                "cleared_groups": cleared.groups,
                "cleared_errors": cleared.errors,
                "cleared_warnings": cleared.warnings,
            }))
        }
    }
}
