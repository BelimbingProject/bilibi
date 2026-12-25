//! Safe-write operation handlers for `base/system_agent`.
use crate::{
    reads::{instance_snapshot, locale_source},
    Bound,
};
use bilibi_agent_api::{invalid, text_field, OperationClient, OperationFuture, WriteHandler};
use bilibi_authz::authorize_operator;
use bilibi_database::MutationTransaction;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_system::{InstanceSettings, Instances, LOCALIZATION_MANAGE};
use bilibi_system_instance::{InstallationMode, Role};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

pub(crate) enum Write {
    Locale,
    Instance,
    InstallationMode,
    DiagnosticsClear,
    Feedback,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(match self {
            Self::Locale => "/system/localization",
            Self::Instance => "/system/instance",
            Self::InstallationMode => "/system/installation",
            Self::DiagnosticsClear => bilibi_perf::DIAGNOSTICS_PATH,
            Self::Feedback => "/system/feedback",
        }))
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
    Ok(InstanceSettings {
        expected_role,
        role,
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
            let before = bound.instances.read_stored(client).await?;
            if before.role != settings.expected_role {
                return Err(invalid(
                    "expected_role",
                    format!(
                        "expected_role does not match current role '{}'",
                        before.role.env_value()
                    ),
                ));
            }
            Ok(json!({
                "before": {"role": before.role.env_value()},
                "after": {"role": settings.role.env_value()},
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
        Write::Feedback => {
            let (kind, area, summary, _details) = parse_feedback(input)?;
            Ok(json!({
                "kind": kind,
                "area": area,
                "summary": summary,
            }))
        }
    }
}

fn parse_feedback(input: &Value) -> bilibi_agent_api::Result<(String, String, String, String)> {
    let kind = text_field(input, "kind").trim().to_ascii_lowercase();
    if !bilibi_system::feedback::KINDS.contains(&kind.as_str()) {
        return Err(invalid("kind", "must be 'bug', 'friction', or 'idea'"));
    }
    let summary = text_field(input, "summary").trim().to_owned();
    if summary.is_empty() || summary.chars().count() > 200 {
        return Err(invalid("summary", "must be 1 to 200 characters"));
    }
    let area = text_field(input, "area").trim().chars().take(200).collect();
    let details = text_field(input, "details")
        .trim()
        .chars()
        .take(4000)
        .collect();
    Ok((kind, area, summary, details))
}

/// Names the AI connection behind the request through the principal
/// directory, the same attribution Record History uses: its display label (or
/// `@handle`), falling back to its agent id, and then to the durable
/// `AI connection #<id>` when nothing can be resolved.
async fn ai_attribution(
    directory: &PrincipalDirectory,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> (String, Option<i64>) {
    let Some(agent) = scope.agent() else {
        return (String::new(), None);
    };
    let connection = agent.connection();
    let Ok(principal) = PrincipalRef::new(PrincipalKind::AgentConnection, connection) else {
        return (format!("AI connection #{connection}"), Some(connection));
    };
    let name = directory
        .rank(client, scope, &[principal], &Query::default())
        .await
        .ok()
        .and_then(|ranked| {
            ranked
                .named
                .into_iter()
                .find(|named| named.principal == principal)
                .map(|named| named.name)
        })
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("AI connection #{connection}"));
    (name, Some(connection))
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
            let sev = input.get("severity").and_then(Value::as_str);
            let src = input.get("source").and_then(Value::as_str);
            let kind = input.get("kind").and_then(Value::as_str);
            let cleared = match (sev, src, kind) {
                (Some(s), Some(src), Some(k)) => {
                    bound
                        .recorder
                        .clear_diagnostic_in(tx, scope, s, src, k)
                        .await?
                }
                (None, None, None) => bound.recorder.clear_diagnostics_in(tx, scope).await?,
                _ => return Err(bilibi_database::Error::Invalid.into()),
            };
            Ok(json!({
                "cleared_groups": cleared.groups,
                "cleared_errors": cleared.errors,
                "cleared_warnings": cleared.warnings,
            }))
        }
        Write::Feedback => {
            let (kind, area, summary, details) = parse_feedback(input)?;
            let tenant_id = scope.tenant();
            let user_id = scope.user();
            // The AI connection that sent it, never the account it works for.
            let (actor_name, actor_connection) =
                ai_attribution(&bound.directory, tx.sql(), scope).await;
            let kind_out = kind.clone();
            let summary_out = summary.clone();
            let id = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let row = sql
                            .query_one(
                                "INSERT INTO base_feedback (tenant_id, user_id, source, actor_name, actor_connection_id, kind, area, summary, details, app_version) \
                                 VALUES ($1, $2, 'agent', $3, $4, $5, $6, $7, $8, '') RETURNING id",
                                &[&tenant_id, &user_id, &actor_name, &actor_connection, &kind, &area, &summary, &details],
                            )
                            .await?;
                        let id: i64 = row.get(0);
                        Ok((
                            id,
                            vec![bilibi_database::Change {
                                kind: "platform_feedback".into(),
                                id,
                                old: Value::Null,
                                new: json!({"source": "agent", "kind": kind, "area": area, "summary": summary}),
                            }],
                        ))
                    })
                })
                .await?;
            let wake_tenant = bilibi_tenancy::platform_operator(tx.sql())
                .await?
                .map_or(tenant_id, |operator| operator.id);
            tx.after_commit(move || bilibi_system::feedback::notify(wake_tenant));
            Ok(json!({
                "id": id,
                "kind": kind_out,
                "summary": summary_out,
                "status": "new",
            }))
        }
    }
}
