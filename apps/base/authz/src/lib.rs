//! Live authorization, immutable contributed vocabulary, and field withholding.
mod answers;
pub mod capabilities;
mod capabilities_web;
mod capability_names;
pub mod decision_logs;
mod effective;
pub mod field_catalog;
pub mod fields;
pub mod grants;
mod page_writer;
mod reach;
pub use page_writer::{PageWrite, PageWriteError, PageWriter, PageWriterBinding};
pub mod restrictions;
mod restrictions_web;
mod role_page;
pub mod roles;
mod roles_web;
mod setup;
mod staff;
mod staff_roles;
mod step_up;
mod step_up_web;
pub mod vocabulary;
mod web;
use bilibi_database::{Error, Result};
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, Scope};
pub use effective::{
    companies_holding_any, companies_reaching, effective_capabilities,
    effective_capabilities_in_company, effective_capabilities_of, effective_grants,
    effective_grants_in_company, effective_system, has_effective_role, holder_page, holders,
    holds_any_in_companies, holds_everything_of, holds_owner_authority, keys_held_in_companies,
    keys_reaching, reaches_any_in_companies, role_page, system_default, Effective, RoleChoice,
};
pub use reach::{reach_admits, reach_proof, Reach, TEAM_SOURCE};
pub use setup::{BUSINESS_DATA, OPERATOR_SETUP};
pub use staff_roles::{filter_staff_role_ids, staff_roles};
use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};
use tokio_postgres::{types::ToSql, GenericClient, Row};
pub use vocabulary::{
    Audience, CapabilityDefinition, EngagementRole, OfferedCapabilities, OptionalCapabilities,
    RoleDefinition, SystemPrincipalDefinition, Vocabulary, VocabularyContribution,
    ENGAGEMENT_ROLES, OFFERED_CAPABILITIES, OPTIONAL_CAPABILITIES, STAFF_ROLE, VOCABULARY,
};

/// Immutable deployment snapshot. Database grants and
/// restrictions are not part of it: a page load reads them once, a write always.
/// Never call this from a contribution validator: catalog discovery runs every
/// validator while this snapshot initializes, so the call deadlocks. Prove
/// capability references in a service factory instead.
pub fn vocabulary() -> Result<&'static Vocabulary> {
    static SNAPSHOT: OnceLock<bilibi_module_registry::Result<Vocabulary>> = OnceLock::new();
    SNAPSHOT
        .get_or_init(Vocabulary::from_inventory)
        .as_ref()
        .map_err(|_| Error::Internal)
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decision {
    pub allowed: bool,
    pub reason: &'static str,
}
impl Decision {
    fn allow(reason: &'static str) -> Self {
        Self {
            allowed: true,
            reason,
        }
    }
    fn deny(reason: &'static str) -> Self {
        Self {
            allowed: false,
            reason,
        }
    }
    pub fn require(self) -> Result<()> {
        if self.allowed {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}
pub async fn authorize_key(client: &impl GenericClient, scope: &Scope, key: &str) -> Result<()> {
    decide(client, scope, key).await?.require()
}
/// A portal facade's capability check (ADR 16): `key` must be a portal
/// capability, so a Domain cannot ask a customer for a staff key by mistake;
/// then it is decided and logged as [`authorize_key`] decides it.
pub async fn authorize_portal(
    client: &impl GenericClient,
    portal: &bilibi_tenancy::PortalScope,
    key: &str,
) -> Result<()> {
    let audience = vocabulary()?
        .capabilities
        .get(key)
        .map(|owned| owned.definition.audience);
    if audience != Some(Audience::Portal) {
        return Err(Error::Invalid);
    }
    authorize_key(client, portal.scope(), key).await
}
/// Opens for any one of `keys` (a route or menu entry that serves a combined
/// page, `Access::AnyOf`). Candidates come from the live effective set, which
/// already drops direct denies, so a key the account does not hold writes no
/// denial row while another key opens the page; each candidate is then
/// decided (and logged) like [`authorize_key`]. When none is held the first
/// key is decided once, so a refusal leaves one denial row. An empty list or
/// an empty or oversized key is `Invalid`.
pub async fn authorize_any(
    client: &impl GenericClient,
    scope: &Scope,
    keys: &[&str],
) -> Result<()> {
    if keys.is_empty() || keys.iter().any(|key| key.is_empty() || key.len() > 200) {
        return Err(Error::Invalid);
    }
    let held = effective_capabilities(client, scope).await?;
    for key in keys.iter().filter(|key| held.contains(**key)) {
        if decide(client, scope, key).await?.allowed {
            return Ok(());
        }
    }
    authorize_key(client, scope, keys[0]).await?;
    Err(Error::Forbidden)
}
/// Unknown keys, invalid live tenants, a capability outside the actor's
/// audience (ADR 16: a customer holds only portal capabilities, staff never
/// one) and non-operator platform requests deny before any grants (including
/// grant_all) can take effect. Denials are logged.
pub async fn decide(client: &impl GenericClient, scope: &Scope, key: &str) -> Result<Decision> {
    decide_in_company(
        client,
        scope,
        key,
        scope.current_company().map(|id| id.get()),
    )
    .await
}
/// Explicit target for an owner whose records belong to a company. This does
/// not prove a desk or the company's existence; Core Company adds those checks.
pub async fn decide_in_company(
    client: &impl GenericClient,
    scope: &Scope,
    key: &str,
    company: Option<i64>,
) -> Result<Decision> {
    if key.is_empty() || key.len() > 200 {
        return Err(Error::Invalid);
    }
    // A named system principal's scope (SP1) is decided by its name: the
    // declaration and the durable tenant grant, never roles or grant-all.
    if let Some(principal) = scope.principal() {
        return system_decision(client, scope.tenant(), Some(principal), key).await;
    }
    let (decision, via) = user_decision_proof(client.client(), scope, key, company, false).await?;
    answers::log(client.client(), scope, key, company, decision, via).await?;
    Ok(decision)
}
/// `decide` for an owner adapter that holds only Tenancy's sealed proof
/// connection (`OrganisationDirectory`, Media `SubjectOwner`, Artifacts
/// `Owner`): the same vocabulary, tenant, operator and deny-wins rules, the
/// same decision log, on the caller's connection or transaction.
pub async fn decide_proof(client: &dyn ProofClient, scope: &Scope, key: &str) -> Result<Decision> {
    decide_company_proof(
        client,
        scope,
        key,
        scope.current_company().map(|id| id.get()),
    )
    .await
}
/// Target-aware logged decision on the owner's connection.
pub async fn decide_company_proof(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
    company: Option<i64>,
) -> Result<Decision> {
    if key.is_empty() || key.len() > 200 {
        return Err(Error::Invalid);
    }
    if let Some(principal) = scope.principal() {
        return system_decision(&Proof(client), scope.tenant(), Some(principal), key).await;
    }
    let (decision, via) = user_decision_proof(client, scope, key, company, false).await?;
    answers::log(client, scope, key, company, decision, via).await?;
    Ok(decision)
}
/// Whether a page may display an action, without writing a decision log row.
/// Actions must still authorize through `authorize_key` at the point of use.
pub async fn holds(client: &impl GenericClient, scope: &Scope, key: &str) -> Result<bool> {
    holds_proof(client.client(), scope, key).await
}
/// Whether an account holds `key`, decided as `decide_proof` does but never
/// logged: for display and for the reach checks that run on every page and
/// every authentication, where a logged row per call would flood the decision
/// log. An operation still decides with `decide_proof` or `authorize_proof`. A
/// named principal's scope is not decided here and holds nothing.
pub async fn holds_proof(client: &dyn ProofClient, scope: &Scope, key: &str) -> Result<bool> {
    if key.is_empty() || key.len() > 200 {
        return Err(Error::Invalid);
    }
    if scope.principal().is_some() {
        return Ok(false);
    }
    Ok(user_decision_proof(
        client,
        scope,
        key,
        scope.current_company().map(|id| id.get()),
        false,
    )
    .await?
    .0
    .allowed)
}
async fn user_decision_proof(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
    company: Option<i64>,
    include_bound_roles: bool,
) -> Result<(Decision, Option<String>)> {
    let judged = user_judgement(client, scope, key, company, include_bound_roles).await?;
    Ok((judged.decision, judged.via))
}
/// One live user decision and the reach it carries.
#[derive(Clone)]
pub(crate) struct Judged {
    pub(crate) decision: Decision,
    /// The group a role came from, for the decision log.
    pub(crate) via: Option<String>,
    /// How far an allow reaches (`All` for a key without reach, or a deny).
    pub(crate) reach: Reach,
}
/// One live user decision on either database connection shape. An
/// impersonated scope is the intersection of the viewed account and the
/// operator for the same company. A direct deny on either account therefore
/// wins, even when the other account has a direct allow or grant-all role.
/// The text beside the decision names the group a role came from ("team Line
/// 2 crew") when only a group role allowed it, for the decision log. The
/// reach is the widest of the grants that allow it; while impersonating, a
/// key that supports reach is refused unless the operator reaches all of it
/// (`denied_impersonation_reach`): the viewed account's records are not the
/// operator's own or team's.
///
/// A page load decides one key in one company once ([`Scope::remembered`]).
pub(crate) async fn user_judgement(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
    company: Option<i64>,
    include_bound_roles: bool,
) -> Result<Judged> {
    // A company-bound role grants a tenant key only when the caller names that
    // company (`authorize_company_proof`). A desk, `decide` and
    // `decide_in_company` still see it for a company-scoped key.
    let company = if include_bound_roles {
        company
    } else {
        let known = vocabulary()?.capabilities.get(key);
        company.filter(|_| known.is_some_and(|cap| cap.definition.company_scoped))
    };
    let question = answers::Judgement {
        key: key.to_owned(),
        company,
    };
    scope
        .remembered(question, judge_now(client, scope, key, company))
        .await
}
async fn judge_now(
    client: &dyn ProofClient,
    scope: &Scope,
    key: &str,
    company: Option<i64>,
) -> Result<Judged> {
    let denied = |reason| Judged {
        decision: Decision::deny(reason),
        via: None,
        reach: Reach::All,
    };
    if let Some(operator) = scope.setup_operator() {
        return setup::judgement(client, scope, operator, key).await;
    }
    Ok(match vocabulary()?.capabilities.get(key) {
        None => denied("denied_unknown_capability"),
        Some(cap) => {
            let row = client
                .query_opt(
                    GRANTS_SQL,
                    &[&scope.tenant(), &scope.user(), &key, &company],
                )
                .await?
                .ok_or(Error::Internal)?;
            let (live, operator): (bool, bool) = (row.get(6), row.get(7));
            if !live {
                denied("denied_invalid_actor_context")
            } else if !cap.definition.admits(scope.actor().kind()) {
                denied("denied_audience")
            } else if cap.definition.is_platform() && !operator {
                denied("denied_platform_scope")
            } else {
                let portal = cap.definition.audience == Audience::Portal;
                let viewed = judge(&row, portal, cap.definition.reach);
                match scope.impersonator() {
                    None if cap.definition.audience == Audience::Owner
                        || (cap.definition.audience == Audience::PlatformOrOwner
                            && !viewed.decision.allowed) =>
                    {
                        if viewed.decision.reason == "denied_explicitly" {
                            viewed
                        } else {
                            match bilibi_tenancy::prove_owner(client, scope).await {
                                Ok(_) => Judged {
                                    decision: Decision::allow("installation_owner"),
                                    via: None,
                                    reach: Reach::All,
                                },
                                Err(Error::Forbidden | Error::Unauthorized)
                                    if cap.definition.audience == Audience::Owner =>
                                {
                                    denied("denied_owner_standing")
                                }
                                Err(Error::Forbidden | Error::Unauthorized) => viewed,
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    Some(_) if cap.definition.audience == Audience::Owner => {
                        denied("denied_owner_standing")
                    }
                    None => viewed,
                    Some(impersonator) => {
                        let row = client
                            .query_opt(
                                GRANTS_SQL,
                                &[&scope.tenant(), &impersonator.user(), &key, &company],
                            )
                            .await?
                            .ok_or(Error::Internal)?;
                        let operator = judge(&row, portal, cap.definition.reach);
                        let decision = intersection(viewed.decision, operator.decision);
                        if decision.allowed && operator.reach != Reach::All {
                            denied("denied_impersonation_reach")
                        } else {
                            let via = (decision.reason == GROUP_ROLE)
                                .then(|| viewed.via.or(operator.via))
                                .flatten();
                            Judged {
                                decision,
                                via,
                                reach: viewed.reach,
                            }
                        }
                    }
                }
            }
        }
    })
}
/// A company owner calls this before reading or changing that company's records.
pub async fn authorize_company_proof(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
    key: &str,
) -> Result<()> {
    if company <= 0 {
        return Err(Error::Invalid);
    }
    if key.is_empty() || key.len() > 200 {
        return Err(Error::Invalid);
    }
    if let Some(principal) = scope.principal() {
        return system_decision(&Proof(client), scope.tenant(), Some(principal), key)
            .await?
            .require();
    }
    let (decision, via) = user_decision_proof(client, scope, key, Some(company), true).await?;
    answers::log(client, scope, key, Some(company), decision, via).await?;
    decision.require()
}
/// `authorize_key` on a sealed proof connection.
pub async fn authorize_proof(client: &dyn ProofClient, scope: &Scope, key: &str) -> Result<()> {
    decide_proof(client, scope, key).await?.require()
}
const LIVE_TENANT_SQL: &str =
    "SELECT id FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL";
const OPERATOR_SQL: &str = "SELECT o.tenant_id FROM platform_operator o JOIN tenants t ON t.id=o.tenant_id WHERE o.singleton AND o.tenant_id=$1 AND t.status='active' AND t.deleted_at IS NULL";
/// Everything one user decision reads, in one statement: the direct deny, the
/// direct allow's reach, grant-all, a role grant, the group that gives one,
/// the widest role reach (`judge` reads these six), then whether the tenant is
/// live and whether it is the platform operator's.
const GRANTS_SQL: &str = "\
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
const SYSTEM_GRANT_SQL: &str = "SELECT is_allowed FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3";
async fn system_grant_admissible(
    client: &dyn ProofClient,
    tenant: i64,
    principal: &str,
    key: &str,
) -> Result<bool> {
    if principal.is_empty() || key.is_empty() || key.len() > 200 {
        return Ok(false);
    }
    let vocab = vocabulary()?;
    let Some(registered) = vocab.capabilities.get(key) else {
        return Ok(false);
    };
    if !vocab
        .system_principals
        .get(principal)
        .is_some_and(|declared| declared.capabilities.contains(&key))
    {
        return Ok(false);
    }
    if matches!(
        registered.definition.audience,
        Audience::Portal | Audience::Owner
    ) {
        return Ok(false);
    }
    if client
        .query_opt(LIVE_TENANT_SQL, &[&tenant])
        .await?
        .is_none()
    {
        return Ok(false);
    }
    if registered.definition.is_platform()
        && client.query_opt(OPERATOR_SQL, &[&tenant]).await?.is_none()
    {
        return Ok(false);
    }
    Ok(true)
}
/// Whether an allowing grant for `principal` names `company`. An empty list,
/// a deny, a missing row, an undeclared principal/capability and an inactive
/// tenant name no company: the capability decision is unchanged, and a filing path that requires a named company refuses. The
/// principal's own tenant only; `company` is an id in that tenant.
pub async fn system_grant_names_company(
    client: &dyn ProofClient,
    tenant: i64,
    principal: &str,
    key: &str,
    company: i64,
) -> Result<bool> {
    if company <= 0 || !system_grant_admissible(client, tenant, principal, key).await? {
        return Ok(false);
    }
    Ok(client
        .query_opt(
            "SELECT 1 FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3 AND is_allowed AND $4 = ANY(company_ids)",
            &[&tenant, &principal, &key, &company],
        )
        .await?
        .is_some())
}
/// The companies an allowing grant names, or none when the row is missing,
/// denied, undeclared, in an inactive tenant, or names no company.
pub async fn system_grant_companies(
    client: &dyn ProofClient,
    tenant: i64,
    principal: &str,
    key: &str,
) -> Result<Vec<i64>> {
    if !system_grant_admissible(client, tenant, principal, key).await? {
        return Ok(Vec::new());
    }
    Ok(client
        .query_opt(
            "SELECT company_ids FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3 AND is_allowed",
            &[&tenant, &principal, &key],
        )
        .await?
        .map(|row| row.get(0))
        .unwrap_or_default())
}
const LOG_SQL: &str = "INSERT INTO authz_decision_log(tenant_id,user_id,capability,allowed,reason,principal_type,system_principal,via) VALUES($1,$2,$3,$4,$5,$6,$7,$8)";
const LOG_RETURNING_SQL: &str = "INSERT INTO authz_decision_log(tenant_id,user_id,capability,allowed,reason,principal_type,system_principal,via) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id";
/// The reason of an allow that only a group's role (a Core team's) carried.
const GROUP_ROLE: &str = "group_role_capability";
/// Deny wins over every allow; an allow names the grant that carried it.
/// Grant-all is a staff role: it never satisfies a portal capability, which
/// needs a direct allow or a role that lists it (ADR 16). When the key
/// supports reach, a direct allow reaches as far as it says, capping every
/// role and team role; otherwise grant-all reaches all and a role grant as
/// far as the widest role that gives the key.
fn judge(row: &tokio_postgres::Row, portal: bool, ranged: bool) -> Judged {
    let ranked = |rank: Option<i32>| {
        if ranged {
            Reach::from_rank(rank.unwrap_or(2))
        } else {
            Reach::All
        }
    };
    let role_reach = || ranked(row.get::<_, Option<i32>>(5));
    let direct = row.get::<_, Option<i32>>(1);
    let (decision, reach) = if row.get::<_, bool>(0) {
        (Decision::deny("denied_explicitly"), Reach::All)
    } else if direct.is_some() {
        (Decision::allow("direct_capability"), ranked(direct))
    } else if row.get::<_, bool>(2) && !portal {
        (Decision::allow("grant_all"), Reach::All)
    } else if row.get::<_, bool>(3) {
        (Decision::allow("role_capability"), role_reach())
    } else if row.get::<_, Option<String>>(4).is_some() {
        (Decision::allow(GROUP_ROLE), role_reach())
    } else {
        (Decision::deny("denied_missing_capability"), Reach::All)
    };
    let via = (decision.reason == GROUP_ROLE)
        .then(|| row.get::<_, Option<String>>(4))
        .flatten();
    Judged {
        decision,
        via,
        reach,
    }
}
/// Both identities must allow the capability. Preserve an explicit denial as
/// the reason even when the other identity also lacks the capability.
fn intersection(viewed: Decision, impersonator: Decision) -> Decision {
    if viewed.reason == "denied_explicitly" || impersonator.reason == "denied_explicitly" {
        Decision::deny("denied_explicitly")
    } else if !viewed.allowed {
        viewed
    } else if !impersonator.allowed {
        impersonator
    } else {
        viewed
    }
}
/// Whether `tenant` is the live, marked platform-operator tenant. Platform
/// capabilities are decided only there (`denied_platform_scope`); Queue uses it
/// to pick the one capability an attempt is decided on (`CapabilityPolicy`).
pub async fn in_operator_tenant(client: &impl GenericClient, tenant: i64) -> Result<bool> {
    is_operator(client, tenant).await
}
pub(crate) async fn is_operator(client: &impl GenericClient, tenant: i64) -> Result<bool> {
    Ok(client.query_opt(OPERATOR_SQL, &[&tenant]).await?.is_some())
}
/// [`is_operator`] for the scope's own tenant, asked once in a page load.
pub(crate) async fn is_operator_scope(client: &impl GenericClient, scope: &Scope) -> Result<bool> {
    scope
        .remembered(answers::OperatorTenant, is_operator(client, scope.tenant()))
        .await
}
async fn log(
    client: &impl GenericClient,
    tenant: i64,
    user: i64,
    principal: Option<&str>,
    key: &str,
    decision: Decision,
    via: Option<&str>,
) -> Result<()> {
    let kind = if user == 0 { "system" } else { "user" };
    client
        .execute(
            LOG_SQL,
            &[
                &tenant,
                &user,
                &key,
                &decision.allowed,
                &decision.reason,
                &kind,
                &principal,
                &via,
            ],
        )
        .await?;
    Ok(())
}
/// Trusted worker identity; not deserializable or usable as a user scope. It
/// holds no roles, cannot administer grants, and gains nothing by declaration.
#[derive(Clone, Debug)]
pub struct SystemScope {
    tenant: i64,
    principal: Option<String>,
}
impl SystemScope {
    pub fn tenant(&self) -> i64 {
        self.tenant
    }
    pub fn principal(&self) -> Option<&str> {
        self.principal.as_deref()
    }
    /// Attribution for an already authorized worker write. Context is evidence,
    /// never a capability grant; the worker must authorize before beginning it.
    pub fn mutation_context(&self, action: impl Into<String>) -> bilibi_database::Context {
        let mut context = bilibi_database::Context::user(self.tenant, 0, action);
        context.actor = bilibi_database::Principal {
            kind: "system".into(),
            id: self.principal.clone().unwrap_or_else(|| "0".into()),
        };
        context
    }
    /// Rehydrate a worker's or verified webhook's system identity. Every
    /// decision still checks the live tenant, declaration and durable grant.
    pub async fn rehydrate(
        client: &impl GenericClient,
        tenant: i64,
        principal: Option<&str>,
    ) -> Result<Self> {
        if client
            .query_opt(
                "SELECT id FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL",
                &[&tenant],
            )
            .await?
            .is_none()
        {
            return Err(Error::Unauthorized);
        }
        if principal
            .is_some_and(|name| !vocabulary().is_ok_and(|v| v.system_principals.contains_key(name)))
        {
            return Err(Error::Forbidden);
        }
        Ok(Self {
            tenant,
            principal: principal.map(str::to_owned),
        })
    }
}
pub async fn decide_system(
    client: &impl GenericClient,
    scope: &SystemScope,
    key: &str,
) -> Result<Decision> {
    system_decision(client, scope.tenant, scope.principal(), key).await
}
/// The one read the named-principal rule needs, so the same decision runs on
/// a pooled client, a transaction or Tenancy's sealed proof connection.
pub(crate) trait Reader {
    async fn one(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Option<Row>>;
}
impl<T: GenericClient> Reader for T {
    async fn one(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Option<Row>> {
        Ok(self.query_opt(sql, params).await?)
    }
}
pub(crate) struct Proof<'a>(pub(crate) &'a dyn ProofClient);
impl Reader for Proof<'_> {
    async fn one(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Option<Row>> {
        self.0.query_opt(sql, params).await
    }
}
/// The named-principal rule, shared by `decide_system` and by `decide` /
/// `decide_proof` on a principal's sealed scope: a live tenant, a known key, a
/// named principal, the platform gate and the installed declaration. A
/// declared key is held unless the tenant saved a deny (ADR 47): installing a
/// module is the approval. Logged as `system` with the principal; roles and
/// grant-all never apply.
async fn system_decision(
    client: &impl Reader,
    tenant: i64,
    principal: Option<&str>,
    key: &str,
) -> Result<Decision> {
    if key.is_empty() || key.len() > 200 {
        return Err(Error::Invalid);
    }
    let vocab = vocabulary()?;
    let live = client.one(LIVE_TENANT_SQL, &[&tenant]).await?.is_some();
    let decision = match principal {
        _ if !live => Decision::deny("denied_invalid_actor_context"),
        _ if !vocab.capabilities.contains_key(key) => Decision::deny("denied_unknown_capability"),
        None => Decision::deny("denied_no_principal"),
        Some(name) => {
            let definition = vocab.capabilities[key].definition;
            // A named principal is the tenant's own work: staff, never a customer.
            if matches!(definition.audience, Audience::Portal | Audience::Owner) {
                Decision::deny("denied_audience")
            } else if definition.is_platform()
                && client.one(OPERATOR_SQL, &[&tenant]).await?.is_none()
            {
                Decision::deny("denied_platform_scope")
            } else if !vocab
                .system_principals
                .get(name)
                .is_some_and(|declared| declared.capabilities.contains(&key))
            {
                Decision::deny("denied_undeclared_capability")
            } else {
                match client
                    .one(SYSTEM_GRANT_SQL, &[&tenant, &name, &key])
                    .await?
                    .map(|row| row.get::<_, bool>(0))
                {
                    Some(true) => Decision::allow("system_principal_grant"),
                    Some(false) => Decision::deny("denied_explicitly"),
                    None => Decision::allow("system_principal_default"),
                }
            }
        }
    };
    let kind = "system";
    let via: Option<&str> = None;
    client
        .one(
            LOG_RETURNING_SQL,
            &[
                &tenant,
                &0_i64,
                &key,
                &decision.allowed,
                &decision.reason,
                &kind,
                &principal,
                &via,
            ],
        )
        .await?;
    Ok(decision)
}
/// `Authentication::for_system`: the sealed `Scope` a worker runs a named
/// system principal's job under (SP1). Authz proves the declaration, then
/// Tenancy seals the principal (`Authentication::for_principal`); every
/// decision on that scope comes back here as the named-principal rule. An
/// anonymous `SystemScope` gets no scope: it can hold no capability.
pub trait SystemAuthentication {
    fn for_system<'a, C: GenericClient + Sync>(
        &'a self,
        client: &'a C,
        scope: &'a SystemScope,
    ) -> ProofFuture<'a, Scope>;
}
impl SystemAuthentication for Authentication {
    fn for_system<'a, C: GenericClient + Sync>(
        &'a self,
        client: &'a C,
        scope: &'a SystemScope,
    ) -> ProofFuture<'a, Scope> {
        Box::pin(async move {
            let principal = scope.principal().ok_or(Error::Forbidden)?;
            if !vocabulary()?.system_principals.contains_key(principal) {
                return Err(Error::Forbidden);
            }
            self.for_principal(client, scope.tenant(), principal).await
        })
    }
}
pub async fn authorize_system(
    client: &impl GenericClient,
    scope: &SystemScope,
    key: &str,
) -> Result<()> {
    decide_system(client, scope, key).await?.require()
}
/// Operator identity and capability are independent, logged requirements.
pub async fn authorize_operator(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    key: &str,
) -> Result<bilibi_tenancy::OperatorProof> {
    if !is_operator_scope(client, scope).await? {
        if key.is_empty() || key.len() > 200 {
            return Err(Error::Invalid);
        }
        log(
            client,
            scope.tenant(),
            scope.user(),
            scope.principal(),
            key,
            Decision::deny("denied_platform_scope"),
            None,
        )
        .await?;
        return Err(Error::Forbidden);
    }
    authorize_key(client, scope, key).await?;
    bilibi_tenancy::prove_operator(client, scope).await
}
/// Whether `key` is granted by name, directly or through a role listing it,
/// with no direct denial. A `grant_all` role does not count: some capabilities
/// (stored-secret reveal) must be handed out deliberately. Pair it with
/// `decide`, which still applies tenant, platform and logging rules.
pub async fn explicitly_granted(
    client: &impl GenericClient,
    scope: &Scope,
    key: &str,
) -> Result<bool> {
    // A principal's only grants are by name: declared, allowed and not denied.
    if let Some(principal) = scope.principal() {
        let declared = vocabulary()?
            .system_principals
            .get(principal)
            .is_some_and(|declared| declared.capabilities.contains(&key));
        return Ok(declared
            && client
                .query_opt(SYSTEM_GRANT_SQL, &[&scope.tenant(), &principal, &key])
                .await?
                .is_some_and(|row| row.get::<_, bool>(0)));
    }
    Ok(client.query_one("SELECT NOT EXISTS(SELECT 1 FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3 AND NOT is_allowed) AND (EXISTS(SELECT 1 FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3 AND is_allowed) OR EXISTS(SELECT 1 FROM authz_roles_for($1,$2,$4) p JOIN role_capabilities r ON r.tenant_id=p.tenant_id AND r.role_id=p.role_id WHERE p.tenant_id=$1 AND p.user_id=$2 AND r.capability=$3))",&[&scope.tenant(),&scope.user(),&key,&scope.current_company().map(|id|id.get()).filter(|_|vocabulary().is_ok_and(|v|v.capabilities.get(key).is_some_and(|c|c.definition.company_scoped)))]).await?.get(0))
}
/// The `base/tenancy.authorization` binding: `authorize_operator` on the
/// caller's connection, so Tenancy's own screens decide `CREATE` without
/// importing Authz.
pub struct OperatorAuthorizer {
    step_up: Arc<bilibi_step_up::StepUp>,
}
impl bilibi_tenancy::OperatorAuthorizer for OperatorAuthorizer {
    fn require_oversight_grant<'a>(&'a self, scope: &'a Scope) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            self.step_up
                .require(scope, bilibi_tenancy::OVERSIGHT_GRANT, "parent oversight")
                .await
        })
    }
    fn authorize_operator_in<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        key: &'a str,
    ) -> bilibi_tenancy::ProofFuture<'a, bilibi_tenancy::OperatorProof> {
        Box::pin(async move { authorize_operator(tx, scope, key).await })
    }
    fn authorize_operator<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
        scope: &'a Scope,
        key: &'a str,
    ) -> bilibi_tenancy::ProofFuture<'a, bilibi_tenancy::OperatorProof> {
        Box::pin(async move { authorize_operator(client, scope, key).await })
    }
    fn authorize_scope_in<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        key: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move { authorize_proof(client, scope, key).await })
    }
}
pub async fn restrictions(client: &impl GenericClient, scope: &Scope) -> Result<HashSet<String>> {
    restrictions_for(client, scope, "companies").await
}
pub async fn restrictions_for(
    client: &impl GenericClient,
    scope: &Scope,
    table: &str,
) -> Result<HashSet<String>> {
    if table.is_empty() || table.len() > 200 {
        return Err(Error::Invalid);
    }
    fields::for_table(table, &fields::restricted(client, scope).await?)
}
inventory::submit! { bilibi_module_registry::Module {
    id:"base/authz",layer:bilibi_module_registry::Layer::Base,
    dependencies:&["base/table_columns", "base/module_registry","base/database","base/tenancy","base/audit","base/menu","base/settings","base/ui","base/locale","base/datetime","base/step_up","base/principal_directory"],
    migrations:&[("base-authz-012-external-roles",include_str!("../migrations/012-external-roles.sql")),("007-authz-policy",include_str!("../migrations/007-policy.sql")),("base-authz-008-decision-log-restrictions",include_str!("../migrations/008-decision-log-restrictions.sql")),("base-authz-009-roles-admin",include_str!("../migrations/009-roles-admin.sql")),("base-authz-010-decision-log-retention",include_str!("../migrations/010-decision-log-retention.sql")),("base-authz-011-role-company",include_str!("../migrations/011-role-company.sql")),("base-authz-013-field-masks",include_str!("../migrations/013-field-masks.sql")),("base-authz-014-assignment-bounds",include_str!("../migrations/014-assignment-bounds.sql")),("base-authz-015-optional-engagement-dates",include_str!("../migrations/015-optional-engagement-dates.sql")),("base-authz-016-group-roles",include_str!("../migrations/016-group-roles.sql")),("base-authz-017-grant-reach",include_str!("../migrations/017-grant-reach.sql")),("base-authz-018-system-grant-companies",include_str!("../migrations/018-system-grant-companies.sql")),("base-authz-019-withdrawals-stay-denied",include_str!("../migrations/019-withdrawals-stay-denied.sql")),("base-authz-020-company-days",include_str!("../migrations/020-company-days.sql"))],
    services:&[bilibi_module_registry::Service {id:"base/authz.grants",factory:|services| Ok(Arc::new(grants::Grants::new(
        services.get("base/database.mutations")?, vocabulary::Vocabulary::from_inventory()?, services.get("base/tenancy.authentication")?,
        services.get("base/tenancy.parties")?, services.get(bilibi_step_up::SERVICE)?,
    ))) },
    bilibi_module_registry::Service {id:"base/authz.field_restrictions",factory:|services| Ok(Arc::new(restrictions::FieldRestrictions::new(
        services.get("base/database.mutations")?, services.get("base/tenancy.authentication")?,
    ))) },
    // Tenancy sits below Authz, so Authz binds the decision its screens need.
    bilibi_module_registry::Service {id:"base/authz.operator",factory:|services| {
        let authorizer = Arc::new(OperatorAuthorizer { step_up:services.get(bilibi_step_up::SERVICE)? });
        services.get::<bilibi_tenancy::Authorization>("base/tenancy.authorization")?.bind(authorizer.clone())?;
        Ok(authorizer)
    }},
    bilibi_module_registry::Service {id:"base/authz.page_writer",factory:|_| Ok(Arc::new(PageWriterBinding::default())) },
    bilibi_module_registry::Service {id:"base/authz.pages",factory:|services| Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages {
        display: services.get("base/datetime.display")?, locales: services.get("base/locale.locales")?,
        grants: services.get("base/authz.grants")?,
        restrictions: services.get("base/authz.field_restrictions")?,
        parties: services.get("base/tenancy.parties")?,
        step_up: services.get(bilibi_step_up::SERVICE)?,
        writer: services.get("base/authz.page_writer")?,
        directory: services.get("base/principal_directory.directory")?,
    })))) }],
} }

// Tenancy's capability keys: declared here
// because the vocabulary type is Authz's and Tenancy sits below it; the keys
// themselves are `bilibi_tenancy::{LIST, CREATE, SUSPEND, REACTIVATE}`.
inventory::submit! { bilibi_module_registry::Contribution::new(VOCABULARY,"authz.tenancy",bilibi_module_registry::Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&["admin","tenancy"], verbs:&["list","create","suspend","reactivate","manage","read","rename"],
    capabilities:&[CapabilityDefinition::platform(bilibi_tenancy::LIST).describe("List tenants"), CapabilityDefinition::platform(bilibi_tenancy::CREATE), CapabilityDefinition::platform(bilibi_tenancy::SUSPEND), CapabilityDefinition::platform(bilibi_tenancy::REACTIVATE),
        CapabilityDefinition::platform(bilibi_tenancy::SETUP), CapabilityDefinition::tenant(bilibi_tenancy::VIEW), CapabilityDefinition::tenant(bilibi_tenancy::RENAME), CapabilityDefinition::tenant(bilibi_tenancy::OVERSIGHT_MANAGE), CapabilityDefinition::tenant(bilibi_tenancy::OVERSIGHT_VIEW), CapabilityDefinition::tenant(bilibi_tenancy::OVERSIGHT_READ)],
    roles:&[], system_principals:&[],
}) }
bilibi_step_up::declare!(
    "base/tenancy",
    bilibi_step_up::Operation::new(bilibi_tenancy::OVERSIGHT_GRANT, "Grant parent oversight")
        .floor()
);
inventory::submit! {
    bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, "base/authz.decision-logs",
        bilibi_module_registry::Provenance {module:"base/authz",source:file!(),line:line!()},
        &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method:bilibi_module_registry::contributions::Method::Get, path:"/authz/decision-logs",
            service:"base/authz.pages", operation:"decision-logs", access:bilibi_module_registry::contributions::Access::Capability(decision_logs::LIST), framed:true })
}
macro_rules! page_route {
    ($id:literal, $path:literal, $operation:literal, $capability:expr) => {
        inventory::submit! {
            bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, $id,
                bilibi_module_registry::Provenance {module:"base/authz",source:file!(),line:line!()},
                &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant, method:bilibi_module_registry::contributions::Method::Get, path:$path,
                    service:"base/authz.pages", operation:$operation, access:bilibi_module_registry::contributions::Access::Capability($capability), framed:true })
        }
    };
}
page_route!(
    "base/authz.capabilities",
    "/authz/capabilities",
    "capabilities",
    capabilities::LIST
);
page_route!("base/authz.roles", "/authz/roles", "roles", roles::LIST);
// A literal segment outranks the parameter, so "create" never reaches the
// detail page as an id.
page_route!(
    "base/authz.role-create",
    "/authz/roles/create",
    "role-create",
    roles::CREATE
);
page_route!("base/authz.role", "/authz/roles/{id}", "role", roles::VIEW);
page_route!(
    "base/authz.field-restrictions",
    "/authz/field-restrictions",
    "field-restrictions",
    restrictions::MANAGE
);
// The Access menu, under Security: items join it as their
// screens land; the container stays hidden until one is visible.
bilibi_menu::contribute!(
    "base/authz",
    bilibi_menu::MenuItem::container("admin.authz", "Access")
        .icon("key")
        .under("admin.security")
        .order(10)
);
bilibi_menu::contribute!(
    "base/authz",
    bilibi_menu::MenuItem::page(
        "admin.authz.capability",
        "Capabilities",
        "/authz/capabilities"
    )
    .icon("puzzle-piece")
    .under("admin.authz")
    .requires(bilibi_menu::Requirement::Capability(capabilities::LIST))
    .order(10)
);
bilibi_menu::contribute!(
    "base/authz",
    bilibi_menu::MenuItem::page("admin.authz.role", "Roles", "/authz/roles")
        .icon("shield-check")
        .under("admin.authz")
        .requires(bilibi_menu::Requirement::Capability(roles::LIST))
        .order(20)
);
bilibi_menu::contribute!(
    "base/authz",
    bilibi_menu::MenuItem::page(
        "admin.authz.decision-log",
        "Decision logs",
        "/authz/decision-logs"
    )
    .icon("clipboard-document-list")
    .under("admin.authz")
    .requires(bilibi_menu::Requirement::Capability(decision_logs::LIST))
    .order(50)
);
page_route!(
    "base/authz.step-up",
    "/authz/step-up",
    "step-up",
    step_up_web::MANAGE
);
bilibi_menu::contribute!(
    "base/authz",
    bilibi_menu::MenuItem::page("admin.authz.step-up", "Step-up 2FA", "/authz/step-up")
        .icon("lock-closed")
        .under("admin.authz")
        .requires(bilibi_menu::Requirement::Capability(step_up_web::MANAGE))
        .order(70)
);
bilibi_menu::contribute!(
    "base/authz",
    bilibi_menu::MenuItem::page(
        "admin.authz.field-restrictions",
        "Field restrictions",
        "/authz/field-restrictions"
    )
    .icon("lock-closed")
    .under("admin.authz")
    .requires(bilibi_menu::Requirement::Capability(restrictions::MANAGE))
    .order(60)
);

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "base/authz.pages", bilibi_module_registry::Provenance { module: "base/authz", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "base/authz.pages",
    contracts: &[("create-role", "base.authz_agent.role.create"), ("save-role-field", "base.authz_agent.role.update"), ("save-role-permissions", "base.authz_agent.role.update"), ("delete-role", "base.authz_agent.role.delete"), ("restrict", "base.authz_agent.field_restriction.set"), ("save_roles", "base.authz_agent.field_restriction.set"), ("remove", "base.authz_agent.field_restriction.remove"), ("confirm", "base.authz_agent.step_up_policy.set"), ("save_field", "base.authz_agent.step_up_policy.set")],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }

bilibi_table_columns::owned_table! { "base/authz",
    bilibi_table_columns::OwnedTable::new("roles")
        .named(bilibi_table_columns::NameSource::Column("name"))
}
