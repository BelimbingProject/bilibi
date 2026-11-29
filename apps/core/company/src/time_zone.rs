//! The company's time zone on its own page: `localization.timezone` at
//! Company scope, owned by Base Datetime. This module adds no setting, no
//! validator and no capability; it reads and writes that one definition through
//! Base Settings, like System Settings does, so both doors share the validator,
//! `admin.company.update` and the `settings.company.save` audit action.
use crate::{organisation, WriteError, UPDATE};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_datetime::TIMEZONE_KEY;
use bilibi_settings::{ScopeKind, Settings, Target};
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::json;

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
