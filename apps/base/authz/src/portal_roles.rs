//! Contributed all-portal role inspection and customer-account role grants.
//!
//! Keeps ADR 16 audience separation intact: only contributed, reconciled,
//! non-grant-all roles whose every capability has `Audience::Portal` may be
//! listed or assigned to a customer account, never a staff role or staff key,
//! and never onto a staff account.
use super::Grants;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::{PortalScope, Scope};
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use tokio_postgres::GenericClient;

/// Metadata of one contributed all-portal role.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PortalRoleInfo {
    pub code: String,
    pub name: String,
    pub description: String,
}

fn check_staff_context(tx: &MutationTransaction<'_>, actor: &Scope) -> Result<()> {
    let expected = actor.mutation_context("");
    let actual = tx.context();
    if actual.tenant != expected.tenant
        || actual.actor.kind != expected.actor.kind
        || actual.actor.id != expected.actor.id
        || actual.actor_role != expected.actor_role
        || actual.actor_tenant != expected.actor_tenant
        || actual.impersonator.as_ref().map(|p| (&p.kind, &p.id))
            != expected.impersonator.as_ref().map(|p| (&p.kind, &p.id))
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

impl Grants {
    fn is_all_portal_role(&self, code: &str) -> bool {
        let Some(role) = self.vocabulary.roles.get(code) else {
            return false;
        };
        let is_portal = |key: &&str| {
            self.vocabulary
                .capabilities
                .get(*key)
                .is_some_and(|owned| owned.definition.audience == crate::Audience::Portal)
        };
        !role.definition.grant_all
            && !role.capabilities.is_empty()
            && role.capabilities.iter().all(is_portal)
    }

    /// Every contributed, non-grant-all role whose capabilities are all
    /// `Audience::Portal`, ordered by role code.
    pub fn portal_roles(&self) -> Vec<PortalRoleInfo> {
        self.vocabulary
            .roles
            .iter()
            .filter(|(code, _)| self.is_all_portal_role(code))
            .map(|(code, role)| PortalRoleInfo {
                code: (*code).to_owned(),
                name: role.definition.name.to_owned(),
                description: role.definition.description.to_owned(),
            })
            .collect()
    }

    /// Assigned contributed all-portal role codes for the requested customer
    /// accounts of `actor.tenant()`, sorted by code per user. Staff accounts
    /// and accounts outside the tenant are omitted.
    pub async fn customer_portal_roles(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        users: &[i64],
    ) -> Result<BTreeMap<i64, Vec<String>>> {
        self.verify_actor(client, actor).await?;
        let mut out = BTreeMap::new();
        if users.is_empty() {
            return Ok(out);
        }
        let valid_codes: Vec<String> = self.portal_roles().into_iter().map(|r| r.code).collect();
        if valid_codes.is_empty() {
            return Ok(out);
        }
        let rows = client
            .query(
                "SELECT pr.user_id, r.code \
                 FROM principal_roles pr \
                 JOIN roles r ON r.id = pr.role_id AND r.tenant_id = pr.tenant_id \
                 JOIN users u ON u.id = pr.user_id AND u.tenant_id = pr.tenant_id \
                 JOIN user_identities i ON i.id = u.identity_id \
                 WHERE pr.tenant_id = $1 \
                   AND pr.user_id = ANY($2) \
                   AND pr.company_id IS NULL \
                   AND u.deleted_at IS NULL \
                   AND i.kind = 'customer' \
                   AND r.is_system = true \
                   AND NOT r.grant_all \
                   AND r.code = ANY($3) \
                 ORDER BY pr.user_id, r.code",
                &[&actor.tenant(), &users, &valid_codes],
            )
            .await?;
        for row in rows {
            out.entry(row.get::<_, i64>(0))
                .or_insert_with(Vec::new)
                .push(row.get::<_, String>(1));
        }
        Ok(out)
    }

    /// Gives a customer a contributed portal role inside the caller's audited
    /// transaction (ADR 16: a customer's portal role is its owner's to
    /// assign). Core Portal calls it when a customer redeems the
    /// invitation a staff member made, so the authority is that invitation,
    /// not the customer. The role must be a contributed role whose every
    /// capability is a portal one, reconciled into the customer's tenant;
    /// anything else is refused.
    pub async fn assign_portal_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        customer: &PortalScope,
        code: &str,
    ) -> Result<()> {
        if !self.is_all_portal_role(code) {
            return Err(Error::Invalid);
        }
        let (tenant, user) = (customer.scope().tenant(), customer.scope().user());
        let code = code.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let role: i64 = sql
                    .query_opt(
                        "SELECT id FROM roles WHERE tenant_id=$1 AND code=$2 AND is_system=true AND NOT grant_all FOR UPDATE",
                        &[&tenant, &code],
                    )
                    .await?
                    .ok_or(Error::Invalid)?
                    .get(0);
                let added = sql
                    .execute(
                        "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                        &[&tenant, &user, &role],
                    )
                    .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "authz.principal_role".into(),
                        id: role,
                        old: json!({"user": user, "assigned": added == 0}),
                        new: json!({"user": user, "assigned": true}),
                    }],
                ))
            })
        })
        .await
    }

    /// Gives (`assigned == true`) or removes (`assigned == false`) one
    /// contributed, reconciled, non-grant-all, all-portal role on a customer
    /// account of `actor.tenant()`, audited in `tx` as the acting staff member.
    ///
    /// Enforces ADR 16 audience rules: refuses customer actors, system
    /// principals, non-customer targets, grant-all roles, custom roles, and
    /// any role carrying a non-portal capability. Returns `Ok(true)` when an
    /// assignment changed and `Ok(false)` when the account already stood in
    /// that state (without writing an empty mutation). The caller (Core Portal)
    /// proves its own staff capability before invoking this boundary.
    pub async fn set_customer_portal_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        user: i64,
        code: &str,
        assigned: bool,
    ) -> Result<bool> {
        if user <= 0 || !self.is_all_portal_role(code) {
            return Err(Error::Invalid);
        }
        self.verify_actor(tx.sql(), actor).await?;
        check_staff_context(tx, actor)?;
        let tenant = actor.tenant();
        let is_customer = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM users u JOIN user_identities i ON i.id = u.identity_id \
                 WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL AND i.kind='customer' \
                 FOR UPDATE OF u",
                &[&tenant, &user],
            )
            .await?
            .is_some();
        if !is_customer {
            return Err(Error::NotFound);
        }
        let role_id: i64 = tx
            .sql()
            .query_opt(
                "SELECT id FROM roles WHERE tenant_id=$1 AND code=$2 AND is_system=true AND NOT grant_all FOR SHARE",
                &[&tenant, &code],
            )
            .await?
            .ok_or(Error::Invalid)?
            .get(0);
        // Re-verify the staff actor after blocking locks so revocation during lock wait fails closed.
        self.verify_actor(tx.sql(), actor).await?;
        // Defense in depth: verify every persisted grant on the role row is still
        // a portal capability before assigning it to a customer account.
        if assigned {
            let stored: Vec<String> = tx
                .sql()
                .query(
                    "SELECT capability FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2",
                    &[&tenant, &role_id],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            let all_portal = !stored.is_empty()
                && stored.iter().all(|key| {
                    self.vocabulary
                        .capabilities
                        .get(key.as_str())
                        .is_some_and(|owned| owned.definition.audience == crate::Audience::Portal)
                });
            if !all_portal {
                return Err(Error::Invalid);
            }
        }
        let had = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM principal_roles WHERE tenant_id=$1 AND user_id=$2 AND role_id=$3 AND company_id IS NULL FOR UPDATE",
                &[&tenant, &user, &role_id],
            )
            .await?
            .is_some();
        if had == assigned {
            return Ok(false);
        }
        let code_owned = code.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let changed = if assigned {
                    sql.execute(
                        "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                        &[&tenant, &user, &role_id],
                    )
                    .await?
                } else {
                    sql.execute(
                        "DELETE FROM principal_roles WHERE tenant_id=$1 AND user_id=$2 AND role_id=$3 AND company_id IS NULL",
                        &[&tenant, &user, &role_id],
                    )
                    .await?
                };
                if changed == 0 {
                    return Ok((false, Vec::new()));
                }
                Ok((
                    true,
                    vec![Change {
                        kind: "authz.principal_role".into(),
                        id: role_id,
                        old: json!({"user": user, "code": code_owned, "assigned": had}),
                        new: json!({"user": user, "code": code_owned, "assigned": assigned}),
                    }],
                ))
            })
        })
        .await
    }
}
