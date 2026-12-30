//! Agent operations over Authz's grant writes: the same `Grants` facade the
//! account and role pages use, reached through Agent API's reviewed plans.
//! Authz sits below Agent API, so these adapters live one module above both,
//! as Audit Views sits above Audit.
//!
//! An agent never exceeds its person: the plan service authorizes each
//! operation's capability, `Grants` re-proves it inside the write, and the
//! escalation guard the account page applies holds here too (a role or a
//! capability is grantable only by an actor who holds everything it grants; a
//! full-access role only by a full-access actor).
mod consent;
mod policy;
mod principals;
mod restrictions;
mod role_edits;
mod web;

use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_authz::{
    effective_capabilities_of,
    grants::{Assignment, Direct, Grants},
    roles::{self, RoleSummary},
    Reach,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

const LIST: &str = "admin.authz.role.list";
const UPDATE: &str = "admin.authz.role.update";
const SYSTEM_LIST: &str = "admin.authz.system-principal.list";
/// Authz's step-up operation keys these writes ask for (`bilibi_authz` declares them).
pub const PRINCIPAL_ROLE_SET: &str = "base.authz_agent.principal_role.set";
pub const PRINCIPAL_CAPABILITY_SET: &str = "base.authz_agent.principal_capability.set";
const STEP_UP_ROLE: &str = "base.authz.principal_role.set";
const STEP_UP_GRANT_ALL: &str = "base.authz.grant_all_role.assign";
const STEP_UP_CAPABILITY: &str = "base.authz.principal_capability.set";
const STEP_UP_ROLE_CAPABILITY: &str = "base.authz.role_capability.set";
const STEP_UP_SYSTEM: &str = "base.authz.system_principal.set";

struct PageWriter(Arc<bilibi_agent_api::page::PageContracts>);
impl bilibi_authz::PageWriter for PageWriter {
    fn submit<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> bilibi_authz::PageWrite<'a> {
        Box::pin(async move {
            let call = bilibi_agent_api::page::Call {
                scope,
                credential,
                service: "base/authz.pages",
                event,
                contract,
            };
            self.0
                .submit(db, &call, input)
                .await
                .map_err(|error| match error {
                    bilibi_agent_api::Error::InvalidInput(fields) => {
                        bilibi_authz::PageWriteError::Fields(fields)
                    }
                    bilibi_agent_api::Error::Backend(error) => {
                        bilibi_authz::PageWriteError::Backend(error)
                    }
                    bilibi_agent_api::Error::Forbidden => {
                        bilibi_authz::PageWriteError::Backend(Error::Forbidden)
                    }
                    bilibi_agent_api::Error::NotFound => {
                        bilibi_authz::PageWriteError::Backend(Error::NotFound)
                    }
                    _ => bilibi_authz::PageWriteError::Backend(Error::Internal),
                })
        })
    }
}

struct Bound {
    grants: Arc<Grants>,
    schedules: Vec<consent::ScheduleItem>,
    subscribers: Vec<consent::SubscriberItem>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();
fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}

fn positive(input: &Value, field: &str) -> bilibi_agent_api::Result<i64> {
    input[field]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive id"))
}
fn assignment(input: &Value) -> bilibi_agent_api::Result<Assignment> {
    let bounds: Assignment = input
        .get("assignment")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|_| {
            bilibi_agent_api::invalid("assignment", "Enter a company, ISO dates and a purpose.")
        })?
        .unwrap_or_default();
    bounds.validate().map_err(|_| {
        bilibi_agent_api::invalid(
            "assignment",
            "Use valid dates in order and a purpose of at most 1000 characters.",
        )
    })?;
    Ok(bounds)
}
fn capability<'a>(grants: &Grants, input: &'a Value) -> bilibi_agent_api::Result<&'a str> {
    let key = input["capability"].as_str().unwrap_or_default();
    if grants.vocabulary().capabilities.contains_key(key) {
        Ok(key)
    } else {
        Err(bilibi_agent_api::invalid(
            "capability",
            "is not a registered capability",
        ))
    }
}
fn role_json(role: &RoleSummary) -> Value {
    json!({"id":role.id,"code":role.code,"name":role.name,"grant_all":role.grant_all,"is_system":role.is_system})
}

/// One role of the tenant the actor may see, with what it grants.
async fn role(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    id: i64,
) -> bilibi_agent_api::Result<roles::RoleDetails> {
    role_named(client, scope, id, "role_id").await
}

/// [`role`], refusing an unknown id under the input `field` that named it.
async fn role_named(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    id: i64,
    field: &str,
) -> bilibi_agent_api::Result<roles::RoleDetails> {
    let bound = bound()?;
    let companies = bound.grants.visible_companies(client, scope).await?;
    roles::get(client, scope, &companies, id)
        .await?
        .ok_or_else(|| bilibi_agent_api::invalid(field, "is not a role of this tenant"))
}

/// The escalation guard (`core/user` account page), as `Grants` rechecks
/// it: the actor holds the key at least as far as the grant reaches (#683).
async fn guard(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    key: &str,
    reach: Reach,
) -> bilibi_agent_api::Result<()> {
    if bilibi_authz::effective_capabilities_in_company(client, scope, scope.user(), None)
        .await?
        .reaches(key, reach)
    {
        Ok(())
    } else {
        Err(Error::Forbidden.into())
    }
}

enum Read {
    Roles,
    Capabilities,
    AutomationConsents,
    SystemPrincipals,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/authz_agent"
    }
    fn call<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = bound()?;
            let client = _client.sql_client().await?;
            let value = match self {
                Self::Roles => {
                    let companies = bound.grants.visible_companies(client, scope).await?;
                    let page = roles::list(
                        client,
                        scope,
                        &companies,
                        &roles::Query {
                            search: bilibi_agent_api::text_field(input, "search"),
                            sort: roles::Sort::Name,
                            descending: false,
                            page: input["page"].as_u64().unwrap_or(1),
                            page_size: input["page_size"].as_u64().unwrap_or(100),
                        },
                    )
                    .await?;
                    json!({
                        "roles": page.entries.iter().map(role_json).collect::<Vec<_>>(),
                        "total": page.total_entries,
                    })
                }
                Self::Capabilities => grantable(bound, client, scope).await?,
                Self::SystemPrincipals => principals::list(bound, client, scope).await?,
                Self::AutomationConsents => consent::list(bound, client, scope).await?,
            };
            Ok(Output::Data(Data::Json(value)))
        })
    }
}

/// The staff capabilities this person may put on a role: those they hold
/// across the tenant, as the Roles page's permission picker offers them.
async fn grantable(
    bound: &Bound,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    let held =
        bilibi_authz::effective_capabilities_in_company(client, scope, scope.user(), None).await?;
    let capabilities = bound
        .grants
        .vocabulary()
        .capabilities
        .iter()
        .filter(|(key, owned)| {
            !matches!(
                owned.definition.audience,
                bilibi_authz::Audience::Portal | bilibi_authz::Audience::Owner
            ) && held.reaches(key, Reach::All)
        })
        .map(|(key, owned)| {
            json!({
                "key": key,
                "module": owned.provenance.module,
                "reach": owned.definition.reach,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"capabilities": capabilities}))
}

/// Whether `key` is a registered capability a custom staff role may hold.
fn staff(grants: &Grants, key: &str) -> bool {
    grants
        .vocabulary()
        .capabilities
        .get(key)
        .is_some_and(|owned| {
            !matches!(
                owned.definition.audience,
                bilibi_authz::Audience::Portal | bilibi_authz::Audience::Owner
            )
        })
}

/// The capabilities a new role starts with: a copy of `copy_from_role_id`'s
/// (each at its source reach) and the listed `capabilities` (all records),
/// by key. A full-access role has no list to copy.
async fn starting_capabilities(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<(Option<RoleSummary>, Vec<(String, Reach)>)> {
    let grants = &bound()?.grants;
    let mut chosen = std::collections::BTreeMap::new();
    let source = match input.get("copy_from_role_id") {
        None | Some(Value::Null) => None,
        Some(_) => {
            let details = role_named(
                client,
                scope,
                positive(input, "copy_from_role_id")?,
                "copy_from_role_id",
            )
            .await?;
            if details.role.grant_all {
                return Err(bilibi_agent_api::invalid(
                    "copy_from_role_id",
                    "is a full-access role; its access cannot be copied into a custom role",
                ));
            }
            for held in details.capabilities {
                if !staff(grants, &held.key) {
                    return Err(bilibi_agent_api::invalid(
                        "copy_from_role_id",
                        format!("grants {}, which a custom staff role cannot hold", held.key),
                    ));
                }
                chosen.insert(held.key, held.reach);
            }
            Some(details.role)
        }
    };
    for (at, key) in input["capabilities"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let key = key.as_str().unwrap_or_default();
        if !staff(grants, key) {
            return Err(bilibi_agent_api::invalid(
                &format!("capabilities[{at}]"),
                "is not a staff capability; list them with base.authz_agent.capability.list",
            ));
        }
        chosen.insert(key.to_owned(), Reach::All);
    }
    Ok((source, chosen.into_iter().collect()))
}

/// The role the create input names, trimmed as the Roles page trims it. The
/// company defaults to the connection's current company; the code to the
/// one the name suggests.
fn new_role(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<roles::NewRole> {
    let name = bilibi_agent_api::text_field(input, "name")
        .trim()
        .to_owned();
    let code = match bilibi_agent_api::text_field(input, "code").trim() {
        "" => roles::suggested_code(&name),
        code => code.to_owned(),
    };
    let company_id = match input.get("company_id") {
        None | Some(Value::Null) => bilibi_agent_api::default_company(scope)?.map(|id| id.get()),
        Some(_) => Some(positive(input, "company_id")?),
    };
    Ok(roles::NewRole {
        company_id,
        name,
        code,
        description: bilibi_agent_api::text_field(input, "description")
            .trim()
            .to_owned(),
    })
}

fn role_errors(errors: roles::RoleErrors) -> bilibi_agent_api::Error {
    let mut fields = std::collections::BTreeMap::new();
    for (field, messages) in [
        ("company_id", errors.company_id),
        ("name", errors.name),
        ("code", errors.code),
        ("description", errors.description),
    ] {
        if !messages.is_empty() {
            fields.insert(field.to_owned(), messages);
        }
    }
    bilibi_agent_api::Error::InvalidInput(fields)
}

enum Write {
    CreateRole,
    UpdateRole,
    DeleteRole,
    PrincipalRole,
    GrantAllRole,
    PrincipalCapability,
    RoleCapability,
    AutomationConsent,
    SystemPrincipal,
}

/// What one write will do, read without writing: the review the plan shows
/// the person and compares again at commit.
async fn review(
    write: &Write,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let bound = bound()?;
    match write {
        Write::CreateRole => {
            let role = new_role(scope, input)?;
            let (source, capabilities) = starting_capabilities(client, scope, input).await?;
            let errors = bound
                .grants
                .check_role_create(client, scope, &role, &capabilities)
                .await?;
            if !errors.is_empty() {
                return Err(role_errors(errors));
            }
            let summary = match &source {
                Some(source) => format!(
                    "Create the {} role with a copy of the {} role's {} capabilities",
                    role.name,
                    source.name,
                    capabilities.len()
                ),
                None if capabilities.is_empty() => {
                    format!("Create the {} role with no capabilities", role.name)
                }
                None => format!(
                    "Create the {} role with {} capabilities",
                    role.name,
                    capabilities.len()
                ),
            };
            // Each capability reads as its key, with its reach only when it
            // is narrower than all records.
            let granted = capabilities
                .iter()
                .map(|(key, reach)| match reach {
                    Reach::All => key.clone(),
                    reach => format!("{key} ({})", reach.label().to_lowercase()),
                })
                .collect::<Vec<_>>();
            let mut facts = json!({
                "summary": summary,
                "company_id": role.company_id, "name": role.name, "code": role.code,
                "capabilities": granted,
                "step_up": if capabilities.is_empty() { vec![] } else { vec![STEP_UP_ROLE_CAPABILITY] },
            });
            if !role.description.is_empty() {
                facts["description"] = json!(role.description);
            }
            if let Some(source) = &source {
                facts["copied_from"] = json!(source.name);
            }
            Ok(facts)
        }
        Write::UpdateRole => role_edits::review_update(bound, client, scope, input).await,
        Write::DeleteRole => role_edits::review_delete(bound, client, scope, input).await,
        Write::SystemPrincipal => principals::review(bound, client, scope, input).await,
        Write::AutomationConsent => consent::review(client, scope, input).await,
        Write::PrincipalRole | Write::GrantAllRole => {
            let user = positive(input, "user_id")?;
            let assigned = matches!(write, Write::GrantAllRole)
                || input["assigned"].as_bool().unwrap_or(false);
            bound.grants.verify_principal(client, scope, user).await?;
            let details = role(client, scope, positive(input, "role_id")?).await?;
            if matches!(write, Write::GrantAllRole) && !details.role.grant_all {
                return Err(bilibi_agent_api::invalid(
                    "role_id",
                    "is not a full-access role",
                ));
            }
            let bounds = assignment(input)?;
            bound
                .grants
                .validate_assignment(client, scope, user, details.role.id, assigned, &bounds)
                .await?;
            let previous = roles::assignments(client, scope, user)
                .await?
                .into_iter()
                .find(|a| a.role.id == details.role.id && a.bounds.company_id == bounds.company_id);
            let holds = previous.is_some();
            let mut step_up = vec![STEP_UP_ROLE];
            if assigned && details.role.grant_all {
                step_up.push(STEP_UP_GRANT_ALL);
            }
            Ok(json!({
                "summary": format!("{} the {} role {} user {user}", if assigned {"Give"} else {"Remove"}, details.role.name, if assigned {"to"} else {"from"}),
                "user_id": user, "role": role_json(&details.role), "assigned": assigned,
                "currently_assigned": holds, "current_assignment": previous.map(|a|a.bounds), "assignment": bounds, "step_up": step_up,
            }))
        }
        Write::PrincipalCapability => {
            let user = positive(input, "user_id")?;
            let key = capability(&bound.grants, input)?;
            let rule = input["rule"].as_str().unwrap_or_default();
            if !["allow", "deny", "clear"].contains(&rule) {
                return Err(bilibi_agent_api::invalid(
                    "rule",
                    "must be allow, deny or clear",
                ));
            }
            let reach = reach(input)?;
            if rule != "allow" && input.get("reach").is_some() {
                return Err(bilibi_agent_api::invalid(
                    "reach",
                    "applies only to rule allow",
                ));
            }
            bound.grants.verify_principal(client, scope, user).await?;
            let direct = match rule {
                "allow" => Some(Direct::Allow(reach)),
                "deny" => Some(Direct::Deny),
                _ => None,
            };
            bound
                .grants
                .validate_direct(client, scope, user, key, direct)
                .await?;
            let target = effective_capabilities_of(client, scope, user).await?;
            let current_reach = target
                .direct_allowed
                .contains(key)
                .then(|| target.reach_of(key).unwrap_or(Reach::All));
            let current = if current_reach.is_some() {
                "allow"
            } else if target.direct_denied.contains(key) {
                "deny"
            } else {
                "clear"
            };
            let summary = if rule == "allow" {
                format!(
                    "Set the direct rule for {key} on user {user} to allow, reaching {}",
                    reach.label().to_lowercase()
                )
            } else {
                format!("Set the direct rule for {key} on user {user} to {rule}")
            };
            Ok(json!({
                "summary": summary,
                "user_id": user, "capability": key, "rule": rule, "current_rule": current,
                "reach": (rule == "allow").then_some(reach.code()),
                "current_reach": current_reach.map(Reach::code),
                "step_up": [STEP_UP_CAPABILITY],
            }))
        }
        Write::RoleCapability => {
            let key = capability(&bound.grants, input)?;
            let granted = input["granted"].as_bool().unwrap_or(false);
            let reach = reach(input)?;
            let details = role(client, scope, positive(input, "role_id")?).await?;
            if details.role.is_system {
                return Err(bilibi_agent_api::invalid(
                    "role_id",
                    "is a system role; reconciliation owns its capabilities",
                ));
            }
            let current = details
                .capabilities
                .iter()
                .find(|held| held.key == key)
                .map(|held| held.reach);
            if granted {
                bound.grants.reach_supported(key, reach)?;
                guard(client, scope, key, reach).await?;
            }
            let summary = match (granted, current) {
                (false, _) => format!("Remove {key} from the {} role", details.role.name),
                (true, Some(_)) => format!(
                    "Change {key} on the {} role to reach {}",
                    details.role.name,
                    reach.label().to_lowercase()
                ),
                (true, None) => format!(
                    "Grant {key} to the {} role, reaching {}",
                    details.role.name,
                    reach.label().to_lowercase()
                ),
            };
            Ok(json!({
                "summary": summary,
                "role": role_json(&details.role), "capability": key, "granted": granted,
                "reach": granted.then_some(reach.code()),
                "currently_granted": current.is_some(),
                "current_reach": current.map(Reach::code),
                "step_up": [STEP_UP_ROLE_CAPABILITY],
            }))
        }
    }
}

impl WriteHandler for Write {
    fn audit_event<'a>(&self, operation: &'a str) -> Option<&'a str> {
        match self {
            Self::CreateRole => Some(roles::CREATED_EVENT),
            Self::UpdateRole => Some(roles::UPDATED_EVENT),
            Self::DeleteRole => Some(roles::DELETED_EVENT),
            Self::PrincipalCapability => Some(operation),
            _ => None,
        }
    }
    fn requires_homogeneous_plan(&self) -> bool {
        matches!(self, Self::CreateRole)
    }
    fn owner(&self) -> &'static str {
        "base/authz_agent"
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::CreateRole).then_some(bilibi_agent_api::CreatedRecord {
            kind: "role",
            id_pointer: "/role_id",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(match self {
            Self::CreateRole => {
                bilibi_agent_api::ResultPage::record("/authz/roles/{id}", "/role_id")
            }
            Self::UpdateRole | Self::RoleCapability => {
                bilibi_agent_api::ResultPage::record_input("/authz/roles/{id}", "/role_id")
            }
            Self::DeleteRole => bilibi_agent_api::ResultPage::fixed("/authz/roles"),
            Self::PrincipalRole | Self::GrantAllRole | Self::PrincipalCapability => {
                bilibi_agent_api::ResultPage::record_input("/users/{id}", "/user_id")
            }
            Self::AutomationConsent | Self::SystemPrincipal => {
                bilibi_agent_api::ResultPage::fixed(crate::web::PATH)
            }
        })
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let facts = if let Some(tx) = client.transaction() {
                review(self, tx, scope, input).await?
            } else {
                let client = client.sql_client().await?;
                review(self, client, scope, input).await?
            };
            Ok(facts.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The review again on this transaction: the guard and the facts
            // hold at commit, not only when the person looked.
            if matches!(self, Self::SystemPrincipal) {
                // Match Authz's grant lock, including the absent-row case, before
                // comparing the reviewed rule. The owner takes it reentrantly.
                tx.sql()
                    .execute(
                        "SELECT pg_advisory_xact_lock(841318,$1::integer)",
                        &[&i32::try_from(scope.tenant()).map_err(|_| Error::Invalid)?],
                    )
                    .await
                    .map_err(Error::from)?;
            }
            let facts = review(self, tx.sql(), scope, input).await?;
            let grants = bound()?.grants.clone();
            match self {
                Self::CreateRole => {
                    let role = new_role(scope, input)?;
                    let (_, capabilities) = starting_capabilities(tx.sql(), scope, input).await?;
                    return match grants
                        .create_role_in(tx, scope, &role, &capabilities)
                        .await?
                    {
                        bilibi_authz::grants::CreatedRole::Created(id) => {
                            let mut facts = facts;
                            facts["role_id"] = json!(id);
                            facts["path"] = json!(format!("/authz/roles/{id}"));
                            Ok(facts.into())
                        }
                        bilibi_authz::grants::CreatedRole::Refused(errors) => {
                            Err(role_errors(errors))
                        }
                    };
                }
                Self::UpdateRole => {
                    role_edits::commit_update(&grants, tx, scope, input, &facts).await?
                }
                Self::DeleteRole => role_edits::commit_delete(&grants, tx, scope, &facts).await?,
                Self::SystemPrincipal => {
                    let principal = facts["principal"].as_str().ok_or(Error::Internal)?;
                    let key = facts["capability"].as_str().ok_or(Error::Internal)?;
                    let allowed = match facts["rule"].as_str() {
                        Some("allow") => Some(true),
                        Some("deny") => Some(false),
                        _ => None,
                    };
                    match facts.get("company_ids") {
                        None | Some(serde_json::Value::Null) => {
                            grants
                                .set_system_in(tx, scope, principal, key, allowed)
                                .await?;
                        }
                        Some(serde_json::Value::Array(items)) => {
                            let companies: Vec<i64> =
                                items.iter().filter_map(serde_json::Value::as_i64).collect();
                            if companies.len() != items.len() {
                                return Err(Error::Internal.into());
                            }
                            grants
                                .set_system_for_companies_in(
                                    tx, scope, principal, key, allowed, &companies,
                                )
                                .await?;
                        }
                        Some(_) => return Err(Error::Internal.into()),
                    }
                }
                Self::AutomationConsent => {
                    let kind = consent::Kind::from_input(input)?;
                    let granted = facts["granted"].as_bool().ok_or(Error::Internal)?;
                    let (principal, capability) = consent::target(tx.sql(), scope, kind).await?;
                    grants
                        .set_system_in(tx, scope, principal, capability, Some(granted))
                        .await?;
                }
                Self::PrincipalRole | Self::GrantAllRole => {
                    let role = facts["role"]["id"].as_i64().ok_or(Error::Internal)?;
                    let user = facts["user_id"].as_i64().ok_or(Error::Internal)?;
                    let assigned = facts["assigned"].as_bool().ok_or(Error::Internal)?;
                    grants
                        .assign_role_with_in(tx, scope, user, role, assigned, &assignment(input)?)
                        .await?;
                }
                Self::PrincipalCapability => {
                    let user = facts["user_id"].as_i64().ok_or(Error::Internal)?;
                    let key = facts["capability"].as_str().ok_or(Error::Internal)?;
                    let rule = match (facts["rule"].as_str(), facts["reach"].as_str()) {
                        (Some("allow"), Some(code)) => {
                            Some(Direct::Allow(Reach::parse(code).ok_or(Error::Internal)?))
                        }
                        (Some("deny"), None) => Some(Direct::Deny),
                        (Some("clear"), None) => None,
                        _ => return Err(Error::Internal.into()),
                    };
                    grants.set_direct_in(tx, scope, user, key, rule).await?;
                }
                Self::RoleCapability => {
                    let role = facts["role"]["id"].as_i64().ok_or(Error::Internal)?;
                    let key = facts["capability"].as_str().ok_or(Error::Internal)?;
                    let granted = facts["granted"].as_bool().ok_or(Error::Internal)?;
                    let reach = match facts["reach"].as_str() {
                        Some(code) => Some(Reach::parse(code).ok_or(Error::Internal)?),
                        None => None,
                    };
                    if granted != reach.is_some() {
                        return Err(Error::Internal.into());
                    }
                    grants
                        .set_role_capability_in(tx, scope, role, key, reach)
                        .await?;
                }
            }
            Ok(facts.into())
        })
    }
}

fn id_schema() -> Value {
    json!({"type":"integer","minimum":1})
}
fn capability_schema() -> Value {
    json!({"type":"string","maxLength":255})
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{"search":{"type":"string","maxLength":255},"page":{"type":"integer","minimum":1,"maximum":1000000},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
fn assignment_schema() -> Value {
    json!({"type":"object","properties":{"company_id":{"type":"integer","nullable":true,"minimum":1},"valid_from":{"type":"string","nullable":true,"format":"date"},"valid_until":{"type":"string","nullable":true,"format":"date"},"purpose":{"type":"string","maxLength":1000}}})
}
fn create_role_schema() -> Value {
    json!({"type":"object","required":["name"],"properties":{
        "name":{"type":"string","maxLength":255},
        "code":{"type":"string","maxLength":255,"description":"Lowercase letters, digits and underscores. Omit to use the one the name suggests (Sales Staff: sales_staff)."},
        "description":{"type":"string","maxLength":1000},
        "company_id":{"type":"integer","minimum":1,"description":"The company that owns the role. Omit for your current company."},
        "copy_from_role_id":{"type":"integer","minimum":1,"description":"Start with a copy of this role's capabilities, each at the same reach. A full-access role cannot be copied."},
        "capabilities":{"type":"array","items":capability_schema(),"description":"Capability keys to grant on all records, added to any copy. List the ones you may grant with base.authz_agent.capability.list."}
    }})
}
fn capabilities_output() -> Value {
    json!({"type":"object","description":"capabilities: each staff capability you may grant to a role, with key, module and reach (whether it can be limited to own or team records)."})
}
fn principal_role_schema() -> Value {
    json!({"type":"object","required":["user_id","role_id","assigned"],"properties":{"user_id":id_schema(),"role_id":id_schema(),"assigned":{"type":"boolean"},"assignment":assignment_schema()}})
}
fn grant_all_schema() -> Value {
    json!({"type":"object","required":["user_id","role_id"],"properties":{"user_id":id_schema(),"role_id":id_schema(),"assignment":assignment_schema()}})
}
/// The optional `reach` of a grant: `all` when absent.
fn reach(input: &Value) -> bilibi_agent_api::Result<Reach> {
    match input.get("reach") {
        None => Ok(Reach::All),
        Some(code) => code
            .as_str()
            .and_then(Reach::parse)
            .ok_or_else(|| bilibi_agent_api::invalid("reach", "must be own, team or all")),
    }
}
fn principal_capability_schema() -> Value {
    json!({"type":"object","required":["user_id","capability","rule"],"properties":{"user_id":id_schema(),"capability":capability_schema(),"rule":{"type":"string","enum":["allow","deny","clear"]},"reach":{"type":"string","enum":["own","team","all"],"description":"For rule allow only: how far the direct allow reaches into the records the capability opens: own (records the account owns), team (also records of its Core teams), all (the default). It is the account's reach for the capability, capping its roles and team roles. own and team only for a capability that supports reach."}}})
}
fn role_capability_schema() -> Value {
    json!({"type":"object","required":["role_id","capability","granted"],"properties":{"role_id":id_schema(),"capability":capability_schema(),"granted":{"type":"boolean"},"reach":{"type":"string","enum":["own","team","all"],"description":"How far the grant reaches into the records the capability opens: own (records the holder owns), team (also records of their Core teams), all (the default). own and team only for a capability that supports reach."}}})
}
fn review_output() -> Value {
    json!({"type":"object","description":"The change, the state before it, and the step-up operation keys it asks for."})
}
fn roles_output() -> Value {
    json!({"type":"object","description":"The tenant's roles: id, code, name, grant_all, is_system."})
}
fn consent_schema() -> Value {
    json!({"type":"object","required":["kind","granted"],"properties":{"kind":{"type":"string","enum":["schedule","events"]},"granted":{"type":"boolean"}}})
}
fn consents_output() -> Value {
    json!({"type":"object","description":"The installation-wide schedules and event subscriptions that want to act in this tenant, their shared consent state, and whether this person may change it."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "base/authz_agent", Provenance { module: "base/authz_agent", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key:principals::LIST, title:"List system principal access", summary:"Inspect every installed system principal's declared capabilities, this tenant's stored rules and effective access.", keywords:&["system","principal","automation","grant"], capability:SYSTEM_LIST, input:empty_schema, output:principals::output_schema, handler:Handler::Read(&Read::SystemPrincipals),channels:Channels::Every,step_up:&[] },
        Operation { key:principals::SET, title:"Change system principal access", summary:"Allow, deny or clear a stored rule within an installed principal's declared bounds. Requires the latest stored rule as expected_rule; refuses stale reviews. Clearing returns the pair to its default, which is held.", keywords:&["system","principal","automation","grant","withdraw","deny"], capability:SYSTEM_LIST, input:principals::input_schema, output:review_output, handler:Handler::SafeWrite(&Write::SystemPrincipal),channels:Channels::Every,step_up:&[STEP_UP_SYSTEM] },
        Operation { key:"base.authz_agent.capability.list", title:"List capabilities you may grant", summary:"Every staff capability you hold across the tenant and so may put on a role, with its module and whether it can be limited to own or team records.", keywords:&["capability","permission","access","role","grant"], capability:LIST, input:empty_schema, output:capabilities_output, handler:Handler::Read(&Read::Capabilities),channels:Channels::Every,step_up:&[] },
        Operation { key:"base.authz_agent.role.create", title:"Create a role", summary:"Create a custom role owned by a company, empty, as a copy of another role's capabilities or with listed capabilities. You can only grant what you hold. Step-up: base.authz.role_capability.set when it starts with capabilities.", keywords:&["role","create","new","copy","duplicate","access"], capability:roles::CREATE, input:create_role_schema, output:review_output, handler:Handler::SafeWrite(&Write::CreateRole),channels:Channels::Every,step_up:&[STEP_UP_ROLE_CAPABILITY] },
        Operation { key:"base.authz_agent.role.update", title:"Change a role", summary:"Rename a custom role, change its description, or replace the capabilities it grants with a complete list. System roles are refused. You can only grant what you hold. Step-up: base.authz.role_capability.set when its capabilities change.", keywords:&["role","rename","label","description","capability","permission","edit"], capability:UPDATE, input:role_edits::update_schema, output:review_output, handler:Handler::SafeWrite(&Write::UpdateRole),channels:Channels::Every,step_up:&[STEP_UP_ROLE_CAPABILITY] },
        Operation { key:"base.authz_agent.role.delete", title:"Delete a role", summary:"Delete a custom role that no user, team or sign-in provider gives anyone, with its capabilities. System roles and roles someone holds are refused.", keywords:&["role","delete","remove"], capability:roles::DELETE, input:role_edits::delete_schema, output:review_output, handler:Handler::SafeWrite(&Write::DeleteRole),channels:Channels::Every,step_up:&[] },
        Operation { key:"base.authz_agent.role.list", title:"List roles", summary:"The tenant's authorization roles with their ids, codes and whether they grant full access.", keywords:&["role","authorization","access"], capability:LIST, input:list_schema, output:roles_output, handler:Handler::Read(&Read::Roles),channels:Channels::Every,step_up:&[] },
        Operation { key:consent::LIST, title:"List automation consent", summary:"List installation-wide schedules and event subscriptions that want to act in this tenant, with this tenant's consent state.", keywords:&["schedule","events","automation","consent"], capability:SYSTEM_LIST, input:empty_schema, output:consents_output, handler:Handler::Read(&Read::AutomationConsents),channels:Channels::Every,step_up:&[] },
        Operation { key:consent::SET, title:"Change automation consent", summary:"Withdraw, or give back, this tenant's consent (on by default) for all installation-wide schedules or all event subscriptions through Authz's audited system-principal rule.", keywords:&["schedule","events","automation","consent","grant","withdraw"], capability:SYSTEM_LIST, input:consent_schema, output:review_output, handler:Handler::SafeWrite(&Write::AutomationConsent),channels:Channels::Every,step_up:&[STEP_UP_SYSTEM] },
        Operation { key:PRINCIPAL_ROLE_SET, title:"Give or remove a user's role", summary:"Assign or remove one authorization role for one account. Step-up: base.authz.principal_role.set, and base.authz.grant_all_role.assign for a full-access role.", keywords:&["role","assign","access","user", "change what someone may do", "let someone approve", "give permission"], capability:UPDATE, input:principal_role_schema, output:review_output, handler:Handler::SafeWrite(&Write::PrincipalRole),channels:Channels::Every,step_up:&[STEP_UP_ROLE, STEP_UP_GRANT_ALL] },
        Operation { key:"base.authz_agent.grant_all_role.assign", title:"Give a user a full-access role", summary:"Assign a full-access role such as Core Administrator; refuses any other role. Step-up: base.authz.principal_role.set and base.authz.grant_all_role.assign.", keywords:&["core_admin","administrator","full access","role"], capability:UPDATE, input:grant_all_schema, output:review_output, handler:Handler::SafeWrite(&Write::GrantAllRole),channels:Channels::Every,step_up:&[STEP_UP_ROLE, STEP_UP_GRANT_ALL] },
        Operation { key:PRINCIPAL_CAPABILITY_SET, title:"Set a user's direct capability rule", summary:"Allow, deny or clear one capability directly on one account; a deny wins over every grant, and an allow's reach (own, team or all records) caps the account's roles and team roles. Step-up: base.authz.principal_capability.set.", keywords:&["capability","grant","deny","user"], capability:UPDATE, input:principal_capability_schema, output:review_output, handler:Handler::SafeWrite(&Write::PrincipalCapability),channels:Channels::Every,step_up:&[STEP_UP_CAPABILITY] },
        Operation { key:"base.authz_agent.role_capability.set", title:"Change a role's capabilities", summary:"Grant or remove one capability on a custom role, or change how far it reaches (own, team or all records). System roles are refused. Step-up: base.authz.role_capability.set.", keywords:&["role","capability","grant"], capability:UPDATE, input:role_capability_schema, output:review_output, handler:Handler::SafeWrite(&Write::RoleCapability),channels:Channels::Every,step_up:&[STEP_UP_ROLE_CAPABILITY] },
    ],
    guides: &[Guide { key:"base.authz_agent", title:"Roles, capability grants and automation consent", summary:"Who may do what in this tenant, including whether scheduled work and event subscriptions may act here.", keywords:&["role","capability","grant","access","core_admin","schedule","events","automation","consent"], capability:LIST,
        body:"Read base.authz_agent.system_principal.list to inspect installed system principals and their declared capability bounds. Change a pair through reviewed base.authz_agent.system_principal.set with principal, capability, rule (allow, deny or clear), and expected_rule copied from the latest read. Allow requires grant authority and the capability without a company bound. An allow may also pass company_ids, the companies a principal may file a document under: omit it to leave the stored list, and an empty list names no company. company_ids is refused on deny or clear. Naming companies does not narrow other authorization decisions. A module is installed to work, so an installed principal holds every declared capability without a stored rule; deny is how a person switches one off, and clear removes the rule so the capability is held again. Deny requires grant authority; clear requires revoke authority, and clearing a deny also requires what allow does. A deny wins. List roles with base.authz_agent.role.list to find a role id. Create a custom role with base.authz_agent.role.create: give a name (the code follows from it), an optional description, and either copy_from_role_id to start from another role's capabilities or capabilities to list them; base.authz_agent.capability.list names the ones you may grant. Staff covers personal work and shared records; for business duties, assign the closest job role alongside Staff (from base.authz_agent.role.list), copying it with copy_from_role_id only for narrower access rather than choosing keys by their names. Give roles to people with base.authz_agent.principal_role.set or with the roles of a core.user.invitation.create. Rename a custom role, change its description or replace its capabilities with base.authz_agent.role.update; delete one nobody holds with base.authz_agent.role.delete. Installation-wide scheduled work and event subscriptions act in this tenant unless someone withdrew them; read base.authz_agent.automation_consent.list before changing that; change either group through one reviewed base.authz_agent.automation_consent.set plan. Changes are reviewed plans: plan, show the review to the person, then commit. You can only grant what your person holds; a full-access role such as Core Administrator only if your person has full access. Every change is a two-factor (step-up) operation: a commit may answer step_up_required naming the operation; then ask the person for the current code from their authenticator app and commit the same plan again with step_up_code. A code is used once and opens a window for this connection, so further changes soon after may pass without one, unless the tenant asks every time. Impersonation is never available to agents." }],
}) }

inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::ROUTES,
    "base/authz_agent.automation",
    Provenance { module:"base/authz_agent", source:file!(), line:line!() },
    &bilibi_module_registry::contributions::Route {
        company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: bilibi_module_registry::contributions::Method::Get,
        path: web::PATH,
        service: web::PAGES,
        operation: "index",
        access: bilibi_module_registry::contributions::Access::Capability(SYSTEM_LIST),
        framed: true,
    }
) }
bilibi_menu::contribute!(
    "base/authz_agent",
    bilibi_menu::MenuItem::page("admin.authz.automation", "Automation access", web::PATH)
        .icon("arrow-path")
        .under("admin.authz")
        .requires(bilibi_menu::Requirement::Capability(SYSTEM_LIST))
        .order(60)
);
inventory::submit! { Contribution::new(
    bilibi_module_registry::contributions::PAGE_WRITES,
    web::PAGES,
    Provenance { module:"base/authz_agent", source:file!(), line:line!() },
    &bilibi_module_registry::contributions::PageWrites {
        service: web::PAGES,
        contracts: &[("confirm-consent", consent::SET), ("request-principal", principals::SET), ("confirm-principal", principals::SET)],
        pending: bilibi_module_registry::contributions::Pending::None,
    }
) }

inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/authz_agent", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/table_columns", "base/module_registry", "base/database", "base/tenancy", "base/authz", "base/agent_api", "base/events", "base/schedule", "base/grid", "base/ui", "base/menu", "base/settings", "base/step_up"],
        migrations: &[],
        services: &[bilibi_module_registry::Service { id: "base/authz_agent.binding", factory: |services| {
            policy::bind(services.get(bilibi_step_up::SERVICE)?)?;
            restrictions::bind(services.get("base/authz.field_restrictions")?)?;
            services.get::<bilibi_authz::PageWriterBinding>("base/authz.page_writer")?.bind(Arc::new(PageWriter(services.get(bilibi_agent_api::page::SERVICE)?)))?;
            let bound = Bound {
                grants: services.get("base/authz.grants")?,
                schedules: consent::schedules(services.get("base/schedule.store")?),
                subscribers: consent::subscribers(bilibi_module_registry::Catalog::discover(
                    &bilibi_module_registry::discover()?,
                )?.as_ref())?,
            };
            BOUND.set(bound).map_err(|_| bilibi_module_registry::RegistryError::Service("duplicate authz agent binding".into()))?;
            Ok(Arc::new(()))
        } }, bilibi_module_registry::Service { id: web::PAGES, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages { views: services.get(bilibi_grid::PAGE_VIEWS)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
            }))))
        } }],
    }
}

fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}

bilibi_authz::page_history!(
    "base/authz_agent",
    web::PAGES,
    ["index"],
    bilibi_authz::history::Shows::Owner {
        owner: &principals::AutomationHistory,
        query: &[],
    }
);
