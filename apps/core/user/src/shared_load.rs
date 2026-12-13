//! How much of one person each tenant holds, so a person who works in several
//! tenants is never offered more than a whole person of work between them
//! (cx2027/bilibi-dom-cx#560). A staff sign-in is one installation-wide
//! identity with one membership per tenant (ADR 21); each tenant reports a
//! total share for its own membership and learns only whether the rest of the
//! person still has room, never what the other tenants hold.
use bilibi_database::{Change, Error, MutationTransaction, Result};
use serde_json::json;
use tokio_postgres::GenericClient;

/// A whole person, in the percent the callers count in.
const WHOLE: i64 = 100;

/// The identity of a live staff membership of `tenant`; `None` for an account
/// that cannot work in other tenants (a customer, or one that is gone).
pub(crate) async fn staff_identity(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
) -> Result<Option<i64>> {
    Ok(sql
        .query_opt(
            "SELECT i.id FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.kind='staff' AND i.deleted_at IS NULL WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL",
            &[&tenant, &user],
        )
        .await?
        .map(|row| row.get(0)))
}

/// Whether `user` has a live membership in another tenant: the person works
/// in more than one tenant. A caller that coordinates one person across
/// tenants asks this before it applies its cross-tenant rules, so an account
/// with a single membership is never limited by them.
pub async fn works_elsewhere(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
) -> Result<bool> {
    let Some(identity) = staff_identity(sql, tenant, user).await? else {
        return Ok(false);
    };
    Ok(sql
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM users u WHERE u.identity_id=$1 AND u.tenant_id<>$2 AND u.deleted_at IS NULL)",
            &[&identity, &tenant],
        )
        .await?
        .get(0))
}

/// The share the person's live memberships in other tenants hold.
async fn held_elsewhere(
    sql: &(impl GenericClient + Sync),
    identity: i64,
    tenant: i64,
) -> Result<i64> {
    Ok(sql
        .query_one(
            "SELECT COALESCE(sum(l.percent),0)::bigint FROM user_shared_load l JOIN users u ON u.tenant_id=l.tenant_id AND u.id=l.user_id AND u.deleted_at IS NULL WHERE l.identity_id=$1 AND l.tenant_id<>$2",
            &[&identity, &tenant],
        )
        .await?
        .get(0))
}

/// Whether `user`, who would hold `total` percent in `tenant`, still fits in a
/// whole person beside what the person's other tenants hold. Reads only;
/// `claim_shared_load` is the answer that counts. An account that works in no
/// other tenant always has room.
pub async fn has_shared_room(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
    total: i64,
) -> Result<bool> {
    if total < 0 {
        return Err(Error::Invalid);
    }
    let Some(identity) = staff_identity(sql, tenant, user).await? else {
        return Ok(true);
    };
    Ok(held_elsewhere(sql, identity, tenant).await? + total <= WHOLE)
}

/// Sets what `user` holds in the caller's tenant to `total` percent (0 clears
/// it), in the caller's transaction. Granted only when `total` fits in a whole
/// person beside what the person's other tenants hold, or when it does not
/// raise the share this tenant already reported (so shrinking or keeping work
/// is never refused). A refusal writes nothing. The tenant's own routing
/// decides what `total` is; this keeps no record of the work and grants no
/// access. A person's claims are serialised on one lock, so two tenants asking
/// at once cannot both take the last of it. This waits for that lock.
/// [`try_claim_shared_load`] does not. Only the transaction's own tenant is
/// written, and a change is audited in that tenant as `user_shared_load`
/// (the account's share, a number only); the caller has authorized the account.
pub async fn claim_shared_load(
    tx: &mut MutationTransaction<'_>,
    user: i64,
    total: i64,
) -> Result<bool> {
    set_share(tx, user, total, true).await
}

/// [`claim_shared_load`] without waiting. When another transaction already
/// holds this person's lock, answers `false` and writes nothing, the same
/// answer as a share that does not fit.
pub async fn try_claim_shared_load(
    tx: &mut MutationTransaction<'_>,
    user: i64,
    total: i64,
) -> Result<bool> {
    set_share(tx, user, total, false).await
}

/// Sets what `user` holds in the caller's tenant to `total` percent when that
/// does not raise it, without the person's lock. A raise answers `false` and
/// writes nothing; the caller then uses [`try_claim_shared_load`]. A lower or
/// an unchanged total is written in this transaction even when another
/// transaction holds the person's lock. 0 clears the row.
pub async fn keep_shared_load(
    tx: &mut MutationTransaction<'_>,
    user: i64,
    total: i64,
) -> Result<bool> {
    if total < 0 {
        return Err(Error::Invalid);
    }
    let tenant = tx.context().tenant;
    let Some(identity) = staff_identity(tx.sql(), tenant, user).await? else {
        return Ok(true);
    };
    let reported = reported_share(tx.sql(), identity, tenant).await?;
    if total > reported {
        return Ok(false);
    }
    write_share(tx, identity, tenant, user, reported, total).await?;
    Ok(true)
}

async fn set_share(
    tx: &mut MutationTransaction<'_>,
    user: i64,
    total: i64,
    wait: bool,
) -> Result<bool> {
    if total < 0 {
        return Err(Error::Invalid);
    }
    let tenant = tx.context().tenant;
    let Some(identity) = staff_identity(tx.sql(), tenant, user).await? else {
        return Ok(true);
    };
    let reported = {
        let sql = tx.sql();
        let held = if wait {
            sql.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('core/user.shared_load:' || ($1::bigint)::text, 0))",
                &[&identity],
            )
            .await?;
            true
        } else {
            sql.query_one(
                "SELECT pg_try_advisory_xact_lock(hashtextextended('core/user.shared_load:' || ($1::bigint)::text, 0))",
                &[&identity],
            )
            .await?
            .get(0)
        };
        if !held {
            return Ok(false);
        }
        let reported = reported_share(sql, identity, tenant).await?;
        if total > reported && held_elsewhere(sql, identity, tenant).await? + total > WHOLE {
            return Ok(false);
        }
        reported
    };
    write_share(tx, identity, tenant, user, reported, total).await?;
    Ok(true)
}

async fn reported_share(
    sql: &(impl GenericClient + Sync),
    identity: i64,
    tenant: i64,
) -> Result<i64> {
    Ok(sql
        .query_opt(
            "SELECT percent::bigint FROM user_shared_load WHERE identity_id=$1 AND tenant_id=$2",
            &[&identity, &tenant],
        )
        .await?
        .map_or(0, |row| row.get(0)))
}

async fn write_share(
    tx: &mut MutationTransaction<'_>,
    identity: i64,
    tenant: i64,
    user: i64,
    reported: i64,
    total: i64,
) -> Result<()> {
    let sql = tx.sql();
    if total == 0 {
        sql.execute(
            "DELETE FROM user_shared_load WHERE identity_id=$1 AND tenant_id=$2",
            &[&identity, &tenant],
        )
        .await?;
    } else {
        let stored = i32::try_from(total).map_err(|_| Error::Invalid)?;
        sql.execute(
            "INSERT INTO user_shared_load(identity_id,tenant_id,user_id,percent) VALUES($1,$2,$3,$4) ON CONFLICT(identity_id,tenant_id) DO UPDATE SET user_id=EXCLUDED.user_id,percent=EXCLUDED.percent,changed_at=now()",
            &[&identity, &tenant, &user, &stored],
        )
        .await?;
    }
    if total != reported {
        tx.record(Change {
            kind: "user_shared_load".into(),
            id: user,
            old: json!({"percent": reported}),
            new: json!({"percent": total}),
        })
        .await?;
    }
    Ok(())
}
