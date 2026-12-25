//! A company's calendar day. A business date (an invoice, a receipt, a price's
//! first day) is the day where the company works, never the UTC day or the
//! database's: in Kuala Lumpur those are yesterday until 08:00, and on
//! 1 January they are last year.
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{ProofClient, Scope};
use jiff::{civil::Date, tz::TimeZone, Timestamp};

/// The time zone a company works in: its own, else its tenant's, else UTC.
///
/// `None` reads the tenant's. Use it to date an instant that already happened:
/// `instant.to_zoned(zone).date()`.
///
/// Shared helper: `let zone = bilibi_datetime::company_zone(client, scope, Some(company)).await?;`
pub async fn company_zone(
    client: &dyn ProofClient,
    scope: &Scope,
    company: Option<OrganisationId>,
) -> Result<TimeZone> {
    let name: String = client
        .query_opt(
            "SELECT base_company_zone($1,$2)",
            &[&scope.tenant(), &company.map(OrganisationId::get)],
        )
        .await?
        .ok_or(Error::Internal)?
        .get(0);
    // PostgreSQL knows the zone; one this build does not is read as the
    // default, as `DisplayPolicy::display` reads it.
    Ok(TimeZone::get(&name).unwrap_or(TimeZone::UTC))
}

/// Today where a company works, the date a new business record takes.
///
/// `None` reads the tenant's day. A SQL statement asks
/// `(SELECT base_company_today($1,$2))` with the tenant and the company, which
/// may be NULL, instead of `CURRENT_DATE`.
///
/// Shared helper: `let today = bilibi_datetime::company_today(client, scope, scope.current_company()).await?;`
pub async fn company_today(
    client: &dyn ProofClient,
    scope: &Scope,
    company: Option<OrganisationId>,
) -> Result<Date> {
    let zone = company_zone(client, scope, company).await?;
    Ok(Timestamp::now().to_zoned(zone).date())
}
