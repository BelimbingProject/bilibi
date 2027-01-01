//! Accounts belong to a tenant; only an explicit desk connects a staff account
//! to the requested workplace. The caller authorizes its own operation first.
use crate::UserService;
use bilibi_company::require_live;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_security::Scope;
use std::{collections::HashMap, time::SystemTime};
use tokio_postgres::{GenericClient, Row};

/// One staff account with a desk in a company. The credential is not selected,
/// so it cannot leave this module.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompanyAccount {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub email_verified_at: Option<SystemTime>,
    pub person: Option<PersonId>,
    pub organisation: OrganisationId,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}
impl CompanyAccount {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: row.get(0),
            name: row.get(1),
            email: row.get(2),
            email_verified_at: row.get(3),
            person: row
                .get::<_, Option<i64>>(4)
                .map(PersonId::new)
                .transpose()
                .map_err(|_| Error::Internal)?,
            organisation: OrganisationId::new(row.get(5)).map_err(|_| Error::Internal)?,
            created_at: row.get(6),
            updated_at: row.get(7),
        })
    }
}

const SELECT: &str = "SELECT u.id,u.name,COALESCE(u.work_email,i.email),CASE WHEN u.work_email IS NULL THEN i.email_verified_at WHEN lower(u.work_email)=u.recovery_email THEN u.recovery_verified_at END,u.person_id,d.company_id,u.created_at,u.updated_at FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.status='active' AND i.deleted_at IS NULL JOIN user_desks d ON d.tenant_id=u.tenant_id AND d.user_id=u.id JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL AND c.status <> 'archived' WHERE u.tenant_id=$1 AND d.company_id=$2 AND u.kind='staff' AND u.deleted_at IS NULL AND u.status='active' AND NOT EXISTS(SELECT 1 FROM user_scim_users s WHERE s.tenant_id=u.tenant_id AND s.user_id=u.id AND NOT s.active) AND (u.person_id IS NULL OR EXISTS(SELECT 1 FROM persons p WHERE p.tenant_id=u.tenant_id AND p.id=u.person_id AND p.retired_at IS NULL AND p.system_key IS NULL))";

/// The same standing as `SELECT`, by All desks instead of a desk row.
const ALL_DESKS: &str = "SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.status='active' AND i.deleted_at IS NULL WHERE u.tenant_id=$1 AND u.id=$2 AND u.all_desks AND u.kind='staff' AND u.deleted_at IS NULL AND u.status='active' AND NOT EXISTS(SELECT 1 FROM user_scim_users s WHERE s.tenant_id=u.tenant_id AND s.user_id=u.id AND NOT s.active) AND (u.person_id IS NULL OR EXISTS(SELECT 1 FROM persons p WHERE p.tenant_id=u.tenant_id AND p.id=u.person_id AND p.retired_at IS NULL AND p.system_key IS NULL))";

/// The staff accounts with desks in one live company of the scope's tenant, by
/// id. A missing, deleted or other-tenant company is `NotFound`.
async fn list(
    client: &impl GenericClient,
    scope: &Scope,
    company: i64,
) -> Result<Vec<CompanyAccount>> {
    require_live(client, scope, company).await?;
    client
        .query(
            &format!("{SELECT} ORDER BY u.id"),
            &[&scope.tenant(), &company],
        )
        .await?
        .iter()
        .map(CompanyAccount::from_row)
        .collect()
}

/// One account with a desk in that company. An account that is missing,
/// assigned elsewhere, in another tenant or no longer proven is `NotFound`,
/// never a hint that it exists elsewhere.
async fn get(
    client: &dyn bilibi_tenancy::ProofClient,
    scope: &Scope,
    company: i64,
    user: i64,
) -> Result<CompanyAccount> {
    client
        .query_opt(
            &format!("{SELECT} AND u.id=$3"),
            &[&scope.tenant(), &company, &user],
        )
        .await?
        .as_ref()
        .map(CompanyAccount::from_row)
        .transpose()?
        .ok_or(Error::NotFound)
}

impl UserService {
    /// Display labels for account IDs already referenced by records of `company`.
    /// The caller authorizes the company and records. Only explicit desks prove
    /// an account belongs to the company; erased and unproven accounts are
    /// omitted. These labels are never evidence of eligibility or recipients.
    pub async fn company_account_labels_on(
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        company: i64,
        users: &[i64],
    ) -> Result<HashMap<i64, String>> {
        let rows = client
            .query(
                "SELECT u.id,u.name,u.deleted_at IS NOT NULL FROM users u \
                 JOIN user_desks d ON d.tenant_id=u.tenant_id AND d.user_id=u.id \
                 WHERE u.tenant_id=$1 AND d.company_id=$2 AND u.id=ANY($3) \
                 AND u.kind='staff' AND u.anonymised_at IS NULL \
                 AND (u.person_id IS NULL OR EXISTS(SELECT 1 FROM persons p \
                     WHERE p.tenant_id=u.tenant_id AND p.id=u.person_id AND p.erased_at IS NULL))",
                &[&scope.tenant(), &company, &users],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| {
                let name: String = row.get(1);
                let removed: bool = row.get(2);
                let label = if removed {
                    format!("{name} (no longer active)")
                } else {
                    name
                };
                (row.get(0), label)
            })
            .collect())
    }

    /// Display labels for references in an authorized company's records.
    pub async fn company_account_labels(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        users: &[i64],
    ) -> Result<HashMap<i64, String>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        Self::company_account_labels_on(&**client, &scope, company, users).await
    }

    /// Same-connection staff picker for a caller that owns authorization.
    pub async fn list_company_accounts_on(
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: i64,
    ) -> Result<Vec<CompanyAccount>> {
        list(client, scope, company).await
    }
    /// Same-connection account lookup for a caller that owns authorization.
    pub async fn company_account_on(
        client: &dyn bilibi_tenancy::ProofClient,
        scope: &Scope,
        company: i64,
        user: i64,
    ) -> Result<CompanyAccount> {
        get(client, scope, company, user).await
    }
    /// Whether a task in `company` may be assigned to `user`, for a caller
    /// that owns authorization: an active staff account that works there by an
    /// explicit desk, or by All desks when it is an operating company.
    /// Anything else is `NotFound`, as in [`Self::company_account_on`].
    pub async fn assignable_in_company_on(
        client: &dyn bilibi_tenancy::ProofClient,
        scope: &Scope,
        company: i64,
        user: i64,
    ) -> Result<()> {
        match get(client, scope, company, user).await {
            Ok(_) => return Ok(()),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
        let all_desks = client
            .query_opt(ALL_DESKS, &[&scope.tenant(), &user])
            .await?
            .is_some();
        if all_desks
            && bilibi_company::operating_companies(client, scope)
                .await?
                .iter()
                .any(|at| at.id.get() == company && !at.archived)
        {
            return Ok(());
        }
        Err(Error::NotFound)
    }
    pub async fn list_company_accounts(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
    ) -> Result<Vec<CompanyAccount>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        Self::list_company_accounts_on(&**client, &scope, company).await
    }
    pub async fn company_account(
        &self,
        db: &Db,
        scope: &Scope,
        company: i64,
        user: i64,
    ) -> Result<CompanyAccount> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        Self::company_account_on(&**client, &scope, company, user).await
    }
}
