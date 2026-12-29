//! The capabilities an actor holds right now, in one read, for filtering
//! catalogs and navigation. It applies the same rules as `decide` (live tenant,
//! direct deny wins, then direct allow, grant-all, role grants; a capability
//! outside the account's audience never counts (ADR 16); a platform
//! capability also needs the operator identity) but writes no decision-log row:
//! a hidden table is not an access attempt. Enforcement of an action still calls
//! `authorize_key`.
use crate::Reach;
use bilibi_database::Result;
use bilibi_tenancy::{AccountKind, Scope};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use tokio_postgres::GenericClient;

pub async fn effective_capabilities(
    client: &impl GenericClient,
    scope: &Scope,
) -> Result<BTreeSet<&'static str>> {
    Ok(effective_grants(client, scope).await?.allowed)
}

/// What the scope's actor holds right now and how far each key reaches, in
/// one read, for a catalog that filters records by reach (Grid). The same
/// rules as [`effective_capabilities`]; an impersonated scope holds a key
/// that supports reach only where the operator reaches all of it, with the
/// viewed account's reach, as `decide` rules it.
pub async fn effective_grants(client: &impl GenericClient, scope: &Scope) -> Result<Effective> {
    effective_grants_in_company(client, scope, scope.current_company().map(|id| id.get())).await
}

/// [`effective_grants`] evaluated in one explicit company (`None` for
/// tenant-wide grants only), including impersonator intersection in that
/// company. The record owner still proves its desk and target on each access.
pub async fn effective_grants_in_company(
    client: &impl GenericClient,
    scope: &Scope,
    company: Option<i64>,
) -> Result<Effective> {
    if let Some(principal) = scope.principal() {
        return effective_system(client, scope.tenant(), principal).await;
    }
    let mut effective =
        effective_capabilities_in_company(client, scope, scope.user(), company).await?;
    if let Some(impersonator) = scope.impersonator() {
        let operator =
            effective_capabilities_in_company(client, scope, impersonator.user(), company).await?;
        // `reach_of` is `All` for a held key without reach, so this is the
        // intersection, minus keys the operator reaches only partly.
        effective
            .allowed
            .retain(|key| operator.reach_of(key) == Some(Reach::All));
        let allowed = effective.allowed.clone();
        effective.reach.retain(|key, _| allowed.contains(key));
    }
    Ok(effective)
}

/// The subset of `companies` where `scope` currently holds at least one of
/// `keys` (unlogged, in one SQL round-trip for tenant capabilities), applying
/// the same live-tenant, audience, direct-deny, direct-allow, company-scoped
/// vs. tenant-wide role, `grant_all`, setup-operator, system-principal and
/// impersonator-intersection rules as [`effective_grants_in_company`].
/// Core Company proves the company is one the tenant operates. A desk is not a grant.
pub async fn companies_holding_any(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
) -> Result<BTreeSet<i64>> {
    Ok(holding_pairs(client, scope, companies, keys, None, false)
        .await?
        .into_iter()
        .map(|(company, _)| company)
        .collect())
}

/// The keys among `keys` that [`companies_holding_any`] holds in at least one company.
pub async fn keys_held_in_companies(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
) -> Result<BTreeSet<String>> {
    Ok(holding_pairs(client, scope, companies, keys, None, false)
        .await?
        .into_iter()
        .map(|(_, key)| key)
        .collect())
}

/// [`companies_holding_any`] plus the companies where a role bound to that
/// company grants any of `keys`. The base query counts a company-bound role only
/// for a company-scoped key; `authorize_key` counts it for every key in the role
/// once that company is the decision target. Direct denies still win, and an
/// impersonator must hold the same key. One statement, one live-tenant proof.
pub async fn companies_reaching(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
) -> Result<BTreeSet<i64>> {
    Ok(holding_pairs(client, scope, companies, keys, None, true)
        .await?
        .into_iter()
        .map(|(company, _)| company)
        .collect())
}

/// The keys among `keys` that [`companies_reaching`] reaches in at least one company.
pub async fn keys_reaching(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
) -> Result<BTreeSet<String>> {
    Ok(holding_pairs(client, scope, companies, keys, None, true)
        .await?
        .into_iter()
        .map(|(_, key)| key)
        .collect())
}

/// Short-circuiting existence check for [`companies_reaching`].
pub async fn reaches_any_in_companies(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
) -> Result<bool> {
    Ok(
        !holding_pairs(client, scope, companies, keys, Some(1), true)
            .await?
            .is_empty(),
    )
}

/// Short-circuiting existence check for [`companies_holding_any`].
pub async fn holds_any_in_companies(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
) -> Result<bool> {
    Ok(
        !holding_pairs(client, scope, companies, keys, Some(1), false)
            .await?
            .is_empty(),
    )
}

/// `role_ranks` reads the actor's role grants once. The shell asks this for
/// every menu key in every operating company on each page, so a lookup per key
/// and company would repeat that read thousands of times.
///
/// The impersonator's half is a text of its own. PostgreSQL keeps a plan only
/// when it costs no more than one made for the values at hand, and a text that
/// covers both never does for a person acting as themselves: it was planned
/// again on every page, which took ten times as long as running it. The text for
/// one person answers nothing when it is given an impersonator.
fn holding_sql(impersonated: bool) -> String {
    let (actor, direct_of, roles_of, held_by_both, bound_to_both) = if impersonated {
        (
            IMPERSONATOR,
            "pc.user_id IN ($2, $3)",
            "p.user_id IN ($2, $3)",
            HELD_BY_BOTH,
            BOUND_TO_BOTH,
        )
    } else {
        (
            "",
            "pc.user_id=$2",
            "p.user_id=$2",
            "$3::bigint IS NULL",
            "$3::bigint IS NULL",
        )
    };
    format!(
        "\
WITH live AS ( \
    SELECT 1 FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL \
), \
keys(cap, company_scoped, portal, ranged, owner_granted) AS ( \
    SELECT * FROM unnest($5::text[], $6::bool[], $7::bool[], $8::bool[], $9::bool[]) \
), \
targets(company_id) AS ( \
    SELECT DISTINCT id FROM unnest($4::bigint[]) AS id \
), \
actors(uid, is_impersonator) AS ( \
    SELECT $2::bigint, false {actor}\
), \
direct AS ( \
    SELECT pc.user_id, pc.capability, pc.is_allowed, pc.reach \
    FROM principal_capabilities pc \
    WHERE pc.tenant_id=$1 \
      AND {direct_of} \
      AND pc.capability = ANY($5::text[]) \
), \
user_roles AS ( \
    SELECT p.user_id, p.role_id, p.company_id \
    FROM effective_principal_roles p \
    WHERE p.tenant_id=$1 \
      AND {roles_of} \
      AND (p.company_id IS NULL OR p.company_id = ANY($4::bigint[])) \
), \
grant_all AS ( \
    SELECT DISTINCT ur.user_id \
    FROM user_roles ur \
    JOIN roles r ON r.tenant_id=$1 AND r.id=ur.role_id \
    WHERE ur.company_id IS NULL AND r.grant_all \
), \
role_caps AS ( \
    SELECT ur.user_id, ur.company_id, rc.capability, \
           CASE rc.reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END AS rank \
    FROM user_roles ur \
    JOIN role_capabilities rc ON rc.tenant_id=$1 AND rc.role_id=ur.role_id \
    WHERE rc.capability = ANY($5::text[]) \
), \
role_ranks AS ( \
    SELECT user_id, company_id, capability, max(rank) AS rank \
    FROM role_caps \
    GROUP BY user_id, company_id, capability \
), \
held AS ( \
    SELECT a.uid, a.is_impersonator, t.company_id, k.cap, \
           da.reach AS direct_reach, \
           (ga.user_id IS NOT NULL AND NOT k.portal) AS has_grant_all, \
           GREATEST(wide.rank, local.rank) AS role_rank, \
           k.ranged, \
           k.owner_granted \
    FROM live \
    CROSS JOIN actors a \
    CROSS JOIN targets t \
    CROSS JOIN keys k \
    LEFT JOIN direct dd ON dd.user_id=a.uid AND dd.capability=k.cap AND NOT dd.is_allowed \
    LEFT JOIN direct da ON da.user_id=a.uid AND da.capability=k.cap AND da.is_allowed \
    LEFT JOIN grant_all ga ON ga.user_id=a.uid \
    LEFT JOIN role_ranks wide ON wide.user_id=a.uid AND wide.capability=k.cap \
        AND wide.company_id IS NULL \
    LEFT JOIN role_ranks local ON local.user_id=a.uid AND local.capability=k.cap \
        AND local.company_id=t.company_id AND k.company_scoped \
    WHERE dd.user_id IS NULL \
), \
allowed AS ( \
    SELECT uid, is_impersonator, company_id, cap \
    FROM held \
    WHERE (direct_reach IS NOT NULL OR has_grant_all OR role_rank IS NOT NULL OR owner_granted) \
      AND ( \
          NOT is_impersonator \
          OR NOT ranged \
          OR ( \
              CASE \
                  WHEN direct_reach IS NOT NULL THEN direct_reach = 'all' \
                  WHEN has_grant_all THEN true \
                  ELSE role_rank = 2 \
              END \
          ) \
      ) \
), \
holding AS ( \
    SELECT DISTINCT v.company_id, v.cap \
    FROM allowed v \
    WHERE NOT v.is_impersonator \
      AND {held_by_both} \
), \
bound AS ( \
    SELECT DISTINCT p.company_id, rc.capability AS cap \
    FROM live \
    CROSS JOIN effective_principal_roles p \
    JOIN role_capabilities rc ON rc.tenant_id=p.tenant_id AND rc.role_id=p.role_id \
    WHERE $11::bool \
      AND p.tenant_id=$1 AND p.user_id=$2 \
      AND p.company_id = ANY($4::bigint[]) \
      AND rc.capability = ANY($12::text[]) \
      AND NOT EXISTS ( \
          SELECT 1 FROM principal_capabilities d \
          WHERE d.tenant_id=$1 AND d.user_id=$2 AND d.capability=rc.capability AND NOT d.is_allowed \
      ) \
      AND {bound_to_both} \
) \
SELECT company_id, cap FROM holding \
UNION \
SELECT company_id, cap FROM bound \
LIMIT $10"
    )
}
const IMPERSONATOR: &str = "UNION ALL SELECT $3::bigint, true ";
const HELD_BY_BOTH: &str = "\
EXISTS ( \
    SELECT 1 FROM allowed imp \
    WHERE imp.is_impersonator \
      AND imp.company_id = v.company_id \
      AND imp.cap = v.cap \
)";
const BOUND_TO_BOTH: &str = "\
NOT EXISTS ( \
    SELECT 1 FROM principal_capabilities d \
    WHERE d.tenant_id=$1 AND d.user_id=$3 AND d.capability=rc.capability AND NOT d.is_allowed \
) \
AND ( \
    EXISTS ( \
        SELECT 1 FROM principal_capabilities a \
        WHERE a.tenant_id=$1 AND a.user_id=$3 AND a.capability=rc.capability AND a.is_allowed \
    ) \
    OR EXISTS ( \
        SELECT 1 FROM effective_principal_roles op \
        JOIN roles r ON r.tenant_id=op.tenant_id AND r.id=op.role_id \
        WHERE op.tenant_id=$1 AND op.user_id=$3 AND op.company_id IS NULL AND r.grant_all \
    ) \
    OR EXISTS ( \
        SELECT 1 FROM effective_principal_roles op \
        JOIN role_capabilities orc ON orc.tenant_id=op.tenant_id AND orc.role_id=op.role_id \
        WHERE op.tenant_id=$1 AND op.user_id=$3 \
          AND (op.company_id IS NULL OR op.company_id=p.company_id) \
          AND orc.capability=rc.capability \
    ) \
)";
/// For a person acting as themselves.
static HOLDING_SQL: LazyLock<String> = LazyLock::new(|| holding_sql(false));
static HOLDING_IMPERSONATED_SQL: LazyLock<String> = LazyLock::new(|| holding_sql(true));

fn stamp(companies: &[i64], keys: &[&str], limit: Option<i64>) -> Vec<(i64, String)> {
    let mut pairs = Vec::new();
    for &company in companies {
        for key in keys {
            pairs.push((company, (*key).to_owned()));
            if limit == Some(1) {
                return pairs;
            }
        }
    }
    pairs
}

async fn holding_pairs(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
    limit: Option<i64>,
    with_bound: bool,
) -> Result<Vec<(i64, String)>> {
    if companies.is_empty() || keys.is_empty() {
        return Ok(Vec::new());
    }
    let question = crate::answers::HeldIn {
        companies: companies.to_vec(),
        keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        limit,
        with_bound,
    };
    scope
        .remembered(
            question,
            holding_pairs_now(client, scope, companies, keys, limit, with_bound),
        )
        .await
}

async fn holding_pairs_now(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    companies: &[i64],
    keys: &[&str],
    limit: Option<i64>,
    with_bound: bool,
) -> Result<Vec<(i64, String)>> {
    if let Some(principal) = scope.principal() {
        let Some(sql) = client.connection() else {
            return Ok(Vec::new());
        };
        let effective = effective_system(sql, scope.tenant(), principal).await?;
        let held: Vec<&str> = keys
            .iter()
            .copied()
            .filter(|key| effective.allowed.contains(key))
            .collect();
        return Ok(stamp(companies, &held, limit));
    }
    let vocabulary = crate::vocabulary()?;
    if let Some(operator) = scope.setup_operator() {
        let has_setup_key = keys.iter().any(|key| {
            vocabulary
                .capabilities
                .get(key)
                .is_some_and(|cap| cap.definition.setup)
        });
        if !has_setup_key {
            return Ok(Vec::new());
        }
        let live = client
            .query_opt(
                "SELECT id FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL",
                &[&scope.tenant()],
            )
            .await?
            .is_some();
        if !live {
            return Ok(Vec::new());
        }
        let Some(sql) = client.connection() else {
            return Ok(Vec::new());
        };
        let held = Box::pin(effective_grants(sql, operator))
            .await?
            .allowed
            .contains(bilibi_tenancy::SETUP);
        if held {
            let setup_keys: Vec<&str> = keys
                .iter()
                .copied()
                .filter(|key| {
                    vocabulary
                        .capabilities
                        .get(key)
                        .is_some_and(|cap| cap.definition.setup)
                })
                .collect();
            return Ok(stamp(companies, &setup_keys, limit));
        }
        return Ok(Vec::new());
    }
    let impersonator = scope.impersonator().map(|operator| operator.user());
    let kind = scope.actor().kind();
    let mut candidates = Vec::new();
    for key in keys {
        let Some(owned) = vocabulary.capabilities.get(key) else {
            continue;
        };
        if !owned.definition.admits(kind) {
            continue;
        }
        if impersonator.is_some()
            && (!owned.definition.admits(AccountKind::Staff)
                || owned.definition.audience == crate::Audience::Owner)
        {
            continue;
        }
        candidates.push(owned);
    }
    let bound_keys: Vec<&str> = if with_bound {
        candidates
            .iter()
            .filter(|owned| owned.definition.audience == crate::Audience::Tenant)
            .map(|owned| owned.definition.key)
            .collect()
    } else {
        Vec::new()
    };
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let needs_operator = candidates.iter().any(|owned| {
        owned.definition.is_platform()
            || matches!(
                owned.definition.audience,
                crate::Audience::Owner | crate::Audience::PlatformOrOwner
            )
    });
    let operator = if needs_operator {
        let Some(sql) = client.connection() else {
            return Ok(Vec::new());
        };
        crate::is_operator_scope(sql, scope).await?
    } else {
        false
    };
    let needs_owner = operator
        && impersonator.is_none()
        && candidates.iter().any(|owned| {
            matches!(
                owned.definition.audience,
                crate::Audience::Owner | crate::Audience::PlatformOrOwner
            )
        });
    let owner = if needs_owner {
        match bilibi_tenancy::prove_owner(client, scope).await {
            Ok(_) => true,
            Err(bilibi_database::Error::Forbidden | bilibi_database::Error::Unauthorized) => false,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    let mut cap_keys: Vec<&str> = Vec::new();
    let mut company_scoped: Vec<bool> = Vec::new();
    let mut portal: Vec<bool> = Vec::new();
    let mut ranged: Vec<bool> = Vec::new();
    let mut owner_granted: Vec<bool> = Vec::new();
    for owned in candidates {
        if !operator && owned.definition.is_platform() {
            continue;
        }
        if owned.definition.audience == crate::Audience::Owner && !owner {
            continue;
        }
        cap_keys.push(owned.definition.key);
        company_scoped.push(owned.definition.company_scoped);
        portal.push(owned.definition.audience == crate::Audience::Portal);
        ranged.push(owned.definition.reach);
        owner_granted.push(
            owner
                && matches!(
                    owned.definition.audience,
                    crate::Audience::Owner | crate::Audience::PlatformOrOwner
                ),
        );
    }
    if cap_keys.is_empty() && bound_keys.is_empty() {
        return Ok(Vec::new());
    }
    let with_bound = !bound_keys.is_empty();
    let sql = if impersonator.is_some() {
        HOLDING_IMPERSONATED_SQL.as_str()
    } else {
        HOLDING_SQL.as_str()
    };
    let rows = client
        .query(
            sql,
            &[
                &scope.tenant(),
                &scope.user(),
                &impersonator,
                &companies,
                &cap_keys,
                &company_scoped,
                &portal,
                &ranged,
                &owner_granted,
                &limit,
                &with_bound,
                &bound_keys,
            ],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// What a named system principal holds in `tenant` right now (SP1): its
/// declared keys without a denying grant (ADR 47), a platform key only in the
/// operator tenant. Roles and grant-all never apply to a principal, so
/// `grant_all` is false and the overrides are the saved rules.
pub async fn effective_system(
    client: &impl GenericClient,
    tenant: i64,
    principal: &str,
) -> Result<Effective> {
    let vocabulary = crate::vocabulary()?;
    let Some(declared) = vocabulary.system_principals.get(principal) else {
        return Ok(Effective::default());
    };
    if !live_tenant(client, tenant).await? {
        return Ok(Effective::default());
    }
    let operator = crate::is_operator(client, tenant).await?;
    let mut effective = Effective::default();
    for row in client
        .query(
            "SELECT capability,is_allowed FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2",
            &[&tenant, &principal],
        )
        .await?
    {
        let key: String = row.get(0);
        if row.get::<_, bool>(1) {
            effective.direct_allowed.insert(key);
        } else {
            effective.direct_denied.insert(key);
        }
    }
    effective.allowed = declared
        .capabilities
        .iter()
        .copied()
        .filter(|key| {
            !effective.direct_denied.contains(*key) && system_admits(vocabulary, key, operator)
        })
        .collect();
    Ok(effective)
}

/// Whether a system principal of `tenant` holds its declared `key` when no
/// saved rule denies it.
pub async fn system_default(client: &impl GenericClient, tenant: i64, key: &str) -> Result<bool> {
    let vocabulary = crate::vocabulary()?;
    Ok(live_tenant(client, tenant).await?
        && system_admits(vocabulary, key, crate::is_operator(client, tenant).await?))
}

async fn live_tenant(client: &impl GenericClient, tenant: i64) -> Result<bool> {
    Ok(client
        .query_opt(
            "SELECT id FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL",
            &[&tenant],
        )
        .await?
        .is_some())
}

fn system_admits(vocabulary: &crate::Vocabulary, key: &str, operator: bool) -> bool {
    vocabulary.capabilities.get(key).is_some_and(|capability| {
        capability.definition.admits(AccountKind::Staff)
            && capability.definition.audience != crate::Audience::Owner
            && (operator || !capability.definition.is_platform())
    })
}

/// The accounts of `tenant` that hold tenant capability `key` through a
/// direct allow, a grant-all role or a role grant, with no direct deny, in
/// id order and at most `limit` of them: the people a Base owner tells about
/// work only they may act on (Media's quarantine notices). A read, not a
/// decision: nothing is logged, a platform or portal key holds nobody, and the
/// owner proves each account live and staff before it writes to it (a
/// customer never holds a tenant capability, whatever its grants say).
pub async fn holders(
    client: &impl GenericClient,
    tenant: i64,
    key: &str,
    limit: i64,
) -> Result<Vec<i64>> {
    let known = crate::vocabulary()?
        .capabilities
        .get(key)
        .is_some_and(|capability| capability.definition.audience == crate::Audience::Tenant);
    if !known || limit <= 0 {
        return Ok(Vec::new());
    }
    Ok(client
        .query(
            "SELECT h.user_id FROM (SELECT user_id FROM principal_capabilities WHERE tenant_id=$1 AND capability=$2 AND is_allowed UNION SELECT p.user_id FROM authz_roles_for($1,NULL,NULL) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=$1 AND r.grant_all AND p.company_id IS NULL UNION SELECT p.user_id FROM authz_roles_for($1,NULL,NULL) p JOIN role_capabilities r ON r.tenant_id=p.tenant_id AND r.role_id=p.role_id WHERE p.tenant_id=$1 AND r.capability=$2) h WHERE NOT EXISTS (SELECT 1 FROM principal_capabilities d WHERE d.tenant_id=$1 AND d.user_id=h.user_id AND d.capability=$2 AND NOT d.is_allowed) ORDER BY h.user_id LIMIT $3",
            &[&tenant, &key, &limit],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Bounded capability-holder enumeration for owner eligibility routing. As
/// for [`holders`], this accepts tenant keys only, and the caller keeps only
/// live staff accounts (ADR 16).
pub async fn holder_page(
    client: &impl GenericClient,
    scope: &Scope,
    after: i64,
    key: &str,
    limit: i64,
) -> Result<Vec<i64>> {
    let known = crate::vocabulary()?
        .capabilities
        .get(key)
        .is_some_and(|capability| capability.definition.audience == crate::Audience::Tenant);
    if !known || !(1..=500).contains(&limit) || after < 0 {
        return Ok(Vec::new());
    }
    Ok(client
        .query(
            "SELECT h.user_id FROM (SELECT user_id FROM principal_capabilities WHERE tenant_id=$1 AND capability=$2 AND is_allowed UNION SELECT p.user_id FROM authz_roles_for($1,NULL,$5) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=$1 AND r.grant_all AND p.company_id IS NULL UNION SELECT p.user_id FROM authz_roles_for($1,NULL,$5) p JOIN role_capabilities r ON r.tenant_id=p.tenant_id AND r.role_id=p.role_id WHERE p.tenant_id=$1 AND r.capability=$2) h WHERE h.user_id>$4 AND NOT EXISTS (SELECT 1 FROM principal_capabilities d WHERE d.tenant_id=$1 AND d.user_id=h.user_id AND d.capability=$2 AND NOT d.is_allowed) ORDER BY h.user_id LIMIT $3",
            &[&scope.tenant(), &key, &limit, &after, &scope.current_company().map(|id|id.get()).filter(|_|crate::vocabulary().is_ok_and(|v|v.capabilities.get(key).is_some_and(|c|c.definition.company_scoped)))],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// What one account of the actor's tenant holds, as a screen that administers
/// that account shows it:
/// the allowed keys, the direct allow and deny overrides, and whether a
/// grant-all role is assigned. A read, not a decision: nothing is logged and
/// the caller still authorizes the screen that asks. The actor's own set
/// follows its kind; another account is read as staff, because only staff
/// administration screens read another account and they reach staff
/// accounts only (ADR 16).
#[derive(Clone, Debug, Default)]
pub struct Effective {
    pub allowed: BTreeSet<&'static str>,
    pub direct_allowed: BTreeSet<String>,
    pub direct_denied: BTreeSet<String>,
    pub grant_all: bool,
    /// How far each allowed key that supports reach reaches (#683). A held
    /// key absent here reaches all; read it through [`Effective::reach_of`].
    pub reach: BTreeMap<&'static str, Reach>,
    /// Whether the tenant is the platform operator's, where platform keys count.
    pub operator: bool,
    /// Whether `scope` holds installation-owner standing on this connection.
    pub owner: bool,
}
impl Effective {
    /// How far `key` reaches: `None` when it is not held.
    pub fn reach_of(&self, key: &str) -> Option<Reach> {
        self.allowed
            .contains(key)
            .then(|| self.reach.get(key).copied().unwrap_or(Reach::All))
    }
    /// Whether `key` is held at least as far as `reach`: what giving `key`
    /// with `reach` to another account or role requires (#683).
    pub fn reaches(&self, key: &str, reach: Reach) -> bool {
        self.reach_of(key).is_some_and(|held| held >= reach)
    }
    /// Whether this account may give a role that grants `key` with `reach`:
    /// it [`reaches`](Self::reaches) the key that far, or the key is a
    /// platform one outside the operator's tenant, where it grants nobody
    /// anything. Tenant Owner carries a few platform keys for the operator's
    /// own tenant; without this a customer tenant's owner could never give
    /// Tenant Owner to a second owner.
    pub fn may_give(&self, key: &str, reach: Reach) -> bool {
        self.reaches(key, reach)
            || (!self.operator
                && crate::vocabulary().is_ok_and(|vocabulary| {
                    vocabulary
                        .capabilities
                        .get(key)
                        .is_some_and(|capability| capability.definition.is_platform())
                }))
    }
}

pub async fn effective_capabilities_of(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
) -> Result<Effective> {
    effective_capabilities_in_company(
        client,
        scope,
        user,
        scope.current_company().map(|id| id.get()),
    )
    .await
}
/// Effective grants for one explicit workplace. The record owner still proves
/// its desk and target on each access; this read grants no company reach.
pub async fn effective_capabilities_in_company(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
    company: Option<i64>,
) -> Result<Effective> {
    scope
        .remembered(
            crate::answers::Held { user, company },
            effective_in_company(client, scope, user, company, None),
        )
        .await
}
/// How far `user` would reach `key` tenant-wide without its direct rule on
/// `key`: what clearing that rule leaves (#683). `None` when not held then.
pub(crate) async fn reach_without_direct(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
    key: &str,
) -> Result<Option<Reach>> {
    Ok(effective_in_company(client, scope, user, None, Some(key))
        .await?
        .reach_of(key))
}
/// What one account holds, in one statement: whether the tenant is live and
/// the platform operator's, grant-all, the direct rules (except on `$4`), and
/// the widest reach of each key its roles give, tenant-wide and with roles
/// bound to company `$3`.
const EFFECTIVE_SQL: &str = "\
WITH held AS MATERIALIZED ( \
    SELECT role_id, company_id FROM authz_roles_for($1,$2,$3) \
), \
given AS ( \
    SELECT r.capability, \
           max(CASE r.reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END) FILTER (WHERE h.company_id IS NULL) AS wide, \
           max(CASE r.reach WHEN 'all' THEN 2 WHEN 'team' THEN 1 ELSE 0 END) AS widest \
    FROM held h \
    JOIN role_capabilities r ON r.tenant_id=$1 AND r.role_id=h.role_id \
    GROUP BY r.capability \
) \
SELECT \
    EXISTS(SELECT 1 FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM platform_operator o JOIN tenants t ON t.id=o.tenant_id WHERE o.singleton AND o.tenant_id=$1 AND t.status='active' AND t.deleted_at IS NULL), \
    EXISTS(SELECT 1 FROM held h JOIN roles r ON r.tenant_id=$1 AND r.id=h.role_id WHERE r.grant_all AND h.company_id IS NULL), \
    direct.keys, direct.permits, direct.reaches, roles.keys, roles.wide, roles.widest \
FROM ( \
    SELECT COALESCE(array_agg(capability), '{}') AS keys, \
           COALESCE(array_agg(is_allowed), '{}') AS permits, \
           COALESCE(array_agg(reach), '{}') AS reaches \
    FROM principal_capabilities \
    WHERE tenant_id=$1 AND user_id=$2 AND capability IS DISTINCT FROM $4 \
) direct \
CROSS JOIN ( \
    SELECT COALESCE(array_agg(capability), '{}') AS keys, \
           COALESCE(array_agg(wide), '{}') AS wide, \
           COALESCE(array_agg(widest), '{}') AS widest \
    FROM given \
) roles";

async fn effective_in_company(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
    company: Option<i64>,
    without: Option<&str>,
) -> Result<Effective> {
    let vocabulary = crate::vocabulary()?;
    // A tenant-setup scope (ADR 36) holds the tenant's setup capabilities
    // while the operator holds the setup capability, and nothing else:
    // `decide` rules it the same way.
    if let Some(operator) = scope.setup_operator().filter(|_| user == scope.user()) {
        let held = live_tenant(client, scope.tenant()).await?
            && Box::pin(effective_grants(client, operator))
                .await?
                .allowed
                .contains(bilibi_tenancy::SETUP);
        return Ok(Effective {
            allowed: vocabulary
                .capabilities
                .values()
                .filter(|cap| held && cap.definition.setup)
                .map(|cap| cap.definition.key)
                .collect(),
            ..Effective::default()
        });
    }
    let row = client
        .query_one(EFFECTIVE_SQL, &[&scope.tenant(), &user, &company, &without])
        .await?;
    if !row.get::<_, bool>(0) {
        return Ok(Effective::default());
    }
    let operator: bool = row.get(1);
    let grant_all: bool = row.get(2);
    let kind = if user == scope.user() {
        scope.actor().kind()
    } else {
        AccountKind::Staff
    };
    let mut denied: BTreeSet<String> = BTreeSet::new();
    let mut direct_reach: BTreeMap<String, Reach> = BTreeMap::new();
    let (keys, permits, reaches): (Vec<String>, Vec<bool>, Vec<String>) =
        (row.get(3), row.get(4), row.get(5));
    for ((key, is_allowed), reach) in keys.into_iter().zip(permits).zip(reaches) {
        if is_allowed {
            direct_reach.insert(key, Reach::parse(&reach).unwrap_or(Reach::All));
        } else {
            denied.insert(key);
        }
    }
    let allowed: BTreeSet<String> = direct_reach.keys().cloned().collect();
    // A company-bounded role counts only for a key that supports company
    // scope; its reach then counts as well. A key no tenant-wide role gives
    // has no tenant-wide rank.
    let (keys, wide_ranks, ranks): (Vec<String>, Vec<Option<i32>>, Vec<i32>) =
        (row.get(6), row.get(7), row.get(8));
    let roles: BTreeMap<String, Reach> = keys
        .into_iter()
        .zip(wide_ranks)
        .zip(ranks)
        .filter_map(|((key, wide), any)| {
            let scoped = vocabulary
                .capabilities
                .get(key.as_str())
                .is_some_and(|c| c.definition.company_scoped);
            let rank = if scoped { Some(any) } else { wide };
            rank.map(|rank| (key, Reach::from_rank(rank)))
        })
        .collect();
    let owner = if operator && user == scope.user() {
        match bilibi_tenancy::prove_owner(client.client(), scope).await {
            Ok(_) => true,
            Err(bilibi_database::Error::Forbidden | bilibi_database::Error::Unauthorized) => false,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    let effective: BTreeSet<&'static str> = vocabulary
        .capabilities
        .iter()
        .filter(|(key, owned)| {
            if denied.contains(**key) {
                return false;
            }
            match owned.definition.audience {
                crate::Audience::Owner => return owner,
                crate::Audience::PlatformOrOwner if owner => return true,
                _ => {}
            }
            owned.definition.admits(kind)
                && (operator || !owned.definition.is_platform())
                && ((grant_all && owned.definition.audience != crate::Audience::Portal)
                    || allowed.contains(**key)
                    || roles.contains_key(**key))
        })
        .map(|(key, _)| *key)
        .collect();
    // A direct allow's reach caps every role; else grant-all reaches all,
    // then the widest role.
    let reach = effective
        .iter()
        .filter(|key| vocabulary.capabilities[**key].definition.reach)
        .map(|key| {
            let reach = if let Some(direct) = direct_reach.get(*key) {
                *direct
            } else if grant_all
                && vocabulary.capabilities[*key].definition.audience != crate::Audience::Portal
            {
                Reach::All
            } else {
                roles.get(*key).copied().unwrap_or(Reach::All)
            };
            (*key, reach)
        })
        .collect();
    Ok(Effective {
        allowed: effective,
        direct_allowed: allowed,
        direct_denied: denied,
        grant_all,
        reach,
        operator,
        owner,
    })
}

/// Whether the actor holds everything `target` holds: every capability the
/// target holds tenant-wide, in the actor's current company and in each company
/// where the target has a company-bounded role, the actor holds there too, and a
/// target with a full-access role needs an actor with one. It is the rule
/// `Grants::validate_assignment` applies to giving a role. An owner that lets
/// one account set another's password or sign-in address, delete it or act as
/// it checks it first, so the account is not a way around that rule. A named
/// system principal compares its own grants and never covers a full-access
/// account. A key the actor holds with a reach narrower than all covers no
/// other account's grant of it. A read, not a decision: nothing is logged.
pub async fn holds_everything_of(
    client: &impl GenericClient,
    scope: &Scope,
    target: i64,
) -> Result<bool> {
    covers_account(client, scope, target, &BTreeSet::new()).await
}

/// Name, Person and recovery edits need no matching job rights when every
/// assignment is Staff or an explicitly ordinary system job. Otherwise keep
/// the full comparison outside Staff, including company and record reach.
pub async fn holds_owner_authority(
    client: &impl GenericClient,
    scope: &Scope,
    target: i64,
) -> Result<bool> {
    let vocabulary = crate::vocabulary()?;
    let mut staff = BTreeSet::new();
    let mut ordinary = true;
    // Check actual grant sources, never a global union of ordinary keys.
    // Include Staff for the existing baseline even if the target lacks it.
    // Direct allows and custom copies must not inherit a job's exemption.
    for row in client
        .query(
            "SELECT r.code, r.is_system AND NOT r.grant_all,
                ARRAY(SELECT c.capability FROM role_capabilities c
                      WHERE c.tenant_id=r.tenant_id AND c.role_id=r.id)
         FROM roles r WHERE r.tenant_id=$1 AND
            ((r.is_system AND r.code=$3) OR r.id IN
                (SELECT role_id FROM effective_principal_roles WHERE tenant_id=$1 AND user_id=$2))
         UNION ALL
         SELECT NULL, false, ARRAY[capability] FROM principal_capabilities
         WHERE tenant_id=$1 AND user_id=$2 AND is_allowed",
            &[&scope.tenant(), &target, &crate::STAFF_ROLE],
        )
        .await?
    {
        let code: Option<&str> = row.get(0);
        let system: bool = row.get(1);
        let keys: Vec<String> = row.get(2);
        match code {
            Some(crate::STAFF_ROLE) if system => staff.extend(keys),
            Some(job) if system && vocabulary.ordinary_jobs.contains(job) => {
                // A skipped reconciliation can leave obsolete grants installed.
                let declared = &vocabulary.roles[job].capabilities;
                ordinary &= keys.iter().all(|key| declared.contains(key.as_str()));
            }
            _ => ordinary = false,
        }
    }
    Ok(!ordinary && !covers_account(client, scope, target, &staff).await?)
}

async fn covers_account(
    client: &impl GenericClient,
    scope: &Scope,
    target: i64,
    exempt: &BTreeSet<String>,
) -> Result<bool> {
    let mut companies: BTreeSet<Option<i64>> = BTreeSet::new();
    companies.insert(None);
    companies.insert(scope.current_company().map(|id| id.get()));
    for row in client
        .query(
            "SELECT DISTINCT company_id FROM effective_principal_roles WHERE tenant_id=$1 AND user_id=$2 AND company_id IS NOT NULL",
            &[&scope.tenant(), &target],
        )
        .await?
    {
        companies.insert(Some(row.get::<_, i64>(0)));
    }
    let principal = match scope.principal() {
        Some(principal) => Some(effective_system(client, scope.tenant(), principal).await?),
        None => None,
    };
    for company in companies {
        let held = effective_capabilities_in_company(client, scope, target, company).await?;
        let actor = match &principal {
            Some(grants) => grants.clone(),
            None => effective_capabilities_in_company(client, scope, scope.user(), company).await?,
        };
        // Taking over an account hands over its records: a key the actor
        // reaches only partly (mine, my team's) never covers another
        // account's grant of it, whatever that account's reach (#683).
        if (held.grant_all && !actor.grant_all)
            || !held
                .allowed
                .iter()
                .all(|key| exempt.contains(*key) || actor.reach_of(key) == Some(Reach::All))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Live named-role eligibility, including provider-managed effective roles.
/// A grant-all capability never substitutes for membership in this role.
pub async fn has_effective_role(
    client: &impl GenericClient,
    scope: &Scope,
    role: i64,
    account: i64,
) -> Result<bool> {
    if role <= 0 || account <= 0 {
        return Ok(false);
    }
    Ok(client.query_one("SELECT EXISTS(SELECT 1 FROM authz_roles_for($1,$3,$4) WHERE tenant_id=$1 AND role_id=$2 AND user_id=$3)", &[&scope.tenant(),&role,&account,&scope.current_company().map(|id|id.get())]).await?.get(0))
}

/// Bounded role labels for an already-authorized owner policy editor. Reading
/// this list grants neither role administration nor effective membership.
#[derive(Clone, Debug)]
pub struct RoleChoice {
    pub id: i64,
    pub name: String,
}
pub async fn role_page(
    client: &impl GenericClient,
    scope: &Scope,
    after: i64,
    limit: i64,
) -> Result<Vec<RoleChoice>> {
    if !(1..=100).contains(&limit) || after < 0 {
        return Err(crate::Error::Invalid);
    }
    Ok(client
        .query(
            "SELECT id,name FROM roles WHERE tenant_id=$1 AND id>$2 ORDER BY id LIMIT $3",
            &[&scope.tenant(), &after, &limit],
        )
        .await?
        .iter()
        .map(|r| RoleChoice {
            id: r.get(0),
            name: r.get(1),
        })
        .collect())
}
