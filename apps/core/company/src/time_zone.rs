//! The company's time zone on its own page: `localization.timezone` at
//! Company scope, owned by Base Datetime. This module adds no setting, no
//! validator and no capability. Both doors call the same write through Base
//! Settings and audit the Company setting change.
use crate::{organisation, WriteError, UPDATE};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_datetime::TIMEZONE_KEY;
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{ScopeKind, Settings, Target};
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const SET: &str = "core.company.time_zone.set";
static SETTINGS: OnceLock<Arc<Settings>> = OnceLock::new();

pub(crate) fn bind(settings: Arc<Settings>) -> bilibi_module_registry::Result<()> {
    SETTINGS.set(settings).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate company time zone binding".into())
    })
}

fn input<'a>(scope: &Scope, value: &'a Value) -> bilibi_agent_api::Result<(i64, Option<&'a str>)> {
    let company = bilibi_agent_api::work_company_id(scope, value)?;
    let zone = value["time_zone"].as_str();
    if zone.is_some_and(|zone| !bilibi_datetime::valid_timezone(zone)) {
        return Err(bilibi_agent_api::invalid(
            "time_zone",
            "must be a valid IANA time zone",
        ));
    }
    Ok((company, zone))
}

struct Set;

impl WriteHandler for Set {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
            "/company_id",
        ))
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        value: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (company, zone) = input(scope, value)?;
            super::agent_operations::authorize_update_target(client, scope, company).await?;
            // The zone is a company setting: the current desk or the tenant-wide reach.
            if !crate::organisation::reaches(client, scope, company).await? {
                return Err(Error::Forbidden.into());
            }
            super::agent_operations::reserve_writable_company(client, company, "company_id")?;
            Ok(json!({"company_id": company, "time_zone": zone, "inherits_tenant": zone.is_none()}).into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        value: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (company, zone) = input(scope, value)?;
            let settings = SETTINGS.get().ok_or(Error::Internal)?;
            write(settings, tx, scope, company, zone)
                .await
                .map_err(|error| match error {
                    WriteError::Access(error) => error,
                    WriteError::Archived => Error::Forbidden,
                    _ => Error::Internal,
                })?;
            Ok(json!({"company_id": company, "time_zone": zone, "inherits_tenant": zone.is_none()}).into())
        })
    }
}

fn input_schema() -> Value {
    json!({"type":"object","required":["time_zone"],"properties":{
        "company_id":{"type":"integer","minimum":1,"description":"Omit to use the current working company."},
        "time_zone":{"type":"string","nullable":true,"description":"IANA zone name, e.g. Asia/Kuala_Lumpur. Null follows the tenant default."}
    }})
}

fn output_schema() -> Value {
    json!({"type":"object","description":"The company ID, requested time zone and whether it follows the tenant default."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/company.time_zone", Provenance {
    module: "core/company", source: file!(), line: line!()
}, &Definitions {
    operations: &[Operation {
        key: SET,
        title: "Set a company's time zone",
        summary: "Choose the company's default time zone or clear its override so it follows the tenant.",
        keywords: &["company", "time zone", "localization"],
        capability: UPDATE,
        input: input_schema,
        output: output_schema,
        handler: Handler::SafeWrite(&Set),
        channels: Channels::Every,
        step_up: &[],
    }],
    guides: &[],
}) }

/// What the page shows for one company.
pub(crate) struct TimeZone {
    /// The company's own zone; empty while it follows the tenant.
    pub own: String,
    /// The zone in force, read back from Settings.
    pub effective: String,
    /// Where an inherited zone comes from, for the sentence beside it.
    pub inherited_from: &'static str,
    /// The stored value no longer converts, so the page asks for a new one.
    pub unreadable: bool,
}
impl TimeZone {
    /// "Asia/Kuala_Lumpur", or "Asia/Kuala_Lumpur (tenant default)" when the
    /// company sets none of its own.
    pub fn text(&self) -> String {
        if self.unreadable {
            "Not a valid time zone".into()
        } else if self.own.is_empty() {
            format!("{} ({})", self.effective, self.inherited_from)
        } else {
            self.effective.clone()
        }
    }
}

pub(crate) async fn read(
    settings: &Settings,
    client: &dyn ReadClient,
    scope: &Scope,
    company: i64,
) -> Result<TimeZone> {
    let target = Target::Company(
        bilibi_party_ids::OrganisationId::new(company).map_err(|_| Error::Invalid)?,
    );
    match settings.get(client, scope, target, TIMEZONE_KEY).await {
        Ok(found) => Ok(TimeZone {
            own: if found.overridden {
                found.value.as_str().unwrap_or_default().to_owned()
            } else {
                String::new()
            },
            effective: found.value.as_str().unwrap_or_default().to_owned(),
            inherited_from: match found.source.map(|source| source.kind) {
                Some(ScopeKind::Tenant) => "tenant default",
                _ => "system default",
            },
            unreadable: false,
        }),
        // A stored zone that no longer converts: show it needs fixing rather
        // than failing the whole page.
        Err(Error::Invalid) => Ok(TimeZone {
            own: String::new(),
            effective: String::new(),
            inherited_from: "system default",
            unreadable: true,
        }),
        Err(error) => Err(error),
    }
}

/// Sets the company's own zone, or clears it (`None`) so it follows the tenant
/// again. The capability is asked again inside the mutation transaction.
pub(crate) async fn write(
    settings: &Settings,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    zone: Option<&str>,
) -> std::result::Result<(), WriteError> {
    organisation::authorize_target(tx.sql(), scope, company, UPDATE).await?;
    organisation::require_writable(tx.sql(), scope, company, true).await?;
    let target = Target::Company(
        bilibi_party_ids::OrganisationId::new(company).map_err(|_| Error::Invalid)?,
    );
    match zone {
        Some(zone) => {
            settings
                .put(tx, scope, target, TIMEZONE_KEY, json!(zone))
                .await?
        }
        None => settings.delete(tx, scope, target, TIMEZONE_KEY).await?,
    }
    Ok(())
}
