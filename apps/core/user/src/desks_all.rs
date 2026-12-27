use crate::desks::staff_account;
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Owner checks for granting or revoking an account's explicit all-desks grant:
/// requires `admin.user.desk.manage` and tenant-wide company reach
/// (`admin.company.tenant-wide.manage`) and a remaining operating desk on revocation.
pub(crate) async fn check_all_desks(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    lock: bool,
    all_desks: bool,
) -> Result<()> {
    if scope.setup_operator().is_some() {
        return Err(Error::Forbidden);
    }
    bilibi_authz::authorize_key(client, scope, crate::DESK_MANAGE).await?;
    if scope.principal().is_none() {
        bilibi_authz::authorize_key(client, scope, bilibi_company::TENANT_WIDE).await?;
    }
    staff_account(client, scope, user_id, lock).await?;
    let current = all_desks_enabled(client, scope, user_id).await?;
    if all_desks && current {
        return Err(Error::Refused(
            "This person already has access to all desks.".into(),
        ));
    }
    if !all_desks && !current {
        return Err(Error::Refused(
            "This person does not have access to all desks.".into(),
        ));
    }
    if !all_desks {
        let has_explicit = has_operating_desk(client, scope, user_id, None).await?;
        if !has_explicit {
            return Err(Error::Refused(
                "Assign at least one desk before turning off All desks.".into(),
            ));
        }
        // Losing access ends the account's other sessions, and this one
        // depends on it.
        if viewed_through(scope, user_id) {
            let (lost_operating, lost_companies) =
                all_desks_revocation_impact(client, scope, user_id).await?;
            if lost_operating || !lost_companies.is_empty() {
                return Err(Error::Refused(
                    "Stop viewing as someone else before turning off All desks for this account."
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

/// Whether `scope` is an operator viewing as someone, and `user_id` is either
/// of the two accounts that session needs.
pub(crate) fn viewed_through(scope: &Scope, user_id: i64) -> bool {
    scope
        .impersonator()
        .is_some_and(|operator| operator.user() == user_id || scope.user() == user_id)
}

pub(crate) async fn all_desks_enabled(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT all_desks FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff' AND deleted_at IS NULL",
            &[&scope.tenant(), &user_id],
        )
        .await?
        .get(0))
}

pub(crate) async fn has_operating_desk(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    excluding: Option<i64>,
) -> Result<bool> {
    let rows = client
        .query(
            "SELECT company_id FROM user_desks WHERE tenant_id=$1 AND user_id=$2 AND company_id IS DISTINCT FROM $3::bigint",
            &[&scope.tenant(), &user_id, &excluding],
        )
        .await?;
    for row in rows {
        if bilibi_company::operating_standing(client, scope, row.get(0)).await?
            == bilibi_company::OperatingStanding::Operating
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn all_desks_revocation_impact(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<(bool, Vec<i64>)> {
    let tenant = scope.tenant();
    let lost_companies: Vec<i64> = client
        .query(
            "SELECT DISTINCT p.company_id FROM user_identity_providers p \
             WHERE p.tenant_id=$1 AND p.id IN ( \
                 SELECT provider_id FROM user_external_identities WHERE tenant_id=$1 AND user_id=$2 \
                 UNION \
                 SELECT provider_id FROM user_scim_users WHERE tenant_id=$1 AND user_id=$2 \
             ) \
               AND NOT EXISTS(SELECT 1 FROM user_desks d WHERE d.tenant_id=p.tenant_id AND d.user_id=$2 AND d.company_id=p.company_id) \
             ORDER BY p.company_id",
            &[&tenant, &user_id],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let operating: Vec<_> = bilibi_company::operating_companies(client, scope)
        .await?
        .into_iter()
        .filter(|company| !company.archived)
        .map(|company| company.id.get())
        .collect();
    let lost_operating: bool = client
        .query_one(
            "SELECT EXISTS( \
                 SELECT unnest($3::bigint[]) \
                 EXCEPT SELECT company_id FROM user_desks WHERE tenant_id=$1 AND user_id=$2 \
             )",
            &[&tenant, &user_id, &operating],
        )
        .await?
        .get(0);
    Ok((lost_operating, lost_companies))
}

impl crate::UserService {
    /// Shared all-desks write used by the reviewed operation (`core.user.desk.all.set`).
    pub(crate) async fn set_all_desks_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user_id: i64,
        all_desks: bool,
    ) -> Result<Value> {
        let live = self.authentication.reprove(tx.sql(), scope).await?;
        check_all_desks(tx.sql(), &live, user_id, true, all_desks).await?;
        let tenant = live.tenant();
        if all_desks && (live.user() == user_id || viewed_through(&live, user_id)) {
            if let Some(current) = live.current_company() {
                self.sessions
                    .pin_default_company(tx.sql(), &live, current.get())
                    .await?;
            }
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                if all_desks {
                    sql.execute(
                        "UPDATE users SET all_desks=true,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND kind='staff'",
                        &[&tenant, &user_id],
                    )
                    .await?;
                } else {
                    sql.execute(
                        "UPDATE users SET all_desks=false, \
                         last_desk_id=CASE WHEN last_desk_id IS NOT NULL AND EXISTS(SELECT 1 FROM user_desks d WHERE d.tenant_id=users.tenant_id AND d.user_id=users.id AND d.company_id=users.last_desk_id) THEN last_desk_id ELSE NULL END, \
                         version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND kind='staff'",
                        &[&tenant, &user_id],
                    )
                    .await?;
                }
                Ok((
                    (),
                    vec![Change {
                        kind: "user.all_desks".into(),
                        id: user_id,
                        old: json!({"user_id": user_id, "all_desks": !all_desks}),
                        new: json!({"user_id": user_id, "all_desks": all_desks}),
                    }],
                ))
            })
        })
        .await?;
        if !all_desks {
            let (lost_operating, lost_companies) =
                all_desks_revocation_impact(tx.sql(), &live, user_id).await?;
            for &company_id in &lost_companies {
                let company = OrganisationId::new(company_id).map_err(|_| Error::Internal)?;
                self.sso_grants
                    .revoke_company_identity_roles_in(tx, &live, company, &[user_id])
                    .await?;
            }
            if lost_operating || !lost_companies.is_empty() {
                let ended = if user_id == live.user() && live.principal().is_none() {
                    self.sessions.revoke_others(tx, &live).await?
                } else {
                    self.sessions.revoke(tx, user_id, None).await?
                };
                let sessions = self.sessions.clone();
                tx.after_commit(move || sessions.announce(ended));
            }
        }
        Ok(json!({"user_id": user_id, "all_desks": all_desks}))
    }

    pub async fn set_all_desks(
        &self,
        db: &mut Db,
        scope: &Scope,
        user_id: i64,
        all_desks: bool,
    ) -> Result<Value> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("user.desk.all.set"))
            .await?;
        let tenant = scope.tenant();
        let mut accounts = vec![(tenant, user_id)];
        if scope.principal().is_none() {
            accounts.push((tenant, scope.user()));
        }
        self.sessions
            .lock_plan_credentials(tx.sql(), &accounts, None)
            .await?;
        let result = self
            .set_all_desks_in(&mut tx, scope, user_id, all_desks)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
}
