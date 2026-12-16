//! Structural filtering of staff roles (ADR 16): derives portal capabilities
//! and all-portal system roles from the contributed vocabulary so staff grids
//! and pickers never expose portal roles or hardcode role names.
use crate::{vocabulary, Audience};
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

fn portal_vocabulary() -> Result<(Vec<&'static str>, Vec<&'static str>)> {
    let vocab = vocabulary()?;
    let is_portal = |key: &str| {
        vocab
            .capabilities
            .get(key)
            .is_some_and(|owned| owned.definition.audience == Audience::Portal)
    };
    let portal_caps: Vec<&'static str> = vocab
        .capabilities
        .values()
        .filter(|owned| owned.definition.audience == Audience::Portal)
        .map(|owned| owned.definition.key)
        .collect();
    let portal_codes: Vec<&'static str> = vocab
        .roles
        .values()
        .filter(|role| {
            !role.definition.grant_all
                && !role.capabilities.is_empty()
                && role.capabilities.iter().all(|key| is_portal(key))
        })
        .map(|role| role.definition.code)
        .collect();
    Ok((portal_codes, portal_caps))
}

/// Every staff role of `scope.tenant()`, by name, excluding portal roles
/// (contributed all-portal roles or any role carrying a portal capability).
pub async fn staff_roles(client: &impl GenericClient, scope: &Scope) -> Result<Vec<(i64, String)>> {
    let (portal_codes, portal_caps) = portal_vocabulary()?;
    let rows = client
        .query(
            "SELECT r.id, r.name \
             FROM roles r \
             WHERE r.tenant_id = $1 \
               AND (r.code IS NULL OR NOT (r.code = ANY($2))) \
               AND NOT EXISTS ( \
                 SELECT 1 FROM role_capabilities rc \
                 WHERE rc.tenant_id = r.tenant_id \
                   AND rc.role_id = r.id \
                   AND rc.capability = ANY($3) \
               ) \
             ORDER BY lower(r.name), r.id \
             LIMIT 500",
            &[&scope.tenant(), &portal_codes, &portal_caps],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// The subset of `ids` that are existing staff roles of `scope.tenant()`,
/// sorted ascending. Portal roles, unknown IDs, and roles of other tenants are
/// excluded.
pub async fn filter_staff_role_ids(
    client: &impl GenericClient,
    scope: &Scope,
    ids: &[i64],
) -> Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let (portal_codes, portal_caps) = portal_vocabulary()?;
    let rows = client
        .query(
            "SELECT r.id \
             FROM roles r \
             WHERE r.tenant_id = $1 \
               AND r.id = ANY($2) \
               AND (r.code IS NULL OR NOT (r.code = ANY($3))) \
               AND NOT EXISTS ( \
                 SELECT 1 FROM role_capabilities rc \
                 WHERE rc.tenant_id = r.tenant_id \
                   AND rc.role_id = r.id \
                   AND rc.capability = ANY($4) \
               ) \
             ORDER BY r.id",
            &[&scope.tenant(), &ids, &portal_codes, &portal_caps],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}
