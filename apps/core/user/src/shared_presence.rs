//! Whether one person is occupied in each tenant, so a person who works in
//! several tenants is offered no work in another while away or busy in one
//! (cx2027/bilibi-dom-cx#719). A staff sign-in is one installation-wide
//! identity with one membership per tenant (ADR 21); each tenant reports only
//! whether its own membership is occupied, and another tenant learns only yes
//! or no, never what the person is doing or where.
use super::shared_load::staff_identity;
use bilibi_database::{Change, MutationTransaction, Result};
use serde_json::json;
use std::collections::HashSet;
use tokio_postgres::GenericClient;

/// Which of `users` (accounts of `tenant`) are occupied in a live membership
/// of another tenant. One read for a page of agents. An account that works in
/// no other tenant, a customer account and a removed one are never occupied.
pub async fn occupied_among(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    users: &[i64],
) -> Result<HashSet<i64>> {
    if users.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(sql
        .query(
            "SELECT u.id FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.kind='staff' AND i.deleted_at IS NULL \
             WHERE u.tenant_id=$1 AND u.id=ANY($2) AND u.deleted_at IS NULL \
             AND EXISTS (SELECT 1 FROM user_shared_presence p JOIN users o ON o.tenant_id=p.tenant_id AND o.id=p.user_id AND o.deleted_at IS NULL WHERE p.identity_id=i.id AND p.tenant_id<>$1)",
            &[&tenant, &users.to_vec()],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Whether `user` is occupied in a live membership of another tenant. The
/// common case of [`occupied_among`], which is the read to batch.
pub async fn occupied_elsewhere(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
) -> Result<bool> {
    Ok(occupied_among(sql, tenant, &[user]).await?.contains(&user))
}

/// Sets whether `user` is occupied in the caller's tenant: a row while it is,
/// none while it is free. In the caller's transaction, audited there as
/// `user_shared_presence` (the account, a yes or no). An account that works in
/// no other tenant (a customer, or one that is gone) writes nothing; the
/// caller has authorized the account. This grants no access and keeps no
/// record of the work.
pub async fn set_shared_presence(
    tx: &mut MutationTransaction<'_>,
    user: i64,
    occupied: bool,
) -> Result<()> {
    let tenant = tx.context().tenant;
    let Some(identity) = staff_identity(tx.sql(), tenant, user).await? else {
        return Ok(());
    };
    let reported = tx
        .sql()
        .query_opt(
            "SELECT true FROM user_shared_presence WHERE identity_id=$1 AND tenant_id=$2",
            &[&identity, &tenant],
        )
        .await?
        .is_some();
    if reported == occupied {
        return Ok(());
    }
    if occupied {
        tx.sql()
            .execute(
                "INSERT INTO user_shared_presence(identity_id,tenant_id,user_id) VALUES($1,$2,$3) \
                 ON CONFLICT(identity_id,tenant_id) DO UPDATE SET user_id=EXCLUDED.user_id,changed_at=now()",
                &[&identity, &tenant, &user],
            )
            .await?;
    } else {
        tx.sql()
            .execute(
                "DELETE FROM user_shared_presence WHERE identity_id=$1 AND tenant_id=$2",
                &[&identity, &tenant],
            )
            .await?;
    }
    tx.record(Change {
        kind: "user_shared_presence".into(),
        id: user,
        old: json!({"occupied": reported}),
        new: json!({"occupied": occupied}),
    })
    .await
}
