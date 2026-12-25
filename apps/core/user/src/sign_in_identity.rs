//! Platform sign-ins, owning account credentials while
//! keeping Bilibi's tenant account as the actor. A staff identity may later
//! own several tenant memberships; a customer identity remains tenant-bound.
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::AccountKind;
use serde_json::json;
use tokio_postgres::GenericClient;

pub(crate) struct Created {
    pub identity: i64,
    pub user: i64,
    pub change: Change,
}

/// A company provider supplies contact details for its tenant. The staff
/// identity gets a separate, unverified internal address.
pub(crate) async fn provision(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    password_hash: &str,
) -> Result<Created> {
    let address = format!("{}@provisioned.invalid", uuid::Uuid::new_v4().simple());
    create(
        sql,
        tenant,
        AccountKind::Staff,
        &address,
        password_hash,
        false,
    )
    .await
}

/// Whether a live staff account of this tenant already answers to `email`.
/// Holds the address until the caller's transaction ends.
pub(crate) async fn in_tenant(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    email: &str,
) -> Result<bool> {
    sql.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended(lower($2),$1))",
        &[&tenant, &email],
    )
    .await?;
    Ok(sql
        .query_opt(
            "SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.kind='staff' AND i.deleted_at IS NULL WHERE u.tenant_id=$1 AND u.deleted_at IS NULL AND (lower(i.email)=lower($2) OR lower(u.work_email)=lower($2) OR EXISTS(SELECT 1 FROM person_affiliations a WHERE a.tenant_id=u.tenant_id AND a.person_id=u.person_id AND a.unlinked_at IS NULL AND lower(a.work_email)=lower($2)))",
            &[&tenant, &email],
        )
        .await?
        .is_some())
}

/// Reserves the account id and creates its credential identity. Staff
/// identities are installation-owned; customer identities retain a tenant.
pub(crate) async fn create(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    kind: AccountKind,
    email: &str,
    password_hash: &str,
    verified: bool,
) -> Result<Created> {
    let user: i64 = sql
        .query_one(
            "SELECT nextval(pg_get_serial_sequence('users','id'))::bigint",
            &[],
        )
        .await?
        .get(0);
    let identity: i64 = sql
        .query_one(
            "INSERT INTO user_identities(kind,tenant_id,email,password_hash,email_verified_at,last_tenant_id) VALUES($1,CASE WHEN $1='customer' THEN $2::bigint END,$3,$4,CASE WHEN $5 THEN now() END,$2) RETURNING id",
            &[&kind.as_str(), &tenant, &email, &password_hash, &verified],
        )
        .await?
        .get(0);
    Ok(Created {
        identity,
        user,
        change: Change {
            kind: "user_identity".into(),
            id: identity,
            old: json!(null),
            new: json!({
                "kind": kind.as_str(),
                "email": email,
                "password_hash": "set",
            }),
        },
    })
}

pub(crate) async fn id(sql: &(impl GenericClient + Sync), tenant: i64, user: i64) -> Result<i64> {
    sql.query_opt(
        "SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &user],
    )
    .await?
    .map(|row| row.get(0))
    .ok_or(Error::NotFound)
}

/// Ends what the sign-in's shared password let in, in every tenant: the
/// account's own sessions except the one the cookie token `keep` opens, and the sign-in's accounts in other
/// tenants with their pending sign-ins, sessions and AI Connect apps. Called in
/// the password change, reset and administrator set transactions; the caller
/// announces the returned session ids after its commit.
pub(crate) async fn end_everywhere(
    sessions: &bilibi_session::Sessions,
    tx: &mut MutationTransaction<'_>,
    identity: i64,
    user: i64,
    keep: Option<&str>,
) -> Result<Vec<(i64, String)>> {
    let tenant = tx.context().tenant;
    let elsewhere: Vec<(i64, i64)> = tx
        .sql()
        .query(
            "SELECT tenant_id,id FROM users WHERE identity_id=$1 AND deleted_at IS NULL AND NOT (tenant_id=$2 AND id=$3) ORDER BY tenant_id,id",
            &[&identity, &tenant, &user],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    if !elsewhere.is_empty() {
        let accounts = elsewhere.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = vec![Change {
                    kind: "user_identity".into(),
                    id: identity,
                    old: json!({}),
                    new: json!({"other_accounts_signed_out": accounts.len()}),
                }];
                for (tenant, user) in accounts {
                    changes.extend(crate::sign_in::revoke(sql, tenant, user).await?);
                }
                Ok(((), changes))
            })
        })
        .await?;
    }
    sessions.revoke_sign_in(tx, user, &elsewhere, keep).await
}
