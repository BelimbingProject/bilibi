//! What the database says about one account's grants. One decision reads the
//! facts of its own key. A page asks about many keys, so its first question
//! reads all of the account's grants at once and the rest of the load answers
//! from them (README, "One page load asks once"). Both reads give the same
//! facts: `apps/web/examples/page-load-answers.rs` compares them for every key.
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ProofClient, Scope};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// What one decision on one key rests on.
pub(crate) struct Facts {
    /// Whether the tenant is live, and the platform operator's.
    pub(crate) live: bool,
    pub(crate) operator: bool,
    pub(crate) denied: bool,
    /// How far a direct allow reaches, as a rank.
    pub(crate) direct: Option<i32>,
    pub(crate) grant_all: bool,
    /// Whether a role gives the key other than through a group, the first
    /// group that gives it, and the widest rank of them all.
    pub(crate) role: bool,
    pub(crate) via: Option<String>,
    pub(crate) rank: Option<i32>,
}
/// How the roles give one key.
#[derive(Clone)]
pub(crate) struct Given {
    role: bool,
    via: Option<String>,
    pub(crate) rank: i32,
}
/// Everything granted to one account, with its roles in one company.
pub(crate) struct Account {
    pub(crate) live: bool,
    pub(crate) operator: bool,
    pub(crate) grant_all: bool,
    pub(crate) denied: HashSet<String>,
    pub(crate) direct: HashMap<String, i32>,
    pub(crate) roles: HashMap<String, Roles>,
}
pub(crate) struct Roles {
    /// By roles held tenant-wide.
    pub(crate) wide: Option<Given>,
    /// By those and the ones bound to the company.
    pub(crate) here: Given,
}

/// The facts of `key` for `user`, with roles bound to `company`.
pub(crate) async fn facts(
    client: &dyn ProofClient,
    scope: &Scope,
    user: i64,
    key: &str,
    company: Option<i64>,
) -> Result<Facts> {
    if !bilibi_tenancy::remembering() {
        return one(client, scope.tenant(), user, key, company).await;
    }
    // A tenant-wide question is answered by the read for the company the page
    // works in, which is the one its other questions name.
    let at = company.or_else(|| scope.current_company().map(|id| id.get()));
    let account = read(client, scope, user, at).await?;
    Ok(facts_of(&account, key, company))
}

/// The facts of `key` in an account already read for `company`.
pub(crate) fn facts_of(account: &Account, key: &str, company: Option<i64>) -> Facts {
    let given = account.roles.get(key).and_then(|given| match company {
        Some(_) => Some(&given.here),
        None => given.wide.as_ref(),
    });
    Facts {
        live: account.live,
        operator: account.operator,
        denied: account.denied.contains(key),
        direct: account.direct.get(key).copied(),
        grant_all: account.grant_all,
        role: given.is_some_and(|given| given.role),
        via: given.and_then(|given| given.via.clone()),
        rank: given.map(|given| given.rank),
    }
}

const ONE_SQL: &str = "\
WITH held AS MATERIALIZED ( \
    SELECT role_id, company_id, via FROM authz_roles_for($1,$2,$4) \
), \
given AS MATERIALIZED ( \
    SELECT h.via, CASE r.reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END AS rank \
    FROM held h \
    JOIN role_capabilities r ON r.tenant_id=$1 AND r.role_id=h.role_id \
    WHERE r.capability=$3 \
) \
SELECT \
    EXISTS(SELECT 1 FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3 AND NOT is_allowed), \
    (SELECT CASE reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3 AND is_allowed), \
    EXISTS(SELECT 1 FROM held h JOIN roles r ON r.tenant_id=$1 AND r.id=h.role_id WHERE r.grant_all AND h.company_id IS NULL), \
    EXISTS(SELECT 1 FROM given WHERE via IS NULL), \
    (SELECT min(via) FROM given), \
    (SELECT max(rank) FROM given), \
    EXISTS(SELECT 1 FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM platform_operator o JOIN tenants t ON t.id=o.tenant_id WHERE o.singleton AND o.tenant_id=$1 AND t.status='active' AND t.deleted_at IS NULL)";

async fn one(
    client: &dyn ProofClient,
    tenant: i64,
    user: i64,
    key: &str,
    company: Option<i64>,
) -> Result<Facts> {
    let row = client
        .query_opt(ONE_SQL, &[&tenant, &user, &key, &company])
        .await?
        .ok_or(Error::Internal)?;
    Ok(Facts {
        denied: row.get(0),
        direct: row.get(1),
        grant_all: row.get(2),
        role: row.get(3),
        via: row.get(4),
        rank: row.get(5),
        live: row.get(6),
        operator: row.get(7),
    })
}

/// Whether the tenant is live and the platform operator's, grant-all, the
/// direct rules, and what the roles held tenant-wide (`wide`) and with those
/// bound to company `$3` (`here`) give for each key.
const ALL_SQL: &str = "\
WITH held AS MATERIALIZED ( \
    SELECT role_id, company_id, via FROM authz_roles_for($1,$2,$3) \
), \
ranked AS ( \
    SELECT r.capability, h.company_id, h.via, CASE r.reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END AS rank \
    FROM held h \
    JOIN role_capabilities r ON r.tenant_id=$1 AND r.role_id=h.role_id \
), \
given AS ( \
    SELECT capability, \
           max(rank) FILTER (WHERE company_id IS NULL) AS wide_rank, \
           COALESCE(bool_or(via IS NULL) FILTER (WHERE company_id IS NULL), false) AS wide_role, \
           min(via) FILTER (WHERE company_id IS NULL) AS wide_via, \
           max(rank) AS rank, bool_or(via IS NULL) AS role, min(via) AS via \
    FROM ranked GROUP BY capability \
) \
SELECT \
    EXISTS(SELECT 1 FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM platform_operator o JOIN tenants t ON t.id=o.tenant_id WHERE o.singleton AND o.tenant_id=$1 AND t.status='active' AND t.deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM held h JOIN roles r ON r.tenant_id=$1 AND r.id=h.role_id WHERE r.grant_all AND h.company_id IS NULL), \
    direct.keys, direct.permits, direct.ranks, \
    roles.keys, roles.wide_ranks, roles.wide_roles, roles.wide_vias, roles.ranks, roles.roles, roles.vias \
FROM ( \
    SELECT COALESCE(array_agg(capability), '{}') AS keys, \
           COALESCE(array_agg(is_allowed), '{}') AS permits, \
           COALESCE(array_agg(CASE reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END), '{}') AS ranks \
    FROM principal_capabilities \
    WHERE tenant_id=$1 AND user_id=$2 \
) direct \
CROSS JOIN ( \
    SELECT COALESCE(array_agg(capability), '{}') AS keys, \
           COALESCE(array_agg(wide_rank), '{}') AS wide_ranks, \
           COALESCE(array_agg(wide_role), '{}') AS wide_roles, \
           COALESCE(array_agg(wide_via), '{}') AS wide_vias, \
           COALESCE(array_agg(rank), '{}') AS ranks, \
           COALESCE(array_agg(role), '{}') AS roles, \
           COALESCE(array_agg(via), '{}') AS vias \
    FROM given \
) roles";

/// Everything granted to `user`, with its roles in `company`, read once in a
/// page load.
pub(crate) async fn read(
    client: &dyn ProofClient,
    scope: &Scope,
    user: i64,
    company: Option<i64>,
) -> Result<Arc<Account>> {
    scope
        .remembered(
            crate::answers::Grants { user, company },
            all(client, scope.tenant(), user, company),
        )
        .await
}

/// What each of `users` is granted, with its roles in `company`, in one read.
/// Every id gets an entry, in the same shape [`read`] gives it.
pub(crate) async fn read_many(
    client: &dyn bilibi_tenancy::ReadClient,
    tenant: i64,
    users: &[i64],
    company: Option<i64>,
) -> Result<HashMap<i64, Account>> {
    let mut found = HashMap::with_capacity(users.len());
    if users.is_empty() {
        return Ok(found);
    }
    for row in client
        .query(ALL_MANY_SQL, &[&tenant, &users, &company])
        .await?
    {
        found.insert(row.get(0), decode(&row, 1));
    }
    Ok(found)
}
async fn all(
    client: &dyn ProofClient,
    tenant: i64,
    user: i64,
    company: Option<i64>,
) -> Result<Arc<Account>> {
    let row = client
        .query_opt(ALL_SQL, &[&tenant, &user, &company])
        .await?
        .ok_or(Error::Internal)?;
    Ok(Arc::new(decode(&row, 0)))
}
fn decode(row: &tokio_postgres::Row, first: usize) -> Account {
    let (keys, permits, ranks): (Vec<String>, Vec<bool>, Vec<i32>) =
        (row.get(first + 3), row.get(first + 4), row.get(first + 5));
    let (mut denied, mut direct) = (HashSet::new(), HashMap::new());
    for ((key, permitted), rank) in keys.into_iter().zip(permits).zip(ranks) {
        if permitted {
            direct.insert(key, rank);
        } else {
            denied.insert(key);
        }
    }
    let keys: Vec<String> = row.get(first + 6);
    let (wide_ranks, wide_roles, wide_vias): (Vec<Option<i32>>, Vec<bool>, Vec<Option<String>>) =
        (row.get(first + 7), row.get(first + 8), row.get(first + 9));
    let (ranks, roles, vias): (Vec<i32>, Vec<bool>, Vec<Option<String>>) = (
        row.get(first + 10),
        row.get(first + 11),
        row.get(first + 12),
    );
    let wide = wide_ranks
        .into_iter()
        .zip(wide_roles)
        .zip(wide_vias)
        .map(|((rank, role), via)| rank.map(|rank| Given { role, via, rank }));
    let here = ranks
        .into_iter()
        .zip(roles)
        .zip(vias)
        .map(|((rank, role), via)| Given { role, via, rank });
    Account {
        live: row.get(first),
        operator: row.get(first + 1),
        grant_all: row.get(first + 2),
        denied,
        direct,
        roles: keys
            .into_iter()
            .zip(wide.zip(here))
            .map(|(key, (wide, here))| (key, Roles { wide, here }))
            .collect(),
    }
}

/// [`ALL_SQL`] for a list of accounts ($2 is bigint[]), one row per account in
/// id order with the user id first.
const ALL_MANY_SQL: &str = "\
WITH accounts(user_id) AS ( \
    SELECT DISTINCT unnest($2::bigint[]) \
), \
held AS MATERIALIZED ( \
    SELECT a.user_id, p.role_id, p.company_id, p.via \
    FROM accounts a CROSS JOIN LATERAL authz_roles_for($1, a.user_id, $3) p \
), \
ranked AS ( \
    SELECT h.user_id, r.capability, h.company_id, h.via, CASE r.reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END AS rank \
    FROM held h \
    JOIN role_capabilities r ON r.tenant_id=$1 AND r.role_id=h.role_id \
), \
given AS ( \
    SELECT user_id, capability, \
           max(rank) FILTER (WHERE company_id IS NULL) AS wide_rank, \
           COALESCE(bool_or(via IS NULL) FILTER (WHERE company_id IS NULL), false) AS wide_role, \
           min(via) FILTER (WHERE company_id IS NULL) AS wide_via, \
           max(rank) AS rank, bool_or(via IS NULL) AS role, min(via) AS via \
    FROM ranked GROUP BY user_id, capability \
), \
roles_given AS ( \
    SELECT user_id, \
           array_agg(capability ORDER BY capability) AS keys, \
           array_agg(wide_rank ORDER BY capability) AS wide_ranks, \
           array_agg(wide_role ORDER BY capability) AS wide_roles, \
           array_agg(wide_via ORDER BY capability) AS wide_vias, \
           array_agg(rank ORDER BY capability) AS ranks, \
           array_agg(role ORDER BY capability) AS roles, \
           array_agg(via ORDER BY capability) AS vias \
    FROM given GROUP BY user_id \
), \
direct_given AS ( \
    SELECT user_id, \
           array_agg(capability ORDER BY capability) AS keys, \
           array_agg(is_allowed ORDER BY capability) AS permits, \
           array_agg(CASE reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END ORDER BY capability) AS ranks \
    FROM principal_capabilities \
    WHERE tenant_id=$1 AND user_id = ANY($2) \
    GROUP BY user_id \
) \
SELECT a.user_id, \
    EXISTS(SELECT 1 FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM platform_operator o JOIN tenants t ON t.id=o.tenant_id WHERE o.singleton AND o.tenant_id=$1 AND t.status='active' AND t.deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM held h JOIN roles r ON r.tenant_id=$1 AND r.id=h.role_id WHERE h.user_id=a.user_id AND r.grant_all AND h.company_id IS NULL), \
    COALESCE(d.keys, '{}'::text[]), COALESCE(d.permits, '{}'::bool[]), COALESCE(d.ranks, '{}'::int[]), \
    COALESCE(g.keys, '{}'::text[]), COALESCE(g.wide_ranks, '{}'::int[]), COALESCE(g.wide_roles, '{}'::bool[]), COALESCE(g.wide_vias, '{}'::text[]), \
    COALESCE(g.ranks, '{}'::int[]), COALESCE(g.roles, '{}'::bool[]), COALESCE(g.vias, '{}'::text[]) \
FROM accounts a \
LEFT JOIN direct_given d ON d.user_id=a.user_id \
LEFT JOIN roles_given g ON g.user_id=a.user_id \
ORDER BY a.user_id";
