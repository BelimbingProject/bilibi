//! How a company stands to the tenant: one of its own companies (the primary
//! company, its hierarchy and every company where staff hold a desk), or an
//! outside company with the relationship roles the own companies give it.
//! The company list filters and shows this the same way on the page and in
//! `core.company.list`, so a group with thousands of partners finds its own
//! companies and its customers or vendors in one step.
//!
//! The own set is [`crate::setup::tenant_own`] and a role counts when a
//! current, linked relationship from an own company names the company, the
//! same rule the partner rights use ([`crate::operating`]). Reading either is
//! company view: the companies already listed stay the same.
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ProofClient, ReadClient, Scope};
use std::collections::HashMap;
use tokio_postgres::types::ToSql;

/// A relationship role an own company gives to another company.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandingRole {
    pub code: String,
    pub name: String,
}

/// One listed company: whether it is one of the tenant's own companies and the
/// relationship roles the own companies give it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub own: bool,
    pub roles: Vec<StandingRole>,
}

/// What a reader may use of the standing: the own companies, and whether the
/// relationship roles are readable too (not for a tenant-setup scope, whose
/// reach stops at the own companies).
pub(crate) struct Reach {
    pub own: Vec<i64>,
    pub roles: bool,
}

/// Whether the reader may see company standing (`admin.company.view`).
pub(crate) async fn readable(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    bilibi_authz::holds_proof(client, scope, crate::VIEW).await
}

/// Whether relationship roles are readable for this scope (closed to a
/// tenant-setup scope, whose reach stops at the own companies).
pub(crate) fn reads_roles(scope: &Scope) -> bool {
    scope.setup_operator().is_none()
}

/// `None` when the reader holds no company view, so nothing is offered, shown
/// or filtered by it.
pub(crate) async fn reach(client: &dyn ProofClient, scope: &Scope) -> Result<Option<Reach>> {
    if !readable(client, scope).await? {
        return Ok(None);
    }
    let own = crate::setup::tenant_own(client, scope).await?;
    Ok(Some(Reach {
        own,
        roles: reads_roles(scope),
    }))
}

/// A relationship that counts: linked, and current on the tenant's day. `$1`
/// is the tenant, `rel` the relationship.
const CURRENT: &str = "rel.unlinked_at IS NULL \
 AND (rel.effective_from IS NULL OR rel.effective_from<=(SELECT base_company_today($1,NULL))) \
 AND (rel.effective_to IS NULL OR rel.effective_to>=(SELECT base_company_today($1,NULL)))";

/// The two list filters as SQL conditions over `company` (the alias of the
/// companies being listed), pushing what they bind onto `args`: the own ids
/// once, then the role code. Only an active filter adds a condition, so
/// PostgreSQL turns the role's `EXISTS` into a join; behind a bound-parameter
/// `OR` it would test every company one by one.
pub(crate) fn conditions(
    company: &str,
    own: Option<bool>,
    relationship: &str,
    ids: &[i64],
    args: &mut Vec<Box<dyn ToSql + Sync + Send>>,
) -> Vec<String> {
    let mut conditions = Vec::new();
    if own.is_none() && relationship.is_empty() {
        return conditions;
    }
    args.push(Box::new(ids.to_vec()));
    let ids = args.len();
    match own {
        Some(true) => conditions.push(format!("{company}.id = ANY(${ids}::bigint[])")),
        Some(false) => conditions.push(format!("NOT ({company}.id = ANY(${ids}::bigint[]))")),
        None => {}
    }
    if !relationship.is_empty() {
        args.push(Box::new(relationship.to_owned()));
        let role = args.len();
        conditions.push(format!(
            "EXISTS(SELECT 1 FROM company_relationships rel \
             JOIN company_relationship_roles role ON role.tenant_id=rel.tenant_id AND role.id=rel.role_id \
             WHERE rel.tenant_id={company}.tenant_id AND rel.target_organisation_id={company}.id \
             AND rel.source_organisation_id = ANY(${ids}::bigint[]) AND role.code=${role}::text AND {CURRENT})"
        ));
    }
    conditions
}

/// Refuses a filter the reader may not use.
pub(crate) fn check_filters(
    reach: &Option<Reach>,
    own: Option<bool>,
    relationship: &str,
) -> Result<()> {
    if relationship.chars().count() > 64 {
        return Err(Error::Invalid);
    }
    if own.is_some() && reach.is_none() {
        return Err(Error::Forbidden);
    }
    if !relationship.is_empty() && !reach.as_ref().is_some_and(|reach| reach.roles) {
        return Err(Error::Forbidden);
    }
    Ok(())
}

const ROLES_SQL: &str = "SELECT rel.target_organisation_id, role.code, role.name \
 FROM company_relationships rel \
 JOIN company_relationship_roles role ON role.tenant_id=rel.tenant_id AND role.id=rel.role_id \
 WHERE rel.tenant_id=$1 AND rel.target_organisation_id = ANY($2::bigint[]) \
 AND rel.source_organisation_id = ANY($3::bigint[]) AND ";

/// The standing of each listed company, or nothing when the reader has none.
pub(crate) async fn of(
    client: &dyn ReadClient,
    scope: &Scope,
    reach: &Option<Reach>,
    ids: &[i64],
) -> Result<Option<HashMap<i64, Standing>>> {
    let Some(reach) = reach else {
        return Ok(None);
    };
    let mut standings: HashMap<i64, Standing> = ids
        .iter()
        .map(|id| {
            (
                *id,
                Standing {
                    own: reach.own.binary_search(id).is_ok(),
                    roles: Vec::new(),
                },
            )
        })
        .collect();
    if reach.roles && !ids.is_empty() {
        let sql =
            format!("{ROLES_SQL}{CURRENT} GROUP BY 1,2,3 ORDER BY lower(role.name), role.code");
        for row in client
            .query(&sql, &[&scope.tenant(), &ids, &reach.own])
            .await?
        {
            if let Some(standing) = standings.get_mut(&row.get::<_, i64>(0)) {
                standing.roles.push(StandingRole {
                    code: row.get(1),
                    name: row.get(2),
                });
            }
        }
    }
    Ok(Some(standings))
}

/// The roles the own companies give, for the list's relationship filter: the
/// tenant's role catalog, retired roles last, none when the reader may not
/// read them.
pub(crate) async fn role_choices(
    client: &dyn ReadClient,
    scope: &Scope,
    reach: &Option<Reach>,
) -> Result<Vec<StandingRole>> {
    if !reach.as_ref().is_some_and(|reach| reach.roles) {
        return Ok(Vec::new());
    }
    Ok(client
        .query(
            "SELECT code, name FROM company_relationship_roles WHERE tenant_id=$1 \
             ORDER BY (retired_on IS NOT NULL), lower(name), code",
            &[&scope.tenant()],
        )
        .await?
        .iter()
        .map(|row| StandingRole {
            code: row.get(0),
            name: row.get(1),
        })
        .collect())
}
