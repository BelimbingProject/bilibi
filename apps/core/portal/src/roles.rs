//! Staff management of extra contributed all-portal roles on one customer
//! account (`admin.portal.view` to read, `admin.portal.manage` to give or
//! remove). Base portal access (`portal_customer`) stays owned by invitation
//! redemption and portal access revoke/restore.
use crate::{
    facade::{field, Checked, PortalService},
    MANAGE, PORTAL_ROLE, VIEW,
};
use bilibi_authz::{authorize_key, grants::PortalRoleInfo};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use bilibi_user::CustomerAccount;
use std::collections::BTreeMap;
use tokio_postgres::GenericClient;

/// Outcome of previewing or committing one extra portal role change on a
/// customer account.
#[derive(Clone, Debug)]
pub struct AccountRoleChange {
    pub account: CustomerAccount,
    pub role: PortalRoleInfo,
    pub assigned: bool,
    pub roles: Vec<String>,
}

impl PortalService {
    /// Extra contributed, reconciled all-portal roles staff may assign to
    /// customer accounts in `scope.tenant()`: `VIEW`.
    pub async fn portal_roles(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<PortalRoleInfo>> {
        authorize_key(client, scope, VIEW).await?;
        Ok(self
            .grants
            .portal_roles(client, scope)
            .await?
            .into_iter()
            .filter(|role| role.code != PORTAL_ROLE)
            .collect())
    }

    /// Assigned contributed all-portal role codes for the given customer
    /// accounts of `scope.tenant()`: `VIEW`.
    pub async fn account_roles(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        users: &[i64],
    ) -> Result<BTreeMap<i64, Vec<String>>> {
        authorize_key(client, scope, VIEW).await?;
        self.grants
            .customer_portal_roles(client, scope, users)
            .await
    }

    async fn resolve_extra_role(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        code: &str,
        assigned: bool,
    ) -> Result<Checked<PortalRoleInfo>> {
        let code = code.trim();
        if code.is_empty() {
            return Ok(Err(vec![field("role", "can't be blank")]));
        }
        if code == PORTAL_ROLE {
            return Ok(Err(vec![field(
                "role",
                "portal_customer is managed through portal access, not extra roles",
            )]));
        }
        match self
            .grants
            .portal_role(client, scope, code, assigned)
            .await?
        {
            Some(role) => Ok(Ok(role)),
            None => Ok(Err(vec![field(
                "role",
                "must be a reconciled contributed extra portal role",
            )])),
        }
    }

    /// Checks giving (`assigned == true`) or removing (`assigned == false`) an
    /// extra contributed all-portal role on one customer account without
    /// writing: `MANAGE`.
    pub async fn preview_account_role(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        user: i64,
        code: &str,
        assigned: bool,
    ) -> Result<Checked<AccountRoleChange>> {
        authorize_key(client, scope, MANAGE).await?;
        let role = match self
            .resolve_extra_role(client, scope, code, assigned)
            .await?
        {
            Ok(role) => role,
            Err(errors) => return Ok(Err(errors)),
        };
        let account = bilibi_user::customer_account(client, scope, user, false)
            .await?
            .ok_or(Error::NotFound)?;
        let mut roles = self
            .grants
            .customer_portal_roles(client, scope, &[user])
            .await?
            .remove(&user)
            .unwrap_or_default();
        let has = roles.iter().any(|existing| existing == &role.code);
        if has == assigned {
            return Ok(Err(vec![field(
                "role",
                if assigned {
                    "already assigned to this customer"
                } else {
                    "is not assigned to this customer"
                },
            )]));
        }
        if assigned {
            roles.push(role.code.clone());
            roles.sort();
        } else {
            roles.retain(|existing| existing != &role.code);
        }
        Ok(Ok(AccountRoleChange {
            account,
            role,
            assigned,
            roles,
        }))
    }

    /// Gives (`assigned == true`) or removes (`assigned == false`) an extra
    /// contributed all-portal role on one customer account inside `tx`,
    /// audited as the acting staff member: `MANAGE`.
    pub async fn set_account_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        code: &str,
        assigned: bool,
    ) -> Result<Checked<AccountRoleChange>> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        let role = match self
            .resolve_extra_role(tx.sql(), scope, code, assigned)
            .await?
        {
            Ok(role) => role,
            Err(errors) => return Ok(Err(errors)),
        };
        let account = bilibi_user::customer_account(tx.sql(), scope, user, true)
            .await?
            .ok_or(Error::NotFound)?;
        // Re-check capability after the blocking customer-account lock so a
        // staff revocation that committed during lock wait fails closed.
        authorize_key(tx.sql(), scope, MANAGE).await?;
        let current = self
            .grants
            .customer_portal_roles(tx.sql(), scope, &[user])
            .await?
            .remove(&user)
            .unwrap_or_default();
        let has = current.iter().any(|existing| existing == &role.code);
        if has == assigned {
            return Ok(Err(vec![field(
                "role",
                if assigned {
                    "already assigned to this customer"
                } else {
                    "is not assigned to this customer"
                },
            )]));
        }
        match self
            .grants
            .set_customer_portal_role_in(tx, scope, user, &role.code, assigned)
            .await
        {
            Ok(_) => {}
            Err(Error::Invalid) => {
                return Ok(Err(vec![field(
                    "role",
                    "must be a reconciled contributed extra portal role",
                )]));
            }
            Err(error) => return Err(error),
        }
        let roles = self
            .grants
            .customer_portal_roles(tx.sql(), scope, &[user])
            .await?
            .remove(&user)
            .unwrap_or_default();
        Ok(Ok(AccountRoleChange {
            account,
            role,
            assigned,
            roles,
        }))
    }
}
