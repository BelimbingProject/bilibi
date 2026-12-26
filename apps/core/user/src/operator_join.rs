//! An installation operator joins the tenant they are creating as staff, so
//! they can set it up and try it while the customer's own person owns it
//! (`core.tenant.tenant.create` with `join_as_staff`, ADR 36).
//!
//! The membership is one more of the operator's portable identity (ADR 21)
//! with the built-in Staff role. Tenancy's `CreatedTenant` receipt is the
//! authority: no later request can produce one, so nobody joins a tenant that
//! already exists this way. The tenant's administrators see the account on
//! Users and remove it like any other, and both audit trails record the join.
use crate::{
    first_owner::{own_sign_in, FirstOwnerError},
    UserService,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::{CreatedTenant, Scope};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

const JOINED: &str = "user.operator.joined_as_staff";
const OWNER_IS_SELF: &str =
    "is your own sign-in, which makes you the owner. Enter the customer's address, or turn off Join as staff";

/// The operator's own sign-in that joins a new tenant, for the review card.
#[derive(Clone, Debug)]
pub struct JoinReview {
    pub name: String,
    pub email: String,
}

impl UserService {
    /// Who `join_as_staff` adds to the tenant about to be created, with
    /// nothing written. `owner` is the address that becomes its owner; the
    /// operator's own one is refused, because they would own the tenant.
    pub async fn review_operator_join(
        &self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
        owner: Option<&crate::OwnerChoice>,
    ) -> std::result::Result<JoinReview, FirstOwnerError> {
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden.into());
        }
        let (_, name, email) = own_sign_in(sql, scope, false).await?;
        if owner.is_some_and(|owner| owner.is(&email)) {
            return Err(FirstOwnerError::Field(vec![crate::accounts::field_error(
                "owner_email",
                OWNER_IS_SELF,
            )]));
        }
        Ok(JoinReview { name, email })
    }

    /// Adds the operator's own sign-in to the tenant this transaction created,
    /// with the Staff role and a desk in `company` in the same transaction.
    /// Call it after the first owner is prepared, which needs a tenant with no
    /// account.
    pub async fn join_created_tenant_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        receipt: &CreatedTenant,
        company: i64,
        owner: Option<&crate::OwnerChoice>,
    ) -> std::result::Result<Value, FirstOwnerError> {
        let tenant = receipt.verify(tx, scope).await?;
        let JoinReview { name, email } = self.review_operator_join(tx.sql(), scope, owner).await?;
        let (identity, _, _) = own_sign_in(tx.sql(), scope, true).await?;
        let user_name = name.clone();
        let (own_tenant, own_user) = (scope.tenant(), scope.user());
        let user = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO users(tenant_id,name,status,identity_id,work_email) SELECT $1,$2,'active',$3,work_email FROM users WHERE tenant_id=$4 AND id=$5 RETURNING id,work_email",
                            &[&tenant, &user_name, &identity, &own_tenant, &own_user],
                        )
                        .await?;
                    let user: i64 = row.get(0);
                    let work_email: Option<String> = row.get(1);
                    sql.execute(
                        "INSERT INTO user_operator_joins(tenant_id,user_id,company_id) VALUES($1,$2,$3)",
                        &[&tenant, &user, &company],
                    )
                    .await?;
                    Ok((
                        user,
                        vec![
                            Change {
                                kind: "user".into(),
                                id: user,
                                old: json!(null),
                                new: json!({"tenant_id": tenant, "name": user_name, "status": "active", "identity_id": identity, "work_email": work_email, "source": "operator_join"}),
                            },
                            Change {
                                kind: "user.operator_join".into(),
                                id: tenant,
                                old: json!(null),
                                new: json!({"user_id": user, "company_id": company}),
                            },
                        ],
                    ))
                })
            })
            .await?;
        let role = self
            .sso_grants
            .grant_operator_staff_in(tx, scope, receipt, user)
            .await?;
        crate::desks::ensure_desk_in(tx, tenant, user, Some(company)).await?;
        self.record_join(tx, scope, tenant, user, role, &name, &email)
            .await?;
        Ok(json!({
            "user_id": user, "name": name, "email": email, "role": bilibi_authz::STAFF_ROLE,
            "desk": {"company_id": company, "assigned": true},
        }))
    }

    /// The same action on the operator's own trail and on the new tenant's,
    /// where its auditors read who joined.
    async fn record_join(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        tenant: i64,
        user: i64,
        role: i64,
        name: &str,
        email: &str,
    ) -> Result<()> {
        let there = self
            .authentication
            .for_tenant_setup(tx.sql(), scope, tenant)
            .await?;
        for (who, summary) in [
            (
                Attribution::from_scope(scope),
                format!("{name} ({email}) joined a new tenant as staff"),
            ),
            (
                Attribution::from_scope(&there),
                format!("{name} ({email}), who created this tenant, joined it as staff"),
            ),
        ] {
            record_action(
                tx.sql(),
                &who,
                None,
                JOINED,
                json!({
                    "semantic": true,
                    "source": "OperatorJoin",
                    "summary": summary,
                    "subject": {"name": "tenant", "id": tenant},
                    "context": {"tenant_id": tenant, "user_id": user, "role": bilibi_authz::STAFF_ROLE, "role_id": role, "name": name, "email": email},
                    "result": "succeeded"
                }),
                true,
            )
            .await?;
        }
        Ok(())
    }
}
