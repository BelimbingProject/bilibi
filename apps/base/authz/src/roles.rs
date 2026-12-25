//! Role administration read model: one tenant's authorization roles, searched,
//! sorted and paged in SQL, and one role's grants and holders.
//!
//! A system role is listed for its tenant; a custom role is listed when its
//! owning company is one the caller's organisation directory names, or when
//! it has none (a legacy role, labelled "Unowned"): the visible company ids come from
//! Tenancy's directory, so Base never joins Core's `companies`. Principals
//! are the user ids holding the role; Base does not join Core account names.
//! Callers must already hold the route's capability (`admin.authz.role.list`
//! or `.view`), which the host checks on every request and live event.
use crate::decision_logs::escape_like;
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ProofClient, Scope};
use tokio_postgres::{types::ToSql, GenericClient};

pub const LIST: &str = "admin.authz.role.list";
pub const VIEW: &str = "admin.authz.role.view";
pub const CREATE: &str = "admin.authz.role.create";
pub const CREATED_EVENT: &str = "authz.role.create";
pub const UPDATE: &str = "admin.authz.role.update";
pub const UPDATED_EVENT: &str = "authz.role.update";
pub const DELETE: &str = "admin.authz.role.delete";
pub const DELETED_EVENT: &str = "authz.role.delete";
pub const MAX_SEARCH: usize = 200;
pub const MAX_PAGE_SIZE: u64 = 300;

/// Sortable columns, each followed by `id` so equal values page stably.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sort {
    Name,
    Code,
    IsSystem,
    CreatedAt,
}
impl Sort {
    pub fn parse(key: &str) -> Option<Self> {
        Some(match key {
            "name" => Self::Name,
            "code" => Self::Code,
            "is_system" => Self::IsSystem,
            "created_at" => Self::CreatedAt,
            _ => return None,
        })
    }
    /// Fixed SQL, never derived from request text.
    fn column(self) -> &'static str {
        match self {
            Self::Name => "lower(r.name)",
            Self::Code => "r.code",
            Self::IsSystem => "r.is_system",
            Self::CreatedAt => "r.created_at",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Query {
    pub search: String,
    pub sort: Sort,
    pub descending: bool,
    /// One-based.
    pub page: u64,
    pub page_size: u64,
}

#[derive(Clone, Debug)]
pub struct RoleSummary {
    pub id: i64,
    /// The owning company of a custom role; `None` for system roles and for
    /// custom roles created before ownership was bound (K15).
    pub company_id: Option<i64>,
    pub name: String,
    /// Legacy roles may have no code. Built-in roles use their contributed code.
    pub code: Option<String>,
    pub description: String,
    pub is_system: bool,
    pub grant_all: bool,
    pub capability_count: i64,
    pub principal_count: i64,
}

pub struct RolePage {
    pub entries: Vec<RoleSummary>,
    pub total_entries: u64,
}

/// One capability a role gives, and how far it reaches (#683).
#[derive(Clone, Debug)]
pub struct Granted {
    pub key: String,
    pub reach: crate::Reach,
}
pub struct RoleDetails {
    pub role: RoleSummary,
    /// The capabilities stored on the role, by key.
    pub capabilities: Vec<Granted>,
    /// User ids holding the role, ascending.
    pub principals: Vec<i64>,
}

pub(crate) const SUMMARY: &str = "r.id,r.name,r.code,r.description,r.is_system,r.grant_all,r.company_id,\
 (SELECT count(*) FROM role_capabilities c WHERE c.tenant_id=r.tenant_id AND c.role_id=r.id),\
 (SELECT count(DISTINCT user_id) FROM effective_principal_roles p WHERE p.tenant_id=r.tenant_id AND p.role_id=r.id)";

pub(crate) fn summary(row: &tokio_postgres::Row) -> RoleSummary {
    RoleSummary {
        id: row.get(0),
        name: row.get(1),
        code: row.get(2),
        description: row.get(3),
        is_system: row.get(4),
        grant_all: row.get(5),
        capability_count: row.get(7),
        principal_count: row.get(8),
        company_id: row.get(6),
    }
}
/// Unowned or owned by a visible company.
const VISIBLE: &str = "(r.company_id IS NULL OR r.company_id = ANY($2))";

/// One page of the tenant's roles. An out-of-range page returns no entries
/// with the real total, so the caller can land on the last page.
pub async fn list(
    client: &impl GenericClient,
    scope: &Scope,
    companies: &[i64],
    query: &Query,
) -> Result<RolePage> {
    let search = query.search.trim();
    if search.len() > MAX_SEARCH
        || query.page == 0
        || query.page_size == 0
        || query.page_size > MAX_PAGE_SIZE
    {
        return Err(Error::Invalid);
    }
    let tenant = scope.tenant();
    let pattern = format!("%{}%", escape_like(search));
    let mut filter = format!("r.tenant_id=$1 AND {VISIBLE}");
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&tenant, &companies];
    if !search.is_empty() {
        params.push(&pattern);
        filter.push_str(" AND (r.name ILIKE $3 OR r.code ILIKE $3 OR r.description ILIKE $3)");
    }
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM roles r WHERE {filter}"),
            &params,
        )
        .await?
        .get(0);
    let direction = if query.descending { "DESC" } else { "ASC" };
    let limit = i64::try_from(query.page_size).map_err(|_| Error::Invalid)?;
    let offset = i64::try_from((query.page - 1).saturating_mul(query.page_size))
        .map_err(|_| Error::Invalid)?;
    params.push(&limit);
    params.push(&offset);
    let rows = client
        .query(
            &format!(
                "SELECT {SUMMARY} FROM roles r WHERE {filter} ORDER BY {column} {direction} NULLS LAST, r.id {direction} LIMIT ${l} OFFSET ${o}",
                column = query.sort.column(),
                l = params.len() - 1,
                o = params.len(),
            ),
            &params,
        )
        .await?;
    Ok(RolePage {
        entries: rows.iter().map(summary).collect(),
        total_entries: u64::try_from(total).unwrap_or(0),
    })
}

/// The roles assigned to one account of this tenant, by name. A read for the screen that administers
/// the account; the caller authorizes that screen.
pub async fn assigned(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
) -> Result<Vec<RoleSummary>> {
    let tenant = scope.tenant();
    let rows = client
        .query(
            &format!("SELECT DISTINCT {SUMMARY} FROM roles r JOIN effective_principal_roles p ON p.tenant_id=r.tenant_id AND p.role_id=r.id WHERE r.tenant_id=$1 AND p.user_id=$2 ORDER BY r.name, r.id"),
            &[&tenant, &user],
        )
        .await?;
    Ok(rows.iter().map(summary).collect())
}

/// One durable manual assignment, including future and expired engagements.
/// This is an administration read; it grants no effective role membership.
#[derive(Clone, Debug)]
pub struct RoleAssignment {
    pub role: RoleSummary,
    pub bounds: crate::grants::Assignment,
    pub effective: bool,
}
pub async fn assignments(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
) -> Result<Vec<RoleAssignment>> {
    let rows = client.query(&format!("SELECT {SUMMARY},p.company_id,p.valid_from::text,p.valid_until::text,p.purpose,(NOT r.requires_engagement OR (p.company_id IS NOT NULL AND length(trim(p.purpose)) > 0)) AND (p.valid_from IS NULL OR p.valid_from <= base_company_today(p.tenant_id,p.company_id)) AND (p.valid_until IS NULL OR p.valid_until >= base_company_today(p.tenant_id,p.company_id)) FROM principal_roles p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=$1 AND p.user_id=$2 ORDER BY r.name,r.id,p.company_id NULLS FIRST"), &[&scope.tenant(),&user]).await?;
    Ok(rows
        .iter()
        .map(|row| RoleAssignment {
            role: summary(row),
            bounds: crate::grants::Assignment {
                company_id: row.get(9),
                valid_from: row.get(10),
                valid_until: row.get(11),
                purpose: row.get(12),
            },
            effective: row.get(13),
        })
        .collect())
}
/// Provider memberships are independent of manual assignments. Keep them
/// visible even when the same role also has an expired manual assignment.
pub async fn provider_assignments(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
) -> Result<Vec<RoleSummary>> {
    let rows = client.query(&format!("SELECT DISTINCT {SUMMARY} FROM roles r JOIN authz_identity_roles p ON p.tenant_id=r.tenant_id AND p.role_id=r.id WHERE p.tenant_id=$1 AND p.user_id=$2 ORDER BY r.name,r.id"), &[&scope.tenant(),&user]).await?;
    Ok(rows.iter().map(summary).collect())
}
/// A role one account holds because it belongs to a group (a Core team)
/// that carries it: "via team Line 2 crew".
#[derive(Clone, Debug)]
pub struct GroupAssignment {
    pub role: RoleSummary,
    /// The group owner's noun ("team").
    pub source: String,
    pub group_id: i64,
    /// The group's name as its owner last recorded it.
    pub label: String,
    /// The group's company: the role applies there only. `None` is tenant-wide.
    pub company_id: Option<i64>,
}
/// The roles an account holds through its groups, one row per group and role.
/// Like [`provider_assignments`], kept apart from manual assignments; the
/// caller decides whether the reader may see each group's name.
pub async fn group_assignments(
    client: &impl GenericClient,
    scope: &Scope,
    user: i64,
) -> Result<Vec<GroupAssignment>> {
    let rows = client.query(&format!("SELECT {SUMMARY},o.source,o.group_id,o.label,o.company_id FROM authz_group_members m JOIN authz_groups o ON o.tenant_id=m.tenant_id AND o.source=m.source AND o.group_id=m.group_id JOIN authz_group_roles g ON g.tenant_id=m.tenant_id AND g.source=m.source AND g.group_id=m.group_id JOIN roles r ON r.tenant_id=g.tenant_id AND r.id=g.role_id WHERE m.tenant_id=$1 AND m.user_id=$2 AND NOT r.grant_all AND NOT r.requires_engagement ORDER BY r.name,r.id,o.label,o.group_id"), &[&scope.tenant(),&user]).await?;
    Ok(rows
        .iter()
        .map(|row| GroupAssignment {
            role: summary(row),
            source: row.get(9),
            group_id: row.get(10),
            label: row.get(11),
            company_id: row.get(12),
        })
        .collect())
}
/// The capabilities each listed role grants and how far each reaches, keyed
/// by role id, for the escalation guard an assigning screen applies (a role
/// is grantable only by an actor holding everything it grants at least as
/// far, [`crate::Effective::reaches`]). A grant-all role has `grant_all`.
pub async fn grants_of(
    client: &impl GenericClient,
    scope: &Scope,
    roles: &[i64],
) -> Result<std::collections::BTreeMap<i64, (bool, Vec<(String, crate::Reach)>)>> {
    let tenant = scope.tenant();
    let rows = client
        .query(
            "SELECT r.id, r.grant_all, COALESCE(array_agg(c.capability ORDER BY c.capability) FILTER (WHERE c.capability IS NOT NULL), '{}'), COALESCE(array_agg(c.reach ORDER BY c.capability) FILTER (WHERE c.capability IS NOT NULL), '{}') FROM roles r LEFT JOIN role_capabilities c ON c.tenant_id=r.tenant_id AND c.role_id=r.id WHERE r.tenant_id=$1 AND r.id=ANY($2) GROUP BY r.id, r.grant_all",
            &[&tenant, &roles],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let keys = row
                .get::<_, Vec<String>>(2)
                .into_iter()
                .zip(row.get::<_, Vec<String>>(3))
                .map(|(key, reach)| {
                    let reach = crate::Reach::parse(&reach).unwrap_or(crate::Reach::All);
                    (key, reach)
                })
                .collect();
            (row.get::<_, i64>(0), (row.get::<_, bool>(1), keys))
        })
        .collect())
}

/// The listed roles `scope`'s actor may give tenant-wide: none without
/// [`UPDATE`]; for a platform operator on this tenant's setup (ADR 36), any
/// full-access role or non-empty role whose capabilities are all staff ones;
/// otherwise one that grants everything needs a grant-all actor, any other
/// one an actor holding each of its grants tenant-wide at least as far
/// ([`grants_of`]). A role the actor holds in one company only does not
/// count. Assigning still rechecks this.
pub async fn grantable(
    client: &impl GenericClient,
    scope: &Scope,
    roles: &[i64],
) -> Result<std::collections::BTreeSet<i64>> {
    if !crate::decide(client, scope, UPDATE).await?.allowed {
        return Ok(std::collections::BTreeSet::new());
    }
    let grants = grants_of(client, scope, roles).await?;
    if scope.setup_operator().is_some() {
        let vocabulary = crate::vocabulary()?;
        return Ok(grants
            .into_iter()
            .filter(|(_, (grant_all, capabilities))| {
                *grant_all
                    || (!capabilities.is_empty()
                        && capabilities.iter().all(|(key, _)| {
                            vocabulary
                                .capabilities
                                .get(key.as_str())
                                .is_some_and(|cap| {
                                    cap.definition.audience != crate::Audience::Portal
                                })
                        }))
            })
            .map(|(id, _)| id)
            .collect());
    }
    let actor = crate::effective_capabilities_in_company(client, scope, scope.user(), None).await?;
    Ok(grants
        .into_iter()
        .filter(|(_, (grant_all, capabilities))| {
            if *grant_all {
                actor.grant_all
            } else {
                capabilities
                    .iter()
                    .all(|(key, reach)| actor.may_give(key, *reach))
            }
        })
        .map(|(id, _)| id)
        .collect())
}

/// One role of this tenant. Another tenant's id and a missing id are the same
/// `None`, so the answer never confirms that a role exists elsewhere.
pub async fn get(
    client: &impl GenericClient,
    scope: &Scope,
    companies: &[i64],
    id: i64,
) -> Result<Option<RoleDetails>> {
    let tenant = scope.tenant();
    let Some(row) = client
        .query_opt(
            &format!(
                "SELECT {SUMMARY} FROM roles r WHERE r.tenant_id=$1 AND {VISIBLE} AND r.id=$3"
            ),
            &[&tenant, &companies, &id],
        )
        .await?
    else {
        return Ok(None);
    };
    let capabilities = client
        .query(
            "SELECT capability,reach FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 ORDER BY capability",
            &[&tenant, &id],
        )
        .await?
        .iter()
        .map(|row| Granted {
            key: row.get(0),
            reach: crate::Reach::parse(row.get(1)).unwrap_or(crate::Reach::All),
        })
        .collect();
    let principals = client
        .query(
            "SELECT DISTINCT user_id FROM effective_principal_roles WHERE tenant_id=$1 AND role_id=$2 ORDER BY user_id",
            &[&tenant, &id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    Ok(Some(RoleDetails {
        role: summary(&row),
        capabilities,
        principals,
    }))
}

/// A new custom role as the create form submits it, already trimmed. The
/// owning company is required; it is an id the
/// write reproves as a live, unarchived company of the actor's tenant.
#[derive(Clone, Debug, Default)]
pub struct NewRole {
    pub company_id: Option<i64>,
    pub name: String,
    pub code: String,
    pub description: String,
}

/// Field errors, keyed by form field.
#[derive(Clone, Debug, Default)]
pub struct RoleErrors {
    pub company_id: Vec<String>,
    pub name: Vec<String>,
    pub code: Vec<String>,
    pub description: Vec<String>,
}
impl RoleErrors {
    pub fn is_empty(&self) -> bool {
        self.company_id.is_empty()
            && self.name.is_empty()
            && self.code.is_empty()
            && self.description.is_empty()
    }
}

/// The code a role's name suggests: lowercase ASCII words joined by
/// underscores. The Roles page fills it in until the person edits it, and an
/// agent's create uses it when no code is given.
pub fn suggested_code(name: &str) -> String {
    let code = name
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>();
    code.split('_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// The source's `form_changeset`: required company/name/code, length bounds
/// and the code alphabet. Uniqueness and the company's standing are the
/// write's to decide.
pub fn validate(role: &NewRole) -> RoleErrors {
    let mut errors = RoleErrors::default();
    if role.company_id.is_none_or(|id| id <= 0) {
        errors.company_id.push("can't be blank".into());
    }
    let edit = validate_edit(&role.name, &role.description);
    errors.name = edit.name;
    errors.description = edit.description;
    if role.code.is_empty() {
        errors.code.push("can't be blank".into());
    } else if role.code.chars().count() > 255 {
        errors
            .code
            .push("should be at most 255 character(s)".into());
    } else if !role
        .code
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        errors
            .code
            .push("may use only lowercase letters, digits and underscores".into());
    }
    errors
}

/// The label and description bounds of [`validate`], for an edit of a role
/// that already exists. Uniqueness is the write's to decide.
pub fn validate_edit(name: &str, description: &str) -> RoleErrors {
    let mut errors = RoleErrors::default();
    if name.is_empty() {
        errors.name.push("can't be blank".into());
    } else if name.chars().count() > 255 {
        errors
            .name
            .push("should be at most 255 character(s)".into());
    }
    if description.chars().count() > 1_000 {
        errors
            .description
            .push("should be at most 1000 character(s)".into());
    }
    errors
}

/// Whether anyone holds `role` or may be given it without another step: a
/// user (direct, invited or by a sign-in provider), a team, or a sign-in
/// provider's policy that gives it on the next sign-in.
pub async fn held(client: &impl GenericClient, scope: &Scope, role: i64) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM principal_roles WHERE tenant_id=$1 AND role_id=$2) \
             OR EXISTS(SELECT 1 FROM authz_identity_roles WHERE tenant_id=$1 AND role_id=$2) \
             OR EXISTS(SELECT 1 FROM authz_group_roles WHERE tenant_id=$1 AND role_id=$2) \
             OR EXISTS(SELECT 1 FROM authz_identity_policies WHERE tenant_id=$1 AND $2 = ANY(role_ids))",
            &[&scope.tenant(), &role],
        )
        .await?
        .get(0))
}

/// What other than people names `role`: a shared list view, a shared report or
/// a report subscription. Those tables belong to other modules and reference
/// roles, so they are read by name and skipped when not installed. The refusal
/// that says what to stop first, or `None`.
pub async fn shared_use(
    client: &impl GenericClient,
    scope: &Scope,
    role: i64,
) -> Result<Option<&'static str>> {
    const USES: [(&str, &str); 3] = [
        (
            "base_grid_shared_view_roles",
            "A shared list view still uses this role. Stop sharing it with this role first.",
        ),
        (
            "base_report_shares",
            "A shared report still uses this role. Stop sharing it with this role first.",
        ),
        (
            "base_report_subscription_roles",
            "A report subscription still uses this role. Remove the role from it first.",
        ),
    ];
    for (table, message) in USES {
        let installed: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
            .await?
            .get(0);
        if !installed {
            continue;
        }
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE tenant_id=$1 AND role_id=$2)");
        let used: bool = client
            .query_one(&sql, &[&scope.tenant(), &role])
            .await?
            .get(0);
        if used {
            return Ok(Some(message));
        }
    }
    Ok(None)
}

/// One tenant role with a stable code, for tenant policy settings keyed by role code.
#[derive(Clone, Debug)]
pub struct CodedRole {
    pub id: i64,
    pub name: String,
    pub code: String,
    pub is_system: bool,
    pub company_id: Option<i64>,
}

/// Every role in `scope.tenant()` that carries a stable code (built-in and
/// custom), built-in roles first then alphabetical by label. Callers must
/// authorize the policy screen or operation that displays or edits them.
pub async fn coded_roles(client: &impl GenericClient, scope: &Scope) -> Result<Vec<CodedRole>> {
    let rows = client
        .query(
            "SELECT id, name, code, is_system, company_id FROM roles WHERE tenant_id=$1 AND code IS NOT NULL ORDER BY is_system DESC, lower(name), id",
            &[&scope.tenant()],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| CodedRole {
            id: row.get(0),
            name: row.get(1),
            code: row.get(2),
            is_system: row.get(3),
            company_id: row.get(4),
        })
        .collect())
}

/// Active roles currently held by `scope.user()` in `scope.tenant()` and
/// `scope.current_company()`, evaluated via `authz_roles_for`.
#[derive(Clone, Debug, Default)]
pub struct ActiveRoleCodes {
    pub codes: Vec<String>,
    /// True when the account holds at least one active role whose `code` is NULL.
    pub has_uncoded: bool,
    /// True when the account holds at least one active role (coded or uncoded).
    pub any: bool,
}

/// Reads the live active role codes of `scope.user()` in `scope.tenant()` (both
/// tenant-wide roles and roles scoped to `scope.current_company()`, including
/// provider and group roles and respecting engagement/validity bounds).
pub async fn active_role_codes(client: &dyn ProofClient, scope: &Scope) -> Result<ActiveRoleCodes> {
    let company = scope.current_company().map(|id| id.get());
    let Some(row) = client
        .query_opt(
            "SELECT COALESCE(array_agg(DISTINCT r.code) FILTER (WHERE r.code IS NOT NULL), '{}'::text[]), COALESCE(bool_or(r.code IS NULL), false), COUNT(*) > 0 FROM authz_roles_for($1, $2, $3) p JOIN roles r ON r.tenant_id = p.tenant_id AND r.id = p.role_id WHERE p.tenant_id = $1 AND p.user_id = $2",
            &[&scope.tenant(), &scope.user(), &company],
        )
        .await?
    else {
        return Ok(ActiveRoleCodes::default());
    };
    Ok(ActiveRoleCodes {
        codes: row.get(0),
        has_uncoded: row.get(1),
        any: row.get(2),
    })
}

/// Live role names in `scope.tenant()` for the given role IDs. Deleted or
/// cross-tenant IDs are omitted.
pub async fn names_by_ids(
    client: &impl GenericClient,
    scope: &Scope,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    Ok(client
        .query(
            "SELECT id, name FROM roles WHERE tenant_id=$1 AND id = ANY($2)",
            &[&scope.tenant(), &ids],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// IDs of live roles in `scope.tenant()` whose name or code matches `search`.
pub async fn search_ids(
    client: &impl GenericClient,
    scope: &Scope,
    search: &str,
    limit: i64,
) -> Result<Vec<i64>> {
    let search = search.trim();
    if search.is_empty() || search.len() > MAX_SEARCH || !(1..=2000).contains(&limit) {
        return Ok(Vec::new());
    }
    let pattern = format!("%{}%", escape_like(search));
    Ok(client
        .query(
            "SELECT id FROM roles WHERE tenant_id=$1 AND (name ILIKE $2 OR coalesce(code, '') ILIKE $2) ORDER BY id LIMIT $3",
            &[&scope.tenant(), &pattern, &limit],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}
