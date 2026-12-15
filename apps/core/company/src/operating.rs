//! Which companies a role may work in.
//!
//! The directory names the tenant's live companies. A current customer, vendor
//! or prospect relationship marks a trading partner, and a role never reaches
//! one. The primary company and its hierarchy stay reachable: that group is
//! who the tenant trades as. A desk is not part of this decision.
use crate::organisation::Directory;
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{OrganisationDirectory, ProofClient, Scope};

const TRADING: &[&str] = &["customer", "vendor", "prospect"];

const TRADING_SQL: &str = "SELECT COALESCE(ARRAY(SELECT DISTINCT r.target_organisation_id \
 FROM company_relationships r \
 JOIN company_relationship_roles role ON role.tenant_id=r.tenant_id AND role.id=r.role_id \
 WHERE r.tenant_id=$1 AND r.target_organisation_id IS NOT NULL AND r.unlinked_at IS NULL \
 AND (r.effective_from IS NULL OR r.effective_from<=CURRENT_DATE) \
 AND (r.effective_to IS NULL OR r.effective_to>=CURRENT_DATE) \
 AND role.code = ANY($2::text[])), '{}')";

/// Companies a current customer, vendor or prospect relationship points at.
pub(crate) async fn trading_targets(client: &dyn ProofClient, scope: &Scope) -> Result<Vec<i64>> {
    let row = client
        .query_opt(TRADING_SQL, &[&scope.tenant(), &TRADING])
        .await?
        .ok_or(Error::Internal)?;
    Ok(row.get(0))
}

/// `Operating` is a company the tenant trades as. `Trading` is a customer,
/// vendor or prospect. `Missing` is deleted, another tenant, or not a company.
pub(crate) enum Standing {
    Operating,
    Trading,
    Missing,
}

/// One company, proved by the directory. Company 0 is never read.
pub(crate) async fn standing(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
) -> Result<Standing> {
    let Ok(id) = OrganisationId::new(company) else {
        return Ok(Standing::Missing);
    };
    if Directory.lookup(client, scope, id).await?.is_none() {
        return Ok(Standing::Missing);
    }
    let hierarchy = crate::setup::hierarchy_ids(client, scope).await?;
    if hierarchy.contains(&company) {
        return Ok(Standing::Operating);
    }
    let trading = trading_targets(client, scope).await?;
    Ok(if trading.contains(&company) {
        Standing::Trading
    } else {
        Standing::Operating
    })
}

/// Every operating company of the tenant, named by the directory, in one pass.
pub(crate) async fn named(
    client: &dyn ProofClient,
    scope: &Scope,
) -> Result<Vec<bilibi_tenancy::NamedOrganisation>> {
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
}

pub(crate) fn require_operating(standing: Standing) -> Result<()> {
    match standing {
        Standing::Operating => Ok(()),
        Standing::Trading => Err(Error::Forbidden),
        Standing::Missing => Err(Error::NotFound),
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
