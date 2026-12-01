//! Read handlers for `base/system_agent`.
use crate::Bound;
use bilibi_agent_api::{Error as ApiError, OperationClient, OperationFuture, ReadHandler};
use bilibi_authz::authorize_operator;
use bilibi_database::Error;
use bilibi_locale::{Source, SUPPORTED};
use bilibi_system::{Instances, Role, LOCALIZATION_MANAGE};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

pub(crate) enum Read {
    Locale,
    Instance,
    InstallationMode,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        crate::ID
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = crate::bound()?;
            let client = client.sql_client().await?;
            let data = match self {
                Self::Locale => {
                    authorize_operator(client, scope, LOCALIZATION_MANAGE).await?;
                    let resolved = bound.locales.resolve_global(client, scope, None).await?;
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
                    Instances::authorize_in(client, scope).await?;
                    let (instance, stored_label, stored_colour) =
                        bound.instances.read_stored(client).await?;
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
                    bilibi_tenancy::prove_owner(client, scope).await?;
                    let mode = bound.instances.installation_mode_in(client).await?;
                    json!({
                        "mode": mode.as_str(),
                        "label": mode.label(),
                        "customer_extensions": bound.instances.customer_extensions(),
                    })
                }
            };
            Ok(data.into())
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
