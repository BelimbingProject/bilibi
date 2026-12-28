//! Which companies a role may work in.
//!
//! The directory names the tenant's live companies. A current customer, vendor
//! or prospect relationship marks a trading partner, and a role never reaches
//! one. The primary company and its hierarchy stay reachable: that group is
//! who the tenant trades as. A desk is not part of this decision. The whole
//! tenant shares one answer, so a relationship is current on the tenant's day.
use crate::{answers, organisation::Directory};
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{OrganisationDirectory, ProofClient, Scope};

const TRADING: &[&str] = &["customer", "vendor", "prospect"];

const TRADING_SQL: &str = "SELECT COALESCE(ARRAY(SELECT DISTINCT r.target_organisation_id \
 FROM company_relationships r \
 JOIN company_relationship_roles role ON role.tenant_id=r.tenant_id AND role.id=r.role_id \
 WHERE r.tenant_id=$1 AND r.target_organisation_id IS NOT NULL AND r.unlinked_at IS NULL \
 AND (r.effective_from IS NULL OR r.effective_from<=(SELECT base_company_today($1,NULL))) \
 AND (r.effective_to IS NULL OR r.effective_to>=(SELECT base_company_today($1,NULL))) \
 AND role.code = ANY($2::text[])), '{}')";

const PARTNER_LINKS_SQL: &str = "SELECT COALESCE(ARRAY(SELECT DISTINCT r.target_organisation_id \
 FROM company_relationships r \
 JOIN company_relationship_roles role ON role.tenant_id=r.tenant_id AND role.id=r.role_id \
 WHERE r.tenant_id=$1 AND r.source_organisation_id = ANY($2::bigint[]) \
 AND r.target_organisation_id IS NOT NULL AND r.unlinked_at IS NULL \
 AND (r.effective_from IS NULL OR r.effective_from<=(SELECT base_company_today($1,NULL))) \
 AND (r.effective_to IS NULL OR r.effective_to>=(SELECT base_company_today($1,NULL))) \
 AND role.code = ANY($3::text[])), '{}')";

/// Companies a current customer, vendor or prospect relationship points at.
pub(crate) async fn trading_targets(client: &dyn ProofClient, scope: &Scope) -> Result<Vec<i64>> {
    let ask = async {
        let row = client
            .query_opt(TRADING_SQL, &[&scope.tenant(), &TRADING])
            .await?
            .ok_or(Error::Internal)?;
        Ok(row.get(0))
    };
    scope.remembered(answers::Trading, ask).await
}

/// Companies a current link from one of the organisation's own companies names
/// as a customer or prospect, and those one names as a vendor. A company may
/// be in both.
#[derive(Clone, Debug, Default)]
pub(crate) struct PartnerLinks {
    pub(crate) customers: Vec<i64>,
    pub(crate) vendors: Vec<i64>,
}
pub(crate) async fn partner_links(client: &dyn ProofClient, scope: &Scope) -> Result<PartnerLinks> {
    let ask = async {
        let own = crate::setup::tenant_own(client, scope).await?;
        if own.is_empty() {
            return Ok(PartnerLinks::default());
        }
        let mut links = PartnerLinks::default();
        for (codes, ids) in [
            (&["customer", "prospect"][..], &mut links.customers),
            (&["vendor"][..], &mut links.vendors),
        ] {
            *ids = client
                .query_opt(PARTNER_LINKS_SQL, &[&scope.tenant(), &own, &codes])
                .await?
                .ok_or(Error::Internal)?
                .get(0);
        }
        Ok(links)
    };
    scope.remembered(answers::Partners, ask).await
}

/// `Operating` is a company the tenant trades as. `Trading` is a customer,
/// vendor or prospect. `Missing` is deleted, another tenant, or not a company.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatingStanding {
    Operating,
    Trading,
    Missing,
}

/// One live, unarchived operating company a staff desk or invitation may choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatingCompany {
    pub id: i64,
    pub name: String,
    pub code: String,
}

/// One company, proved by the directory. Company 0 is never read.
pub async fn operating_standing(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
) -> Result<OperatingStanding> {
    let Ok(id) = OrganisationId::new(company) else {
        return Ok(OperatingStanding::Missing);
    };
    let ask = async {
        if Directory.lookup(client, scope, id).await?.is_none() {
            return Ok(OperatingStanding::Missing);
        }
        let hierarchy = crate::setup::hierarchy_ids(client, scope).await?;
        if hierarchy.contains(&company) {
            return Ok(OperatingStanding::Operating);
        }
        let trading = trading_targets(client, scope).await?;
        Ok(if trading.contains(&company) {
            OperatingStanding::Trading
        } else {
            OperatingStanding::Operating
        })
    };
    scope.remembered(answers::Standing { company }, ask).await
}

/// Live, unarchived operating companies of the tenant, excluding trading
/// partners (customers, vendors and prospects outside the primary hierarchy).
pub async fn writable_operating_companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<OperatingCompany>> {
    let own = crate::setup::own_companies(client, scope).await?;
    let hierarchy = crate::setup::hierarchy_ids(client, scope).await?;
    let trading = trading_targets(client, scope).await?;
    Ok(client
        .query(
            "SELECT id, name, code FROM companies \
             WHERE tenant_id=$1 AND deleted_at IS NULL AND status<>'archived' \
             AND ($2::bigint[] IS NULL OR id = ANY($2::bigint[])) \
             AND (id = ANY($3::bigint[]) OR NOT (id = ANY($4::bigint[]))) \
             ORDER BY lower(name), id",
            &[&scope.tenant(), &own, &hierarchy, &trading],
        )
        .await?
        .into_iter()
        .map(|row| OperatingCompany {
            id: row.get(0),
            name: row.get(1),
            code: row.get::<_, Option<String>>(2).unwrap_or_default(),
        })
        .collect())
}

/// Whether a company is an operating company of `tenant` (not a trading
/// partner outside the primary hierarchy), for system-context flows like
/// invitation acceptance that run before the invitee has a signed-in scope.
pub async fn is_operating_in(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company: i64,
) -> Result<bool> {
    let hierarchy: Vec<i64> = client
        .query_one(crate::setup::HIERARCHY_SQL, &[&tenant])
        .await?
        .get(0);
    if hierarchy.contains(&company) {
        return Ok(true);
    }
    let trading: Vec<i64> = client
        .query_one(TRADING_SQL, &[&tenant, &TRADING])
        .await?
        .get(0);
    Ok(!trading.contains(&company))
}

/// Every operating company of the tenant, named by the directory, in one pass.
pub async fn operating_companies(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
    let ask = async {
        let listed = Directory.in_scope(client, scope).await?;
        let hierarchy = crate::setup::hierarchy_ids(client, scope).await?;
        let trading = trading_targets(client, scope).await?;
        Ok(listed
            .into_iter()
            .filter(|company| {
                let id = company.id.get();
                hierarchy.contains(&id) || !trading.contains(&id)
            })
            .collect())
    };
    scope.remembered(answers::Operated, ask).await
}

pub(crate) fn require_operating(standing: OperatingStanding) -> Result<()> {
    match standing {
        OperatingStanding::Operating => Ok(()),
        OperatingStanding::Trading => Err(Error::Forbidden),
        OperatingStanding::Missing => Err(Error::NotFound),
    }
}

/// The tenant's sole live, unarchived operating company, or `None` when there
/// are none or more than one. Trading partners (current customers, vendors and
/// prospects outside the primary company's hierarchy) do not create ambiguity
/// for a single-company tenant.
///
/// Accepts a raw `tenant` ID rather than a sealed `Scope` because invitation
/// acceptance runs before the invitee has a signed-in scope; callers still
/// prove the returned company with `require_writable_in`.
pub async fn sole_writable_operating_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
) -> Result<Option<i64>> {
    let hierarchy: Vec<i64> = client
        .query_one(crate::setup::HIERARCHY_SQL, &[&tenant])
        .await?
        .get(0);
    let trading: Vec<i64> = client
        .query_one(TRADING_SQL, &[&tenant, &TRADING])
        .await?
        .get(0);
    let rows = client
        .query(
            "SELECT id FROM companies \
             WHERE tenant_id=$1 AND deleted_at IS NULL AND status<>'archived' \
             AND (id = ANY($2::bigint[]) OR NOT (id = ANY($3::bigint[]))) \
             ORDER BY id LIMIT 2",
            &[&tenant, &hierarchy, &trading],
        )
        .await?;
    Ok(match rows.as_slice() {
        [row] => Some(row.get(0)),
        _ => None,
    })
}
