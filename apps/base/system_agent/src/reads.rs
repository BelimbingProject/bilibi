//! Read handlers for `base/system_agent`.
use crate::Bound;
use bilibi_agent_api::{Error as ApiError, OperationClient, OperationFuture, ReadHandler};
use bilibi_authz::authorize_operator;
use bilibi_database::{Db, Error};
use bilibi_locale::{Source, SUPPORTED};
use bilibi_system::{Instances, Role, LOCALIZATION_MANAGE};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

pub(crate) enum Read {
    Locale,
    Instance,
    InstallationMode,
    Diagnostics,
}

impl Read {
    async fn read_sql(
        &self,
        sql: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> bilibi_agent_api::Result<Value> {
        let bound = crate::bound()?;
        let data = match self {
            Self::Locale => {
                authorize_operator(sql, scope, LOCALIZATION_MANAGE).await?;
                let resolved = bound.locales.resolve_global(sql, scope, None).await?;
                let mut supported: Vec<_> = SUPPORTED
                    .iter()
                    .map(|entry| json!({ "code": entry.code, "label": entry.label }))
                    .collect();
                supported.sort_by(|a, b| {
                    a["label"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(b["label"].as_str().unwrap_or(""))
                });
                json!({
                    "locale": resolved.locale,
                    "label": bilibi_locale::label(resolved.locale),
                    "language": resolved.language,
                    "source": locale_source(resolved.source),
                    "inferred_country": resolved.inferred_country,
                    "supported": supported,
                })
            }
            Self::Instance => {
                Instances::authorize_in(sql, scope).await?;
                let (instance, stored_label, stored_colour) =
                    bound.instances.read_stored(sql).await?;
                json!({
                    "origin": instance.origin,
                    "role": instance.role.env_value(),
                    "label": instance.label,
                    "colour": instance.colour.as_str(),
                    "stored_label": stored_label,
                    "stored_colour": stored_colour,
                    "step_up_enforced": instance.role != Role::Dev,
                })
            }
            Self::InstallationMode => {
                bilibi_tenancy::prove_owner(sql, scope).await?;
                let mode = bound.instances.installation_mode_in(sql).await?;
                json!({
                    "mode": mode.as_str(),
                    "label": mode.label(),
                    "customer_extensions": bound.instances.customer_extensions(),
                })
            }
            Self::Diagnostics => return Err(ApiError::ChannelNotAllowed),
        };
        Ok(data)
    }
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn on_unit(&self) -> bool {
        matches!(self, Self::Diagnostics)
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            if matches!(self, Self::Diagnostics) {
                return Err(ApiError::ChannelNotAllowed);
            }
            let sql = client.sql_client().await?;
            Ok(self.read_sql(sql, scope).await?.into())
        })
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            if !matches!(self, Self::Diagnostics) {
                let sql = db.get().await.map_err(Error::from)?;
                return Ok(self.read_sql(&**sql, scope).await?.into());
            }
            let bound = crate::bound()?;
            {
                let sql = db.get().await.map_err(Error::from)?;
                authorize_operator(&**sql, scope, bilibi_perf::VIEW).await?;
            }
            let (rows, unavailable) = bound
                .recorder
                .list_diagnostics(db, &bound.diagnostic_providers)
                .await;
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
            let groups = rows.len();
            let truncated = groups > bilibi_perf::DIAGNOSTICS_ROW_LIMIT;
            let listed = rows
                .iter()
                .take(bilibi_perf::DIAGNOSTICS_ROW_LIMIT)
                .map(|row| {
                    Ok(json!({
                        "severity": row.severity,
                        "source": row.source,
                        "message": row.message,
                        "count": row.count,
                        "first_seen": row.first_seen_rfc3339()?,
                        "last_seen": row.last_seen_rfc3339()?,
                    }))
                })
                .collect::<bilibi_database::Result<Vec<_>>>()?;
            Ok(json!({
                "errors": errors,
                "warnings": warnings,
                "groups": groups,
                "truncated": truncated,
                "unavailable": unavailable,
                "rows": listed,
            })
            .into())
        })
    }
}

pub(crate) fn locale_source(source: Source) -> &'static str {
    match source {
        Source::Manual => "manual",
        Source::DeclaredDefault => "declared_default",
        Source::PlatformOperatorAddress => "platform_operator_address",
    }
}

pub(crate) fn map_page_error(error: ApiError) -> Error {
    match error {
        ApiError::Backend(error) => error,
        ApiError::Forbidden => Error::Forbidden,
        ApiError::NotFound => Error::NotFound,
        ApiError::InvalidInput(_) => Error::Invalid,
        _ => Error::Internal,
    }
}

pub(crate) async fn instance_snapshot(
    bound: &Bound,
    client: &(impl tokio_postgres::GenericClient + Sync),
) -> bilibi_agent_api::Result<Value> {
    let (instance, stored_label, stored_colour) = bound.instances.read_stored(client).await?;
    Ok(json!({
        "origin": instance.origin,
        "role": instance.role.env_value(),
        "label": instance.label,
        "colour": instance.colour.as_str(),
        "stored_label": stored_label,
        "stored_colour": stored_colour,
        "step_up_enforced": instance.role != Role::Dev,
    }))
}
