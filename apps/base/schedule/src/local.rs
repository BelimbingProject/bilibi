//! Personal subscriptions run at a wall-clock time in the owner's zone.
use bilibi_database::{Error, Result};
use bilibi_tenancy::{Authentication, Scope};
use jiff::{civil::Date, tz::TimeZone, Timestamp};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
}
impl Frequency {
    pub fn key(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LocalPlan {
    pub frequency: Frequency,
    pub at_minute: i16,
    pub weekday: Option<i16>,
    pub monthday: Option<i16>,
}

/// The first wall-clock occurrence of `plan` after `after`, in `zone`.
pub fn next_run(after: Timestamp, plan: &LocalPlan, zone: &str) -> Option<Timestamp> {
    let tz = TimeZone::get(zone).ok()?;
    let mut date: Date = after.to_zoned(tz.clone()).date();
    let (hour, minute) = ((plan.at_minute / 60) as i8, (plan.at_minute % 60) as i8);
    for _ in 0..400 {
        let due = match plan.frequency {
            Frequency::Daily => true,
            Frequency::Weekly => Some(date.weekday().to_monday_one_offset() as i16) == plan.weekday,
            Frequency::Monthly => Some(date.day() as i16) == plan.monthday,
        };
        if due {
            let at = date
                .at(hour, minute, 0, 0)
                .to_zoned(tz.clone())
                .ok()?
                .timestamp();
            if at > after {
                return Some(at);
            }
        }
        date = date.tomorrow().ok()?;
    }
    None
}

/// Resolve an existing subscription's owner again, without a browser session.
/// Missing access pauses that subscription. A database failure must retry.
pub async fn subscription_owner(
    authentication: &Authentication,
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    user: i64,
    company: Option<i64>,
    capability: &str,
) -> Result<Option<Scope>> {
    let scope = match authentication
        .authenticate_job(client, tenant, user, company)
        .await
    {
        Ok(scope) => scope,
        Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    match bilibi_authz::authorize_key(client, &scope, capability).await {
        Ok(()) => Ok(Some(scope)),
        Err(Error::Forbidden) => Ok(None),
        Err(error) => Err(error),
    }
}
