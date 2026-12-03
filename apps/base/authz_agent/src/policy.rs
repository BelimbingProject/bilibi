//! Reviewed 2FA policy changes through the Step-up owner.
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_step_up::{Mode, StepUp, POLICY_UPDATE};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
const MODULE: &str = "base/authz_agent";
const MANAGE: &str = "admin.authz.step-up.manage";
pub const SET: &str = "base.authz_agent.step_up_policy.set";
const READ: &str = "base.authz_agent.step_up_policy.read";
static OWNER: OnceLock<Arc<StepUp>> = OnceLock::new();
pub fn bind(owner: Arc<StepUp>) -> bilibi_module_registry::Result<()> {
    OWNER.set(owner).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate step-up policy owner".into())
    })
}
fn owner() -> Result<&'static StepUp> {
    OWNER.get().map(Arc::as_ref).ok_or(Error::Internal)
}
fn kind(input: &Value) -> Result<&str> {
    input["kind"]
        .as_str()
        .filter(|s| ["mode", "floor", "window", "limits"].contains(s))
        .ok_or(Error::Invalid)
}
fn key(input: &Value) -> Result<&str> {
    input["key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Error::Invalid)
}
fn number(input: &Value, field: &str) -> Result<i64> {
    input[field].as_i64().ok_or(Error::Invalid)
}
fn choice(input: &Value) -> Result<Option<Mode>> {
    match &input["mode"] {
        Value::Null => Ok(None),
        Value::String(s) => Mode::parse(s).map(Some).ok_or(Error::Invalid),
        _ => Err(Error::Invalid),
    }
}
fn floor(input: &Value) -> Result<Option<bool>> {
    match &input["floor"] {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(Error::Invalid),
    }
}
struct Read;
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, MANAGE).await?;
            let sql = client.sql_client().await?;
            let window = owner()?.window_on(client, scope).await?;
            let window = bilibi_step_up::window_snapshot(client, scope, window).await?;
            let snapshots = owner()?.policy_snapshots_on(sql, scope).await?;
            let mut rules = Vec::new();
            for rule in owner()?.rules(scope).await? {
                let key = rule.declared.operation.key;
                rules.push(json!({"key":key,"label":rule.declared.operation.label,"snapshot":snapshots[key],"effective":rule.effective.as_str(),"floor":rule.floor}));
            }
            Ok(json!({"window":window,"operations":rules}).into())
        })
    }
}
struct Write;
impl WriteHandler for Write {
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn audit_event<'a>(&self, _operation: &'a str) -> Option<&'a str> {
        Some(POLICY_UPDATE)
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, MANAGE).await?;
            let kind = kind(input)?;
            if ["floor", "limits"].contains(&kind) {
                bilibi_tenancy::prove_owner(client, scope).await?;
            }
            let sql = client.sql_client().await?;
            let before = match kind {
                "mode" => {
                    owner()?
                        .validate_mode_on(sql, scope, key(input)?, choice(input)?)
                        .await?;
                    owner()?.policy_snapshot_on(sql, scope, key(input)?).await?
                }
                "floor" => {
                    let _ = floor(input)?;
                    owner()?.validate_floor(key(input)?)?;
                    owner()?.policy_snapshot_on(sql, scope, key(input)?).await?
                }
                _ => {
                    owner()?
                        .validate_window_on(
                            client,
                            scope,
                            number(input, "minutes")?,
                            number(input, "hours")?,
                            kind == "limits",
                        )
                        .await?;
                    let window = owner()?.window_on(client, scope).await?;
                    bilibi_step_up::window_snapshot(client, scope, window).await?
                }
            };
            if before != input["expected"] {
                return Err(Error::Conflict.into());
            }
            let reserved = match kind {
                "mode" | "floor" => client.reserve_preview_value("authz.step-up.rule", key(input)?),
                _ => client.reserve_preview_value("authz.step-up.window", "window"),
            };
            if !reserved {
                return Err(bilibi_agent_api::invalid(
                    "kind",
                    "Review each 2FA rule or window once per plan.",
                ));
            }
            Ok(json!({"summary":"Change 2FA requirements", "kind":kind,"key":input.get("key"),"before":before,"mode":input.get("mode"),"floor":input.get("floor"),"minutes":input.get("minutes"),"hours":input.get("hours"),"step_up":[POLICY_UPDATE]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(tx.sql(), scope, MANAGE).await?;
            let kind = kind(input)?;
            if ["floor", "limits"].contains(&kind) {
                bilibi_tenancy::prove_owner(tx.sql(), scope).await?;
            }
            let target = match kind {
                "mode" => format!(
                    "{} tenant:{}",
                    key(input)?,
                    choice(input)?.map_or("default", Mode::as_str)
                ),
                "floor" => format!("{} floor:{:?}", key(input)?, floor(input)?),
                _ => format!(
                    "{} window:{}m cap:{}h",
                    if kind == "limits" {
                        "installation"
                    } else {
                        "tenant"
                    },
                    number(input, "minutes")?,
                    number(input, "hours")?
                ),
            };
            owner()?.require(scope, POLICY_UPDATE, &target).await?;
            match kind {
                "mode" => {
                    owner()?
                        .check_policy_snapshot_in(tx, scope, key(input)?, &input["expected"])
                        .await?;
                    owner()?
                        .set_mode(tx, scope, key(input)?, choice(input)?)
                        .await?;
                }
                "floor" => {
                    owner()?
                        .check_policy_snapshot_in(tx, scope, key(input)?, &input["expected"])
                        .await?;
                    owner()?
                        .set_floor(tx, scope, key(input)?, floor(input)?)
                        .await?;
                }
                "window" => {
                    owner()?
                        .check_window_snapshot_in(tx, scope, &input["expected"])
                        .await?;
                    owner()?
                        .set_window(
                            tx,
                            scope,
                            number(input, "minutes")?,
                            number(input, "hours")?,
                        )
                        .await?;
                }
                _ => {
                    owner()?
                        .check_window_snapshot_in(tx, scope, &input["expected"])
                        .await?;
                    owner()?
                        .set_limits(
                            tx,
                            scope,
                            number(input, "minutes")?,
                            number(input, "hours")?,
                        )
                        .await?;
                }
            }
            Ok(json!({"kind":kind}).into())
        })
    }
}
fn read_input() -> Value {
    json!({"type":"object","properties":{}})
}
fn write_input() -> Value {
    json!({"type":"object","required":["kind","expected"],"properties":{"kind":{"type":"string","enum":["mode","floor","window","limits"]},"key":{"type":"string","maxLength":200},"mode":{"type":"string","nullable":true,"enum":["off","on","every_time"]},"floor":{"type":"boolean","nullable":true},"minutes":{"type":"integer"},"hours":{"type":"integer"},"expected":{"type":"object","additionalProperties":true}}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! { Contribution::new(DEFINITIONS, "base/authz_agent.step_up_policy", Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions { operations: &[
    Operation { key:READ,title:"Read 2FA policy",summary:"Read the current operation choices and windows before a policy change.",keywords:&["2fa","step-up","policy"],capability:bilibi_agent_api::SIGNED_IN,input:read_input,output,handler:Handler::Read(&Read),channels:Channels::Every,step_up:&[] },
    Operation { key:SET,title:"Change 2FA policy",summary:"Change an operation requirement or the 2FA window using the latest reviewed snapshot.",keywords:&["2fa","step-up","policy"],capability:MANAGE,input:write_input,output,handler:Handler::SafeWrite(&Write),channels:Channels::Every,step_up:&[POLICY_UPDATE] },
], guides:&[] }) }
