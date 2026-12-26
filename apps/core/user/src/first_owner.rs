//! The first owner of another tenant, chosen by an installation operator on
//! the Tenants page or through an agent, by email address: the operator's own
//! sign-in email makes that sign-in one more membership of the same portable
//! identity (ADR 21); any other address gets an owner invitation as the server
//! command sends it. Either is possible only
//! while the tenant has no account at all, and it is one audited part of the
//! operator's own transaction (the tenant create, or the owner choice for an
//! existing empty tenant).
//!
//! An operator's own membership is seated (Person, affiliation and a desk in
//! the primary company) at its first entry, on a transaction that belongs to
//! that membership: the operator's transaction of the other tenant cannot
//! write that tenant's Person. The operator may also seat it earlier from the
//! tenant's setup, with `core.user.desk.set` (`desks::check_setup_owner`).
use crate::{
    accounts::{email_taken, field_error, validate_email, FieldError},
    memberships::{digest, token},
    tenant_owner::{owner_message, tenant_owner_lock, OwnerGrant, DEDICATED_OWNER_SIGN_IN},
    UserService,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::json;
use tokio_postgres::GenericClient;

const SELF_ADDED: &str = "user.tenant_owner.self_added";
const INVITED: &str = "user.tenant_owner.invited";
/// Why an owner choice was refused, on the input field it is about.
pub const HAS_MEMBERS: &str =
    "cannot be set: this tenant already has accounts. Invite its owner from the tenant's setup page.";

/// The address that becomes the first owner of a tenant: the operator's own
/// sign-in email makes that sign-in an owner member; any other address is
/// invited as a new sign-in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnerChoice {
    email: String,
}

impl OwnerChoice {
    /// Whether this choice names `email`.
    pub(crate) fn is(&self, email: &str) -> bool {
        self.email.eq_ignore_ascii_case(email)
    }

    /// Reads `owner_email` from an operation input. Absent or blank is the
    /// default: nobody gets access.
    pub fn from_input(
        input: &serde_json::Value,
    ) -> std::result::Result<Option<Self>, Vec<FieldError>> {
        match input
            .get("owner_email")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|email| !email.is_empty())
        {
            None => Ok(None),
            Some(email) => validate_email(email)
                .map(|email| Some(Self { email }))
                .map_err(|error| vec![field_error("owner_email", error.message)]),
        }
    }
}

/// What a reviewed owner choice will do, for the review card.
#[derive(Clone, Debug)]
pub struct OwnerReview {
    pub kind: &'static str,
    pub name: String,
    pub email: String,
}

impl OwnerReview {
    pub fn to_json(&self) -> serde_json::Value {
        json!({"kind":self.kind,"name":self.name,"email":self.email})
    }
}

/// The owner account a commit prepared.
#[derive(Clone, Debug)]
pub struct PreparedOwner {
    pub user: i64,
    pub kind: &'static str,
    pub email: String,
    /// The tenant's company their first desk is in.
    pub company: i64,
}

impl PreparedOwner {
    /// `desk` says where the owner's first desk is and when they get it: the
    /// commit that names an owner never seats them.
    pub fn to_json(&self) -> serde_json::Value {
        let (status, when) = if self.kind == "own_sign_in" {
            ("active", "when they first open the tenant, or earlier with core.user.desk.set for this company_id and user_id, under this tenant_id")
        } else {
            ("invited", "when they accept the invitation")
        };
        json!({"user_id":self.user,"kind":self.kind,"email":self.email,"status":status,
            "desk":{"company_id":self.company,"assigned":false,"given":when}})
    }
}

/// Why an owner choice did not happen. `Field` is worded for the input it
/// names; `Access` is a denial or a fault.
#[derive(Debug, thiserror::Error)]
pub enum FirstOwnerError {
    #[error("Invalid owner fields")]
    Field(Vec<FieldError>),
    #[error(transparent)]
    Access(#[from] Error),
}

impl From<tokio_postgres::Error> for FirstOwnerError {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}

fn refused(field: &'static str, message: &str) -> FirstOwnerError {
    FirstOwnerError::Field(vec![field_error(field, message)])
}

/// The operator's own live staff membership and its identity: id, name, email.
pub(crate) async fn own_sign_in(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    lock: bool,
) -> Result<(i64, String, String)> {
    let row = sql
        .query_opt(
            &format!(
                "SELECT i.id,u.name,COALESCE(u.work_email,i.email) FROM users u JOIN user_identities i ON i.id=u.identity_id
                 WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL
                   AND i.kind='staff' AND i.status='active' AND i.deleted_at IS NULL{}",
                if lock { " FOR SHARE OF u,i" } else { "" }
            ),
            &[&scope.tenant(), &scope.user()],
        )
        .await?
        .ok_or(Error::Unauthorized)?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

/// Whether `tenant` has an account of any kind, or a prepared owner.
async fn has_accounts(sql: &(impl GenericClient + Sync), tenant: i64) -> Result<bool> {
    Ok(sql
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM users WHERE tenant_id=$1 AND deleted_at IS NULL)
                 OR EXISTS(SELECT 1 FROM user_tenant_owner_bootstraps WHERE tenant_id=$1)",
            &[&tenant],
        )
        .await?
        .get(0))
}

impl UserService {
    /// Which of `tenants` have no account at all, so an operator may still
    /// choose their first owner. Display only: the commit checks again.
    pub async fn tenants_without_accounts(
        &self,
        sql: &(impl GenericClient + Sync),
        tenants: &[i64],
    ) -> Result<Vec<i64>> {
        Ok(sql
            .query(
                "SELECT t.id FROM unnest($1::bigint[]) AS t(id)
                 WHERE NOT EXISTS(SELECT 1 FROM users u WHERE u.tenant_id=t.id AND u.deleted_at IS NULL)
                   AND NOT EXISTS(SELECT 1 FROM user_tenant_owner_bootstraps b WHERE b.tenant_id=t.id)
                 ORDER BY t.id",
                &[&tenants],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }

    /// What `choice` would do for `tenant` (`None`: the tenant this request
    /// is about to create), with nothing written.
    pub async fn review_first_owner(
        &self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
        tenant: Option<i64>,
        choice: &OwnerChoice,
    ) -> std::result::Result<OwnerReview, FirstOwnerError> {
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden.into());
        }
        if let Some(tenant) = tenant {
            if tenant == scope.tenant() {
                return Err(refused("tenant_id", "is your own tenant"));
            }
            if has_accounts(sql, tenant).await? {
                return Err(refused("owner", HAS_MEMBERS));
            }
        }
        let (_, name, own) = own_sign_in(sql, scope, false).await?;
        if own.eq_ignore_ascii_case(&choice.email) {
            return Ok(OwnerReview {
                kind: "own_sign_in",
                name,
                email: own,
            });
        }
        if email_taken(sql, &choice.email, None).await? {
            return Err(refused("owner_email", DEDICATED_OWNER_SIGN_IN));
        }
        Ok(OwnerReview {
            kind: "invitation",
            name: choice
                .email
                .split_once('@')
                .map_or("", |(local, _)| local)
                .into(),
            email: choice.email.clone(),
        })
    }

    /// Makes `choice` the first owner of `tenant`, seated in `company`, on
    /// the operator's own transaction. `tenant` must have no account; the
    /// owner role is given by Authz's operator grant, which checks operator
    /// standing and the tenant-create capability again. An invitation is
    /// emailed after the commit; a failed delivery is logged and reissued with
    /// the server command, as for member invitations.
    pub async fn prepare_first_owner_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        (tenant, company): (i64, i64),
        choice: &OwnerChoice,
    ) -> std::result::Result<PreparedOwner, FirstOwnerError> {
        if scope.impersonator().is_some() || tenant == scope.tenant() {
            return Err(Error::Forbidden.into());
        }
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&tenant_owner_lock(tenant)],
            )
            .await?;
        let tenant_name: String = tx
            .sql()
            .query_opt(
                "SELECT t.name FROM tenants t JOIN companies c ON c.tenant_id=t.id AND c.id=$2 AND c.deleted_at IS NULL
                 WHERE t.id=$1 AND t.status='active' AND t.deleted_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM platform_operator o WHERE o.tenant_id=t.id)
                 FOR SHARE OF t,c",
                &[&tenant, &company],
            )
            .await?
            .ok_or(Error::NotFound)?
            .get(0);
        if has_accounts(tx.sql(), tenant).await? {
            return Err(refused("owner", HAS_MEMBERS));
        }
        let (_, _, own) = own_sign_in(tx.sql(), scope, true).await?;
        if own.eq_ignore_ascii_case(&choice.email) {
            self.add_self_owner_in(tx, scope, tenant, company).await
        } else {
            self.invite_first_owner_in(tx, scope, (tenant, company), &tenant_name, &choice.email)
                .await
        }
    }

    async fn add_self_owner_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        tenant: i64,
        company: i64,
    ) -> std::result::Result<PreparedOwner, FirstOwnerError> {
        let (identity, name, email) = own_sign_in(tx.sql(), scope, true).await?;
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
                    Ok((
                        user,
                        vec![Change {
                            kind: "user".into(),
                            id: user,
                            old: json!(null),
                            new: json!({"tenant_id": tenant, "name": user_name, "status": "active", "identity_id": identity, "work_email": work_email, "source": "operator_own_sign_in"}),
                        }],
                    ))
                })
            })
            .await?;
        let role = self
            .grant_owner_in(tx, OwnerGrant::Operator(scope), tenant, user)
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "INSERT INTO user_tenant_owner_bootstraps(tenant_id,user_id,company_id,invitation_id) VALUES($1,$2,$3,NULL)",
                    &[&tenant, &user, &company],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "user.tenant_owner_bootstrap".into(),
                        id: tenant,
                        old: json!(null),
                        new: json!({"user_id": user, "company_id": company, "role_id": role, "status": "active", "source": "operator_own_sign_in"}),
                    }],
                ))
            })
        })
        .await?;
        record_action(
            tx.sql(),
            &Attribution::from_scope(scope),
            None,
            SELF_ADDED,
            json!({
                "semantic": true,
                "source": "TenantOwner",
                "summary": format!("Made {name} ({email}) an owner of another tenant with their own sign-in"),
                "subject": {"name": "tenant", "id": tenant},
                "context": {"tenant_id": tenant, "user_id": user, "role": "tenant_owner", "owner_name": name, "owner_email": email},
                "result": "succeeded"
            }),
            true,
        )
        .await?;
        Ok(PreparedOwner {
            user,
            kind: "own_sign_in",
            email,
            company,
        })
    }

    async fn invite_first_owner_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        (tenant, company): (i64, i64),
        tenant_name: &str,
        email: &str,
    ) -> std::result::Result<PreparedOwner, FirstOwnerError> {
        if email_taken(tx.sql(), email, None).await? {
            return Err(refused("owner_email", DEDICATED_OWNER_SIGN_IN));
        }
        let name = email
            .split_once('@')
            .map_or("", |(local, _)| local)
            .to_owned();
        let name = bilibi_person::validate_person(&bilibi_person::PersonInput {
            name,
            kind: bilibi_person::PersonKind::Human,
            email: Some(email.to_owned()),
            phone: None,
        })
        .map_err(|errors| {
            FirstOwnerError::Field(
                errors
                    .into_iter()
                    .map(|error| field_error("owner_email", error.message))
                    .collect(),
            )
        })?
        .name;
        let days = self
            .settings
            .definitions()
            .lookup(crate::INVITATION_DAYS_KEY)?
            .setting
            .definition()
            .and_then(|definition| (definition.default)().as_i64())
            .and_then(|days| i32::try_from(days).ok())
            .filter(|days| (1..=60).contains(days))
            .ok_or(Error::Internal)?;
        // Built here, sent after the commit on a background unit: nobody
        // waits for the email, and the mailer cannot use this transaction.
        let raw_token = token()?;
        let message = owner_message(&name, email, tenant_name, &self.origin, &raw_token, days)
            .map_err(|_| refused("owner_email", "is not an address mail can be sent to"))?;
        let invitation = self
            .invite_tenant_owner_in(
                tx,
                OwnerGrant::Operator(scope),
                (tenant, company),
                name,
                email.to_owned(),
                digest(&raw_token),
                days,
            )
            .await?;
        record_action(
            tx.sql(),
            &Attribution::from_scope(scope),
            None,
            INVITED,
            json!({
                "semantic": true,
                "source": "TenantOwner",
                "summary": format!("Invited {email} to become an owner of another tenant"),
                "subject": {"name": "tenant", "id": tenant},
                "context": {"tenant_id": tenant, "user_id": invitation.user, "invitation_id": invitation.id, "role": "tenant_owner"},
                "result": "succeeded"
            }),
            true,
        )
        .await?;
        self.send_invitation_mail(tx, tenant, invitation.id, message, None);
        Ok(PreparedOwner {
            user: invitation.user,
            kind: "invitation",
            email: invitation.email,
            company,
        })
    }

    /// Seats an operator's own membership at its first entry, whether they
    /// chose themselves as the first owner or joined as staff
    /// (`join_created_tenant_in`): its Person, an affiliation with the
    /// tenant's primary company and a desk there. `tx` belongs to that membership (a sign-in, the browser tenant
    /// switch). Anything else, or a membership already seated, writes nothing
    /// and answers `false`.
    /// Call it before the entering session exists: linking the Person ends
    /// the membership's sessions (`save_links`).
    pub(crate) async fn seat_first_entry_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<bool> {
        let context = tx.context();
        if context.tenant != scope.tenant()
            || context.actor.kind != "user"
            || context.actor.id != scope.user().to_string()
            || scope.impersonator().is_some()
            || scope.actor().person().is_some()
        {
            return Ok(false);
        }
        let owner = tx
            .sql()
            .query_opt(
                "SELECT b.company_id FROM user_tenant_owner_bootstraps b
                 JOIN users u ON u.tenant_id=b.tenant_id AND u.id=b.user_id
                 JOIN companies c ON c.tenant_id=b.tenant_id AND c.id=b.company_id AND c.deleted_at IS NULL
                 WHERE b.tenant_id=$1 AND b.user_id=$2 AND b.invitation_id IS NULL
                   AND u.person_id IS NULL AND u.status='active' AND u.deleted_at IS NULL
                 FOR UPDATE OF b,u",
                &[&scope.tenant(), &scope.user()],
            )
            .await?;
        let row = match owner {
            Some(row) => Some(row),
            // Staff the tenant has since taken the Staff role from enter
            // without a desk: an administrator there decides.
            None => {
                tx.sql()
                    .query_opt(
                        "SELECT j.company_id FROM user_operator_joins j
                         JOIN users u ON u.tenant_id=j.tenant_id AND u.id=j.user_id
                         JOIN companies c ON c.tenant_id=j.tenant_id AND c.id=j.company_id AND c.deleted_at IS NULL
                         WHERE j.tenant_id=$1 AND j.user_id=$2
                           AND u.person_id IS NULL AND u.status='active' AND u.deleted_at IS NULL
                           AND EXISTS (SELECT 1 FROM authz_roles_for(j.tenant_id,j.user_id,NULL) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id
                               WHERE r.is_system AND r.code=$3 AND p.company_id IS NULL AND p.via IS NULL)
                         FOR UPDATE OF j,u",
                        &[&scope.tenant(), &scope.user(), &bilibi_authz::STAFF_ROLE],
                    )
                    .await?
            }
        };
        let Some(row) = row else {
            return Ok(false);
        };
        self.seat_owner_in(tx, scope.tenant(), scope.user(), row.get(0))
            .await?;
        Ok(true)
    }

    /// Seats the operator's own membership an AI connection works in,
    /// at its first request there: the same seating as the browser's first
    /// entry, in a transaction of its own attributed to that membership with
    /// the agent facet. `scope` is the acting scope Core User proved. Answers
    /// whether it wrote, so the caller proves the request again with the
    /// Person and desk. Call it with no other connection or transaction held.
    pub async fn seat_acting_member(&self, db: &mut Db, scope: &Scope) -> Result<bool> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("user.first_entry.seated"))
            .await?;
        if self.seat_first_entry_in(&mut tx, scope).await? {
            tx.commit().await?;
            Ok(true)
        } else {
            tx.rollback().await?;
            Ok(false)
        }
    }
}
