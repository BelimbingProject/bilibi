//! Per-role AI Connect permission caps (`agent_access.role_permission_caps`).
//!
//! Each tenant stores one setting mapping stable role codes (built-in and
//! custom) to `"review"`, `"skip_review"`, or `"full"`. Missing role entries
//! default to `Full`. When an account holds several active roles, the highest
//! cap among them applies; an account with no active roles fails closed to
//! `Review`. Editing the cap requires `admin.agent.permission-cap.manage` and
//! goes through the shared `core.agent.role_cap.set` contract for both browser
//! and AI Connect callers. An AI connection may lower a cap; only the person
//! raises one, in the browser.
use crate::{permission_from_code, AgentAccess};
use bilibi_agent_api::{
    invalid,
    json::Output,
    page::{Call, PageContracts},
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_authz::roles::{active_role_codes, coded_roles, ActiveRoleCodes, CodedRole};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_settings::{Settings, Target};
use bilibi_system_instance::Instance;
use bilibi_tenancy::{AgentPermission, ProofClient, Scope};
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use tokio_postgres::GenericClient;

const ID: &str = "core/agent";
const PAGES_SERVICE: &str = "core/agent.pages";

/// Tenant setting mapping stable role codes to their highest AI Connect permission level.
pub const ROLE_PERMISSION_CAPS: &str = "agent_access.role_permission_caps";
/// Tenant capability controlling who may view and edit role permission caps.
pub const MANAGE_PERMISSION_CAPS: &str = "admin.agent.permission-cap.manage";
/// Agent operation listing all coded roles and their AI Connect permission caps.
pub const LIST_ROLE_CAPS: &str = "core.agent.role_cap.list";
/// Agent operation setting the highest AI Connect permission level for one role.
pub const SET_ROLE_CAP: &str = "core.agent.role_cap.set";
pub(crate) const CONFIRM_ROLE_CAP_EVENT: &str = "confirm_role_cap";

struct Ready {
    access: Arc<AgentAccess>,
    contracts: Arc<PageContracts>,
}

static READY: OnceLock<Ready> = OnceLock::new();

pub(crate) fn bind(
    access: Arc<AgentAccess>,
    contracts: Arc<PageContracts>,
) -> bilibi_module_registry::Result<()> {
    READY
        .set(Ready { access, contracts })
        .map_err(|_| RegistryError::Service("duplicate agent role-cap operation binding".into()))
}

fn ready() -> bilibi_agent_api::Result<&'static Ready> {
    READY
        .get()
        .ok_or_else(|| AgentError::Backend(Error::Internal))
}

pub(crate) fn valid_role_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 255
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Settings validator for `agent_access.role_permission_caps`.
pub(crate) fn setting_accepts(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    map.iter().all(|(code, level)| {
        valid_role_code(code)
            && level
                .as_str()
                .is_some_and(|raw| matches!(raw, "review" | "skip_review" | "full"))
    })
}

fn parse_caps(value: &Value) -> BTreeMap<String, AgentPermission> {
    let Some(map) = value.as_object() else {
        return BTreeMap::new();
    };
    map.iter()
        .filter_map(|(code, level)| {
            let level = level.as_str().and_then(|s| permission_from_code(s).ok())?;
            valid_role_code(code).then(|| (code.clone(), level))
        })
        .collect()
}

pub(crate) async fn read_caps(
    client: &dyn ProofClient,
    settings: &Settings,
    tenant: i64,
) -> Result<BTreeMap<String, AgentPermission>> {
    let value = settings
        .get_tenant(client, tenant, ROLE_PERMISSION_CAPS)
        .await?;
    Ok(parse_caps(&value))
}

/// Live effective AI Connect permission cap for `scope`'s account in its
/// current tenant and company. Missing role entries default to `Full`; the
/// highest cap across all active roles wins; an account with no active roles
/// fails closed to `Review`.
pub(crate) async fn effective_cap(
    client: &dyn ProofClient,
    settings: &Settings,
    scope: &Scope,
) -> Result<AgentPermission> {
    let caps = read_caps(client, settings, scope.tenant()).await?;
    let active = active_role_codes(client, scope).await?;
    Ok(cap_for(&caps, &active))
}

/// The cap `caps` gives an account holding `active` roles, by the rules of
/// [`effective_cap`].
pub(crate) fn cap_for(
    caps: &BTreeMap<String, AgentPermission>,
    active: &ActiveRoleCodes,
) -> AgentPermission {
    if !active.any {
        return AgentPermission::Review;
    }
    if active.has_uncoded {
        return AgentPermission::Full;
    }
    active
        .codes
        .iter()
        .map(|code| caps.get(code).copied().unwrap_or(AgentPermission::Full))
        .max()
        .unwrap_or(AgentPermission::Review)
}

/// One tenant role and its effective AI Connect permission cap.
#[derive(Clone, Debug)]
pub(crate) struct RoleCapEntry {
    pub id: i64,
    pub name: String,
    pub code: String,
    pub is_system: bool,
    pub cap: AgentPermission,
    pub explicit: bool,
}

pub(crate) async fn list_role_caps(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    scope: &Scope,
) -> Result<Vec<RoleCapEntry>> {
    let roles = coded_roles(client, scope).await?;
    let caps = read_caps(client, settings, scope.tenant()).await?;
    Ok(roles
        .into_iter()
        .map(|role| {
            let explicit = caps.contains_key(&role.code);
            let cap = caps
                .get(&role.code)
                .copied()
                .unwrap_or(AgentPermission::Full);
            RoleCapEntry {
                id: role.id,
                name: role.name,
                code: role.code,
                is_system: role.is_system,
                cap,
                explicit,
            }
        })
        .collect())
}

fn map_authz_error(error: Error) -> AgentError {
    match error {
        Error::Forbidden => AgentError::Forbidden,
        other => AgentError::Backend(other),
    }
}

fn parse_role_code(input: &Value) -> bilibi_agent_api::Result<String> {
    let code = input
        .get("role_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !valid_role_code(code) {
        return Err(invalid(
            "role_code",
            "Must be a valid role code (lowercase letters, digits, underscores).",
        ));
    }
    Ok(code.to_owned())
}

fn parse_level(input: &Value) -> bilibi_agent_api::Result<AgentPermission> {
    input
        .get("level")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("level", "Choose a permission level."))
        .and_then(|code| {
            permission_from_code(code)
                .map_err(|_| invalid("level", "Choose review, skip_review, or full."))
        })
}

async fn find_role(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    role_code: &str,
) -> bilibi_agent_api::Result<CodedRole> {
    coded_roles(client, scope)
        .await
        .map_err(AgentError::Backend)?
        .into_iter()
        .find(|role| role.code == role_code)
        .ok_or_else(|| invalid("role_code", "Role not found in this tenant."))
}

/// Raising what an AI connection may do is the person's decision, so an AI
/// may keep or lower a role's cap and is sent to the page to raise it.
async fn refuse_agent_raise(
    access: &AgentAccess,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    previous: AgentPermission,
    level: AgentPermission,
) -> bilibi_agent_api::Result<()> {
    if scope.agent().is_none() || level <= previous {
        return Ok(());
    }
    let instance = Instance::resolve(&access.settings, client).await?;
    Err(invalid(
        "level",
        format!(
            "Only a person can raise this limit. Ask them to change it at {}/settings/ai-connections.",
            instance.origin.trim_end_matches('/')
        ),
    ))
}

pub(crate) async fn set_role_cap_in(
    access: &AgentAccess,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    role_code: &str,
    level: AgentPermission,
) -> bilibi_agent_api::Result<RoleCapEntry> {
    bilibi_authz::authorize_key(tx.sql(), scope, MANAGE_PERMISSION_CAPS)
        .await
        .map_err(map_authz_error)?;
    let role = find_role(tx.sql(), scope, role_code).await?;
    // Connection rows first, then the setting, as a permission raise locks
    // them: a working-company change in flight finishes before the caps are
    // compared, and one that starts now waits for this write.
    access
        .pending_raises_in(tx.sql(), scope.tenant())
        .await
        .map_err(AgentError::Backend)?;
    access
        .settings
        .lock_tenant_override(tx, scope, ROLE_PERMISSION_CAPS)
        .await
        .map_err(AgentError::Backend)?;
    let before = read_caps(tx.sql(), &access.settings, scope.tenant())
        .await
        .map_err(AgentError::Backend)?;
    let mut caps = before.clone();
    let previous = caps
        .get(&role.code)
        .copied()
        .unwrap_or(AgentPermission::Full);
    refuse_agent_raise(access, tx.sql(), scope, previous, level).await?;
    if level == AgentPermission::Full {
        caps.remove(&role.code);
    } else {
        caps.insert(role.code.clone(), level);
    }
    if caps.is_empty() {
        access
            .settings
            .delete(tx, scope, Target::Tenant, ROLE_PERMISSION_CAPS)
            .await
            .map_err(AgentError::Backend)?;
    } else {
        let mut object = Map::with_capacity(caps.len());
        for (code, cap) in &caps {
            object.insert(code.clone(), json!(cap.code()));
        }
        access
            .settings
            .put(
                tx,
                scope,
                Target::Tenant,
                ROLE_PERMISSION_CAPS,
                Value::Object(object),
            )
            .await
            .map_err(AgentError::Backend)?;
    }
    let cancelled = if level < previous {
        access
            .cancel_capped_raises_in(tx, scope.tenant(), &before, &caps)
            .await
            .map_err(AgentError::Backend)?
    } else {
        Vec::new()
    };
    let tenant = scope.tenant();
    let connections = access.connections.clone();
    let confirmations = access.confirmations.clone();
    tx.after_commit(move || {
        for confirm_id in cancelled {
            let _ = confirmations.send(confirm_id);
        }
        let _ = connections.send(bilibi_ui::page::Change { tenant, user: None });
    });
    Ok(RoleCapEntry {
        id: role.id,
        name: role.name,
        code: role.code,
        is_system: role.is_system,
        cap: level,
        explicit: level != AgentPermission::Full,
    })
}

pub(crate) async fn set_role_cap_from_page(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    role_code: &str,
    level: AgentPermission,
) -> std::result::Result<(), AgentError> {
    let ready = ready()?;
    ready
        .contracts
        .submit(
            db,
            &Call {
                scope,
                credential,
                service: PAGES_SERVICE,
                event: CONFIRM_ROLE_CAP_EVENT,
                contract: SET_ROLE_CAP,
            },
            json!({
                "role_code": role_code,
                "level": level.code(),
            }),
        )
        .await
        .map(|_| ())
}

fn list_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn list_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "setting": { "type": "string" },
            "default_cap": { "type": "string" },
            "default_cap_label": { "type": "string" },
            "roles": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" },
                        "name": { "type": "string" },
                        "code": { "type": "string" },
                        "is_system": { "type": "boolean" },
                        "cap": { "type": "string" },
                        "cap_label": { "type": "string" },
                        "explicit": { "type": "boolean" }
                    }
                }
            }
        }
    })
}

fn set_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "role_code": {
                "type": "string",
                "description": "Stable role code (built-in or custom) from core.agent.role_cap.list."
            },
            "level": {
                "type": "string",
                "enum": ["review", "skip_review", "full"],
                "description": "Highest AI Connect permission level this role may choose: Ask before saving, Save without asking, or Full access."
            }
        },
        "required": ["role_code", "level"],
        "additionalProperties": false
    })
}

fn set_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "role_id": { "type": "integer" },
            "role_name": { "type": "string" },
            "role_code": { "type": "string" },
            "cap": { "type": "string" },
            "cap_label": { "type": "string" },
            "explicit": { "type": "boolean" }
        }
    })
}

struct ListRoleCaps;

impl ReadHandler for ListRoleCaps {
    fn owner(&self) -> &'static str {
        ID
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = &ready()?.access;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_key(sql, scope, MANAGE_PERMISSION_CAPS)
                .await
                .map_err(map_authz_error)?;
            let roles = list_role_caps(sql, &access.settings, scope)
                .await
                .map_err(AgentError::Backend)?;
            let entries: Vec<Value> = roles
                .into_iter()
                .map(|role| {
                    json!({
                        "id": role.id,
                        "name": role.name,
                        "code": role.code,
                        "is_system": role.is_system,
                        "cap": role.cap.code(),
                        "cap_label": role.cap.label(),
                        "explicit": role.explicit,
                    })
                })
                .collect();
            Ok(Output::from(json!({
                "setting": ROLE_PERMISSION_CAPS,
                "default_cap": AgentPermission::Full.code(),
                "default_cap_label": AgentPermission::Full.label(),
                "roles": entries,
            })))
        })
    }
}

struct SetRoleCap;

impl WriteHandler for SetRoleCap {
    fn owner(&self) -> &'static str {
        ID
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            "/settings/ai-connections",
        ))
    }
    fn reduces_agent_permission(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = &ready()?.access;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_key(sql, scope, MANAGE_PERMISSION_CAPS)
                .await
                .map_err(map_authz_error)?;
            let role_code = parse_role_code(input)?;
            let level = parse_level(input)?;
            let role = find_role(sql, scope, &role_code).await?;
            let caps = read_caps(sql, &access.settings, scope.tenant())
                .await
                .map_err(AgentError::Backend)?;
            let previous = caps
                .get(&role.code)
                .copied()
                .unwrap_or(AgentPermission::Full);
            refuse_agent_raise(access, sql, scope, previous, level).await?;
            Ok(Output::from(json!({
                "summary": format!(
                    "Set highest AI Connect permission for {} ({}) to {}",
                    role.name,
                    role.code,
                    level.label()
                ),
                "role_id": role.id,
                "role_name": role.name,
                "role_code": role.code,
                "previous_cap": previous.code(),
                "previous_cap_label": previous.label(),
                "cap": level.code(),
                "cap_label": level.label(),
                "effects": [
                    "Lowering a role cap takes effect immediately for all active AI connections under that role and requires no 2FA.",
                    "Lowering a role cap permanently cancels pending permission raises that it puts above the new cap. Restoring the cap does not reopen them; the person requests a new confirmation.",
                    "When a person holds several active roles, the highest cap among those roles applies."
                ]
            })))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = &ready()?.access;
            let role_code = parse_role_code(input)?;
            let level = parse_level(input)?;
            let updated = set_role_cap_in(access, tx, scope, &role_code, level).await?;
            Ok(Output::from(json!({
                "role_id": updated.id,
                "role_name": updated.name,
                "role_code": updated.code,
                "cap": updated.cap.code(),
                "cap_label": updated.cap.label(),
                "explicit": updated.explicit,
            })))
        })
    }
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.role_caps",
        Provenance { module: ID, source: file!(), line: line!() },
        &Definitions {
            operations: &[
                Operation {
                    key: LIST_ROLE_CAPS,
                    title: "List AI Connect role permission caps",
                    summary: "List built-in and custom roles in this tenant and the highest AI Connect permission level each role may choose (defaults to Full access). Requires admin.agent.permission-cap.manage.",
                    keywords: &["ai", "permissions", "role", "cap", "limit", "policy"],
                    capability: SIGNED_IN,
                    input: list_input_schema,
                    output: list_output_schema,
                    handler: Handler::Read(&ListRoleCaps),
                    channels: Channels::Every,
                    step_up: &[],
                },
                Operation {
                    key: SET_ROLE_CAP,
                    title: "Set AI Connect role permission cap",
                    summary: "Cap the highest AI Connect permission level a built-in or custom role may choose in this tenant (Ask before saving, Save without asking, or Full access). Lowering takes effect immediately. Only a person can raise a cap, at /settings/ai-connections.",
                    keywords: &["ai", "permissions", "role", "cap", "limit", "policy"],
                    capability: MANAGE_PERMISSION_CAPS,
                    input: set_input_schema,
                    output: set_output_schema,
                    handler: Handler::SafeWrite(&SetRoleCap),
                    channels: Channels::Every,
                    step_up: &[],
                },
            ],
            guides: &[],
        },
    )
}
