//! Installation-owner recovery for a lost second factor. Customer tenant
//! administrators have no operation or page control over the shared factor.
use super::recovery::{security_address, send_after_commit, Emails};
use super::SETTINGS_PATH;
use crate::{reset::normalize_email, UserService};
use bilibi_database::Db;
use bilibi_database::{Context, Error, MutationTransaction};
use bilibi_notifications::{Notice, OwnEmail};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> Result<(), bilibi_module_registry::RegistryError> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "core/user two-factor reset bound twice".into(),
        )
    })
}
/// What `bilibi-web two-factor-reset` did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TwoFactorEmailReset {
    /// The authenticator was on and is now off. The account was signed out.
    Reset,
    /// The account has no confirmed authenticator. Nothing was written.
    AlreadyOff,
}
#[derive(Debug, thiserror::Error)]
pub enum TwoFactorEmailError {
    #[error("No staff account uses that email.")]
    NotFound,
    #[error("More than one account uses that email.")]
    Ambiguous,
    #[error("That email address is not valid.")]
    Invalid,
    #[error(transparent)]
    Other(#[from] Error),
}

pub(super) struct Account {
    pub(super) id: i64,
    pub(super) tenant: i64,
    pub(super) name: String,
    pub(super) active: bool,
}

const TARGET_SQL: &str =
    "SELECT DISTINCT ON (i.id) u.id,u.tenant_id,u.name,u.status='active' FROM users u JOIN user_identities i ON i.id=u.identity_id JOIN tenants t ON t.id=u.tenant_id LEFT JOIN platform_operator o ON o.singleton AND o.tenant_id=u.tenant_id WHERE u.kind='staff' AND i.deleted_at IS NULL";

fn account_from(row: &tokio_postgres::Row) -> Account {
    Account {
        id: row.get(0),
        tenant: row.get(1),
        name: row.get(2),
        active: row.get(3),
    }
}

/// Tells the person their 2FA was reset: on the bell while the account is
/// active, and by email whatever its standing.
pub(super) async fn tell_reset(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    account: &Account,
    body: &str,
    kind: &'static str,
) -> Result<(), Error> {
    let (tenant, user) = (account.tenant, account.id);
    let email = OwnEmail { kind, record: user };
    if account.active {
        let notice = Notice::new(crate::wording::TWO_FACTOR_SUBJECT)
            .kind("two_factor_reset")
            .email(email.kind, email.record)
            .body(body)
            .url(SETTINGS_PATH);
        notice.validate()?;
        service
            .notifications
            .record_in_tenant(tx, tenant, &[user], &notice)
            .await?;
    } else {
        service
            .notifications
            .queue_alerts(tx, tenant, &[], &[user], Some(email))
            .await?;
    }
    if !service.notifications.delivers(tx, tenant).await? {
        if let Some((name, address)) = security_address(tx.sql(), tenant, user).await? {
            let letter = Emails::of(service).reset(kind)?;
            send_after_commit(service, tx, tenant, (&name, &address), letter);
        }
    }
    Ok(())
}

pub(crate) async fn lock_reset_target(
    tx: &MutationTransaction<'_>,
    tenant: i64,
    user: i64,
) -> Result<(), Error> {
    if tx.context().tenant != tenant {
        return Err(Error::Forbidden);
    }
    // Serialize resets and membership removal through the owning account row.
    // `NO KEY` lets a sign-in that already holds the identity row pass its
    // foreign key check on this one; `FOR UPDATE` would block that check while
    // this waits for the identity, a deadlock.
    tx.sql()
        .query_opt(
            "SELECT id FROM users WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR NO KEY UPDATE",
            &[&tenant, &user],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let identity = crate::sign_in_identity::id(tx.sql(), tenant, user).await?;
    tx.sql()
        .query_one(
            "SELECT id FROM user_identities WHERE id=$1 FOR UPDATE",
            &[&identity],
        )
        .await?;
    Ok(())
}

/// Deletes the confirmed authenticator, ends every session of the portable
/// identity across its memberships and records who did it. Returns the ended
/// session ids for announce after commit. Session ids are not written into
/// the audit payload.
pub(super) async fn clear_confirmed(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    account: &Account,
    by: Value,
    actor: Option<i64>,
) -> Result<(Vec<(i64, String)>, usize), Error> {
    let identity = crate::sign_in_identity::id(tx.sql(), account.tenant, account.id).await?;
    if !service.step_up.account_enrolled(tx, account.id).await? {
        return Err(Error::Conflict);
    }
    service
        .step_up
        .lifecycle(tx, account.id, bilibi_step_up::Lifecycle::Reset)
        .await?;
    // The account is named by its ID only: a name or email here would outlive
    // the account's erasure.
    let mut after = json!({"status":"off","user_id":account.id,"signed_out":true});
    if let (Some(after), Some(by)) = (after.as_object_mut(), by.as_object()) {
        after.extend(by.clone());
    }
    tx.record(bilibi_database::Change {
        kind: "user_two_factor_reset".into(),
        id: account.id,
        old: json!({"status":"enabled", "user_id":account.id}),
        new: after,
    })
    .await?;
    let closed = super::recovery::close_requests(tx, identity, actor).await?;
    let ended =
        crate::sign_in_identity::end_everywhere(&service.sessions, tx, identity, account.id, None)
            .await?;
    Ok((ended, closed))
}

pub(super) fn wake(service: &UserService, tenant: i64, user: i64, sessions: Vec<(i64, String)>) {
    service.notifications.changed(tenant, &[user]);
    service.sessions.announce(sessions);
}

impl UserService {
    /// Turns off the confirmed authenticator for the one non-deleted staff identity
    /// with this sign-in email, or with this verified company address while it
    /// belongs to one tenant. Already off is success and writes nothing. The audit
    /// actor is the system principal `two-factor-reset`.
    pub async fn reset_two_factor_by_email(
        &self,
        db: &mut Db,
        email: &str,
    ) -> Result<TwoFactorEmailReset, TwoFactorEmailError> {
        let email = normalize_email(email).map_err(|_| TwoFactorEmailError::Invalid)?;
        let client = db.get().await.map_err(Error::from)?;
        let rows = client
            .query(
                &format!("{TARGET_SQL} AND (lower(i.email)=$1 OR EXISTS(SELECT 1 FROM user_company_sign_ins c WHERE c.user_id=u.id AND c.recovery_email=$1 AND lower(u.work_email)=$1)) AND u.deleted_at IS NULL ORDER BY i.id,(t.deleted_at IS NULL AND t.status='active' AND u.status='active') DESC,(o.tenant_id IS NOT NULL) DESC,(u.tenant_id=i.last_tenant_id) DESC,u.tenant_id"),
                &[&email],
            )
            .await
            .map_err(Error::from)?;
        let account = match rows.as_slice() {
            [] => return Err(TwoFactorEmailError::NotFound),
            [row] => account_from(row),
            _ => return Err(TwoFactorEmailError::Ambiguous),
        };
        db.release();
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(account.tenant, "two-factor-reset", "user.two_factor.reset"),
            )
            .await?;
        lock_reset_target(&tx, account.tenant, account.id).await?;
        let ended = match clear_confirmed(
            self,
            &mut tx,
            &account,
            json!({"reset_by":"system", "reset_by_name":"two-factor-reset"}),
            None,
        )
        .await
        {
            Ok((ended, _)) => ended,
            Err(Error::Conflict) => {
                tx.rollback().await?;
                return Ok(TwoFactorEmailReset::AlreadyOff);
            }
            Err(error) => return Err(error.into()),
        };
        tell_reset(
            self,
            &mut tx,
            &account,
            crate::wording::TWO_FACTOR_SYSTEM_BODY,
            super::recovery::RESET_BY_SERVER_ADMIN_EMAIL,
        )
        .await?;
        let (tenant, user) = (account.tenant, account.id);
        // Live pages subscribe to the service bound at boot, which is this one.
        let service = USERS.get().cloned().ok_or(Error::Internal)?;
        tx.after_commit(move || wake(&service, tenant, user, ended));
        tx.commit().await?;
        Ok(TwoFactorEmailReset::Reset)
    }
}
