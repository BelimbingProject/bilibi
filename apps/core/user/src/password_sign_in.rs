//! The password step of sign-in: which account an address and password name.
use crate::{
    identity::{standing, Audience, Freeze, Standing},
    password, CredentialError, UserService,
};
use bilibi_database::{Db, Error};

/// Sign-in: a staff email is unique platform-wide, so no tenant is
/// asked (a company account also answers to its recovery address); a customer names its tenant through the portal address instead.
/// The password is verified first, at the same cost for an unknown address,
/// and only then is the account's standing judged, so a frozen account is
/// named only to someone holding its credential. A locked account
/// (`sign_in`) is refused like a wrong password, even with the right one, and
/// a wrong password while locked is not counted: this is the password step,
/// before any second-factor challenge.
pub(crate) async fn password_identity(
    db: &mut Db,
    users: &UserService,
    audience: Audience,
    target_tenant: Option<i64>,
    email: &str,
    password: &str,
) -> std::result::Result<(i64, i64, String), CredentialError> {
    let Ok(email) = crate::reset::normalize_email(email) else {
        users.count_unproved_sign_in(audience, "unknown_address");
        return Err(CredentialError::Rejected);
    };
    if password.len() > password::MAX_LENGTH {
        users.count_unproved_sign_in(audience, "password_too_long");
        return Err(CredentialError::Rejected);
    }
    let client = db.get().await.map_err(Error::from)?;
    let tenant = audience.tenant();
    // The identity's own address first: a shared recovery mailbox never
    // takes its place.
    let rows = client
        .query(
            "SELECT u.id,u.tenant_id,i.password_hash,i.id FROM (SELECT id,true AS own FROM user_identities WHERE lower(email)=$1 AND deleted_at IS NULL AND kind=$2 AND ($3::bigint IS NULL OR tenant_id=$3) UNION ALL SELECT identity_id,false FROM user_company_sign_ins WHERE recovery_email=$1) m JOIN user_identities i ON i.id=m.id LEFT JOIN user_company_sign_ins c ON c.identity_id=i.id JOIN users u ON u.identity_id=i.id JOIN tenants t ON t.id=u.tenant_id LEFT JOIN platform_operator o ON o.singleton AND o.tenant_id=u.tenant_id WHERE (i.email NOT LIKE '%.invalid' OR c.identity_id IS NOT NULL) AND i.deleted_at IS NULL AND i.status='active' AND u.deleted_at IS NULL AND u.status='active' AND t.deleted_at IS NULL AND t.status='active' AND i.kind=$2 AND u.kind=$2 AND ($3::bigint IS NULL OR i.tenant_id=$3) AND ($4::bigint IS NULL OR u.tenant_id=$4) ORDER BY m.own DESC,i.id,(u.tenant_id=i.last_tenant_id) DESC,(o.tenant_id IS NOT NULL) DESC,u.tenant_id",
            &[&email, &audience.kind().as_str(), &tenant, &target_tenant],
        )
        .await
        .map_err(Error::from)?;
    if rows.is_empty() {
        // An unknown account still pays for one verification.
        password::verify(password, None).await?;
        users.count_unproved_sign_in(audience, "unknown_address");
        return Err(CredentialError::Rejected);
    }
    let kind = crate::credential_attempts::Kind::SignIn;
    let mut matched: Option<(i64, String)> = None;
    let (mut locked, mut wrong) = (Vec::new(), Vec::new());
    let mut previous = None;
    for row in &rows {
        let identity: i64 = row.get(3);
        if previous.replace(identity) == Some(identity) {
            continue;
        }
        let (user, tenant): (i64, i64) = (row.get(0), row.get(1));
        let hash: String = row.get(2);
        let verified = password::verify(password, Some(&hash)).await?;
        if crate::credential_attempts::locked(&**client, tenant, user, kind)
            .await?
            .is_some()
        {
            locked.push((tenant, user));
        } else if verified {
            matched = Some((identity, hash));
            break;
        } else {
            wrong.push((tenant, user));
        }
    }
    let Some((identity, stored)) = matched else {
        let limits = users.sign_in_limits(&**client).await?;
        db.release();
        for (tenant, user) in locked {
            users.record_sign_in_refused_async(tenant, user, audience, "locked");
        }
        // Counted after the answer: the audited writes (and at the limit
        // the lock and its notice) would otherwise make a wrong password on
        // a real address measurably slower than on an unknown one.
        for (tenant, user) in wrong {
            let mail = users.reset_mail();
            users
                .background
                .spawn("counting a wrong password", move |mut db| async move {
                    if let Err(error) = mail.sign_in_failed(&mut db, tenant, user, limits).await {
                        bilibi_module_registry::server_log!(
                            Error,
                            "sign-in: a wrong password for user {user} was not counted: {error}"
                        );
                    }
                });
        }
        return Err(CredentialError::Rejected);
    };
    let mut chosen: Option<(i64, i64)> = None;
    let mut first_refusal: Option<(CredentialError, i64, i64, &'static str)> = None;
    for row in rows.iter().filter(|row| row.get::<_, i64>(3) == identity) {
        let (candidate_user, candidate_tenant): (i64, i64) = (row.get(0), row.get(1));
        match standing(&**client, candidate_tenant, candidate_user).await? {
            Standing::Live(_) => {}
            Standing::Frozen(Freeze::CompanyArchived) => {
                first_refusal.get_or_insert((
                    CredentialError::CompanyArchived,
                    candidate_tenant,
                    candidate_user,
                    "company_archived",
                ));
                continue;
            }
            Standing::Frozen(Freeze::Identity) | Standing::Unknown => {
                first_refusal.get_or_insert((
                    CredentialError::WorkspaceUnavailable,
                    candidate_tenant,
                    candidate_user,
                    "workspace_unavailable",
                ));
                continue;
            }
        }
        if audience == Audience::Staff {
            let scope = match users
                .authentication
                .authenticate(&**client, candidate_tenant, candidate_user, String::new())
                .await
            {
                Ok(scope) => scope,
                Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => {
                    first_refusal.get_or_insert((
                        CredentialError::WorkspaceUnavailable,
                        candidate_tenant,
                        candidate_user,
                        "workspace_unavailable",
                    ));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !users.password_sso_allowed(&**client, &scope).await? {
                first_refusal.get_or_insert((
                    CredentialError::CompanySignInRequired,
                    candidate_tenant,
                    candidate_user,
                    "company_sign_in_required",
                ));
                continue;
            }
        }
        chosen = Some((candidate_tenant, candidate_user));
        break;
    }
    let Some((tenant, user)) = chosen else {
        return match first_refusal {
            Some((error, tenant, user, reason)) => {
                crate::door_audit::sign_in_refused(&**client, tenant, user, audience, reason).await;
                Err(error)
            }
            None => Err(CredentialError::Rejected),
        };
    };
    db.release();
    users.sign_in_passed(db, tenant, user, audience).await?;
    Ok((tenant, user, stored))
}
