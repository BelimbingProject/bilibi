//! The accounts an address may reset. A company account, whose sign-in
//! address is internal, answers to the recovery address its provider verified.
use crate::identity::Audience;
use bilibi_database::Error;
use bilibi_tenancy::ReadClient;
use subtle::ConstantTimeEq;

pub(super) async fn lock_reset_identity(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    user: i64,
    address: &str,
) -> Result<Option<i64>, Error> {
    let Some(row) = sql
        .query_opt(
            "SELECT i.id FROM users u JOIN user_identities i ON i.id=u.identity_id
         WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL AND u.status='active'
           AND i.deleted_at IS NULL AND i.status='active' FOR UPDATE OF i",
            &[&tenant, &user],
        )
        .await?
    else {
        return Ok(None);
    };
    let identity: i64 = row.get(0);
    // A new statement: it sees memberships committed before the lock was won.
    let named = sql
        .query_opt(
            "SELECT 1 FROM user_identities i LEFT JOIN user_company_sign_ins c ON c.identity_id=i.id
         WHERE i.id=$1 AND (i.email NOT LIKE '%.invalid' OR c.identity_id IS NOT NULL)
           AND (lower(i.email)=lower($2) OR c.recovery_email=lower($2))",
            &[&identity, &address],
        )
        .await?;
    Ok(named.map(|_| identity))
}

/// Candidate memberships for a forgotten-password request or link redemption:
/// ordered like `password_sign_in::password_identity` (last used, then
/// platform operator, then lowest live tenant), so a removed, suspended or
/// frozen last tenant falls through to a live membership. Columns: account,
/// tenant, account name, address, identity, live token digest, workspace.
const RESET_CANDIDATES: &str = "SELECT u.id,u.tenant_id,u.name,COALESCE(c.recovery_email,i.email),i.id,r.token_hash,t.name FROM (SELECT id,true AS own FROM user_identities WHERE lower(email)=$1 AND deleted_at IS NULL AND kind=$2 AND ($3::bigint IS NULL OR tenant_id=$3) UNION ALL SELECT identity_id,false FROM user_company_sign_ins WHERE recovery_email=$1) m JOIN user_identities i ON i.id=m.id LEFT JOIN user_company_sign_ins c ON c.identity_id=i.id JOIN users u ON u.identity_id=i.id JOIN tenants t ON t.id=u.tenant_id LEFT JOIN platform_operator o ON o.singleton AND o.tenant_id=u.tenant_id LEFT JOIN password_reset_tokens r ON r.identity_id=i.id AND r.expires_at>now() WHERE (i.email NOT LIKE '%.invalid' OR c.identity_id IS NOT NULL) AND i.kind=$2 AND u.kind=$2 AND ($3::bigint IS NULL OR i.tenant_id=$3) AND i.deleted_at IS NULL AND i.status='active' AND u.deleted_at IS NULL AND u.status='active' AND t.deleted_at IS NULL AND t.status='active' ORDER BY i.id,(u.tenant_id=i.last_tenant_id) DESC,(o.tenant_id IS NOT NULL) DESC,u.tenant_id";

pub(super) struct ResetCandidate {
    pub user: i64,
    pub tenant: i64,
    pub name: String,
    pub email: String,
    pub workspace: String,
    identity: i64,
    token_hash: Option<Vec<u8>>,
}

/// The first live membership of each sign-in the address names.
pub(super) async fn live_reset_candidates(
    client: &dyn ReadClient,
    audience: Audience,
    email: &str,
) -> Result<Vec<ResetCandidate>, Error> {
    let rows = client
        .query(
            RESET_CANDIDATES,
            &[&email, &audience.kind().as_str(), &audience.tenant()],
        )
        .await?;
    let mut candidates: Vec<ResetCandidate> = Vec::new();
    for row in rows {
        let identity: i64 = row.get(4);
        if candidates
            .last()
            .is_some_and(|last| last.identity == identity)
        {
            continue;
        }
        let user: i64 = row.get(0);
        let tenant: i64 = row.get(1);
        if matches!(
            crate::identity::standing(client, tenant, user).await?,
            crate::identity::Standing::Live(_)
        ) {
            candidates.push(ResetCandidate {
                user,
                tenant,
                name: row.get(2),
                email: row.get(3),
                workspace: row.get(6),
                identity,
                token_hash: row.get(5),
            });
        }
    }
    Ok(candidates)
}

/// The account, tenant and identity whose live token was presented.
pub(super) async fn reset_account(
    client: &dyn ReadClient,
    audience: Audience,
    email: &str,
    presented: &[u8],
) -> Result<Option<(i64, i64, i64)>, Error> {
    Ok(live_reset_candidates(client, audience, email)
        .await?
        .into_iter()
        .find(|candidate| {
            candidate
                .token_hash
                .as_ref()
                .is_some_and(|stored| bool::from(stored.ct_eq(presented)))
        })
        .map(|candidate| (candidate.user, candidate.tenant, candidate.identity)))
}
