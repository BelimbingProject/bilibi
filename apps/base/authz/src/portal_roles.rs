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

    fn portal_role_info(&self, code: &str) -> Option<PortalRoleInfo> {
        if !self.is_all_portal_role(code) {
            return None;
        }
        let role = self.vocabulary.roles.get(code)?;
        Some(PortalRoleInfo {
            code: code.to_owned(),
            name: role.definition.name.to_owned(),
            description: role.definition.description.to_owned(),
        })
    }

    fn stored_caps_all_portal(&self, stored: &[String]) -> bool {
        !stored.is_empty()
            && stored.iter().all(|key| {
                self.vocabulary
                    .capabilities
                    .get(key.as_str())
                    .is_some_and(|owned| owned.definition.audience == crate::Audience::Portal)
            })
    }

    async fn resolve_reconciled_role_id(
        &self,
        client: &impl GenericClient,
        tenant: i64,
        code: &str,
        require_portal_caps: bool,
        lock_share: bool,
    ) -> Result<Option<i64>> {
        if !self.is_all_portal_role(code) {
            return Ok(None);
        }
        let sql = if lock_share {
            "SELECT id FROM roles WHERE tenant_id=$1 AND code=$2 AND is_system=true AND NOT grant_all FOR SHARE"
        } else {
            "SELECT id FROM roles WHERE tenant_id=$1 AND code=$2 AND is_system=true AND NOT grant_all"
        };
        let Some(row) = client.query_opt(sql, &[&tenant, &code]).await? else {
            return Ok(None);
        };
        let role_id: i64 = row.get(0);
        if require_portal_caps {
            let stored: Vec<String> = client
                .query(
                    "SELECT capability FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2",
                    &[&tenant, &role_id],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            if !self.stored_caps_all_portal(&stored) {
                return Ok(None);
            }
        }
        Ok(Some(role_id))
    }

    /// Every contributed, reconciled, non-grant-all role of `actor.tenant()`
    /// whose vocabulary and stored capabilities are all `Audience::Portal`,
    /// ordered by role code.
    pub async fn portal_roles(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
    ) -> Result<Vec<PortalRoleInfo>> {
        self.verify_actor(client, actor).await?;
        let contributed: Vec<PortalRoleInfo> = self
            .vocabulary
            .roles
            .keys()
            .filter_map(|code| self.portal_role_info(code))
            .collect();
        if contributed.is_empty() {
            return Ok(Vec::new());
        }
        let codes: Vec<&str> = contributed.iter().map(|r| r.code.as_str()).collect();
        let rows = client
            .query(
                "SELECT r.code, rc.capability \
                 FROM roles r \
                 JOIN role_capabilities rc ON rc.tenant_id = r.tenant_id AND rc.role_id = r.id \
                 WHERE r.tenant_id = $1 \
                   AND r.is_system = true \
                   AND NOT r.grant_all \
                   AND r.code = ANY($2) \
                 ORDER BY r.code, rc.capability",
                &[&actor.tenant(), &codes],
            )
            .await?;
        let mut caps_by_code: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in rows {
            caps_by_code
                .entry(row.get::<_, String>(0))
                .or_default()
                .push(row.get::<_, String>(1));
        }
        Ok(contributed
            .into_iter()
            .filter(|role| {
                caps_by_code
                    .get(&role.code)
                    .is_some_and(|caps| self.stored_caps_all_portal(caps))
            })
            .collect())
    }

    /// Returns the role's metadata when `code` is a contributed, reconciled,
    /// non-grant-all, all-portal role in `actor.tenant()` that may be given
    /// (`assigned == true`, also checking stored `role_capabilities` are
    /// non-empty and all `Audience::Portal`) or removed (`assigned == false`).
    pub async fn portal_role(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        code: &str,
        assigned: bool,
    ) -> Result<Option<PortalRoleInfo>> {
        self.verify_actor(client, actor).await?;
        if self
            .resolve_reconciled_role_id(client, actor.tenant(), code, assigned, false)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        Ok(self.portal_role_info(code))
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
        let valid_codes: Vec<&str> = self
            .vocabulary
            .roles
            .keys()
            .copied()
            .filter(|code| self.is_all_portal_role(code))
            .collect();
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
                   AND u.kind = 'customer' \
                   AND u.deleted_at IS NULL \
                   AND i.kind = 'customer' \
                   AND i.status = 'active' \
                   AND i.deleted_at IS NULL \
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
        let (tenant, user) = (customer.scope().tenant(), customer.scope().user());
        let role = self
            .resolve_reconciled_role_id(tx.sql(), tenant, code, true, true)
            .await?
            .ok_or(Error::Invalid)?;
        let role_name: String = tx
            .sql()
            .query_one(
                "SELECT name FROM roles WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &role],
            )
            .await?
            .get(0);
        tx.mutate(move |sql| {
            Box::pin(async move {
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
                        old: json!({"user_id": user, "role_name": role_name, "assigned": added == 0}),
                        new: json!({"user_id": user, "role_name": role_name, "assigned": true}),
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
                 WHERE u.tenant_id=$1 AND u.id=$2 \
                   AND u.kind='customer' AND u.deleted_at IS NULL \
                   AND i.kind='customer' AND i.status='active' AND i.deleted_at IS NULL \
                 FOR UPDATE OF u",
                &[&tenant, &user],
            )
            .await?
            .is_some();
        if !is_customer {
            return Err(Error::NotFound);
        }
        let role_id = self
            .resolve_reconciled_role_id(tx.sql(), tenant, code, assigned, true)
            .await?
            .ok_or(Error::Invalid)?;
        // Re-verify the staff actor after blocking locks so revocation during lock wait fails closed.
        self.verify_actor(tx.sql(), actor).await?;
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
        let role_name: String = tx
            .sql()
            .query_one(
                "SELECT name FROM roles WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &role_id],
            )
            .await?
            .get(0);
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
                        old: json!({"user_id": user, "role_name": role_name, "code": code_owned, "assigned": had}),
                        new: json!({"user_id": user, "role_name": role_name, "code": code_owned, "assigned": assigned}),
                    }],
                ))
            })
        })
        .await
    }
}
