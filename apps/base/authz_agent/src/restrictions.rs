//! Reviewed field-restriction writes, using the Authz owner transaction.
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS,
};
use bilibi_authz::restrictions::{
    FieldRestrictions, Mode, Removed, MANAGE, REMOVED_EVENT, SET_EVENT,
};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
const MODULE: &str = "base/authz_agent";
pub const SET: &str = "base.authz_agent.field_restriction.set";
pub const REMOVE: &str = "base.authz_agent.field_restriction.remove";
const READ: &str = "base.authz_agent.field_restriction.read";
static OWNER: OnceLock<Arc<FieldRestrictions>> = OnceLock::new();
pub fn bind(owner: Arc<FieldRestrictions>) -> bilibi_module_registry::Result<()> {
    OWNER.set(owner).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate field restriction owner".into())
    })
}
fn owner() -> Result<&'static FieldRestrictions> {
    OWNER.get().map(Arc::as_ref).ok_or(Error::Internal)
}
fn fields(input: &Value) -> Result<Vec<(String, String)>> {
    let fields: Vec<(String, String)> =
        serde_json::from_value(input["fields"].clone()).map_err(|_| Error::Invalid)?;
    if fields.is_empty()
        || fields.len() > bilibi_authz::restrictions::MAX_FIELDS
        || fields.iter().any(|(table, field)| {
            table.is_empty() || field.is_empty() || table.len() > 200 || field.len() > 200
        })
    {
        return Err(Error::Invalid);
    }
    Ok(fields)
}
fn roles(input: &Value) -> Result<Vec<i64>> {
    serde_json::from_value(input["roles"].clone()).map_err(|_| Error::Invalid)
}
fn mode(input: &Value) -> Result<Mode> {
    input["mode"]
        .as_str()
        .and_then(Mode::parse)
        .ok_or(Error::Invalid)
}
fn removal_gone(snapshot: &Value) -> bool {
    snapshot.as_array().is_some_and(|items| {
        !items.is_empty()
            && items.iter().all(|item| {
                item.get("rows")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            })
    })
}
struct Read;
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        MODULE
    }
    /// Catalog, saved rows, role choices and the selected snapshot are one read.
    fn requires_transaction(&self) -> bool {
        true
    }
    fn isolation(&self) -> tokio_postgres::IsolationLevel {
        tokio_postgres::IsolationLevel::RepeatableRead
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let tx = client.transaction().ok_or(Error::Internal)?;
            let selected = if input["fields"].is_null() {
                Vec::new()
            } else {
                fields(input)?
            };
            let snapshot = owner()?.snapshot_on(tx, scope, &selected).await?;
            let catalog = bilibi_authz::field_catalog::tenant_catalog(tx, scope).await?;
            let restrictions: Vec<_> = owner()?.list_on(tx, scope, &catalog).await?
                .into_iter().map(|row| json!({
                    "table_id":row.table_id,"table_label":row.table_label,
                    "field_id":row.field_id,"field_label":row.field_label,
                    "restrictable":row.restrictable,"maskable":row.maskable,
                    "mode":row.mode.as_str(),"role_ids":row.role_ids,"role_names":row.role_names,
                })).collect();
            let roles: Vec<_> = owner()?
                .roles_on(tx, scope)
                .await?
                .into_iter()
                .map(|role| {
                    json!({
                        "id":role.id,"name":role.name,"is_system":role.is_system,
                    })
                })
                .collect();
            let catalog: Vec<_> = catalog
                .tables()
                .iter()
                .map(|table| {
                    let fields: Vec<_> = table.fields.iter().map(|field| json!({
                    "field_id":field.id,"label":field.label,"maskable":field.personal.is_some(),
                })).collect();
                    json!({"table_id":table.id,"label":table.label,"fields":fields})
                })
                .collect();
            Ok(json!({"snapshot":snapshot,"catalog":catalog,"restrictions":restrictions,"roles":roles}).into())
        })
    }
}
struct Write(bool);
impl WriteHandler for Write {
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn plan_companions(&self) -> &'static [&'static str] {
        if self.0 {
            &[SET]
        } else {
            &[REMOVE]
        }
    }
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            "/authz/field-restrictions",
        ))
    }
    fn audit_event<'a>(&self, _operation: &'a str) -> Option<&'a str> {
        Some(if self.0 { REMOVED_EVENT } else { SET_EVENT })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let fields = fields(input)?;
            if self.0 && fields.len() != 1 {
                return Err(Error::Invalid.into());
            }
            let sql = client.transaction().ok_or(Error::Internal)?;
            let selected_roles = if self.0 { Vec::new() } else { roles(input)? };
            let selected_mode = if self.0 { Mode::Withhold } else { mode(input)? };
            if !self.0 {
                owner()?
                    .validate_on(sql, scope, &fields, &selected_roles, selected_mode)
                    .await?;
            }
            let unique_fields: std::collections::BTreeSet<_> = fields.iter().collect();
            for (table, field) in &unique_fields {
                let subject = format!("{}:{table}{field}", table.len());
                if client.preview_value_reserved("authz.field-restriction", &subject) {
                    return Err(bilibi_agent_api::invalid(
                        "fields",
                        "Review each field restriction once per plan.",
                    ));
                }
            }
            let before = owner()?.snapshot_on(sql, scope, &fields).await?;
            if before != input["expected"] {
                return Err(Error::Conflict.into());
            }
            for (table, field) in unique_fields {
                let subject = format!("{}:{table}{field}", table.len());
                if !client.reserve_preview_value("authz.field-restriction", &subject) {
                    return Err(bilibi_agent_api::invalid(
                        "fields",
                        "Review each field restriction once per plan.",
                    ));
                }
            }
            if self.0 && removal_gone(&before) {
                return Err(Error::NotFound.into());
            }
            if !self.0
                && owner()?
                    .set_is_unchanged(sql, scope, &fields, &selected_roles, selected_mode)
                    .await?
            {
                return Ok(FieldRestrictions::unchanged_set(
                    &fields,
                    &selected_roles,
                    selected_mode,
                )
                .into());
            }
            Ok(json!({"summary":if self.0 { "Remove field restriction" } else { "Change field restrictions" },"fields":fields,"before":before,"roles":input.get("roles"),"mode":input.get("mode")}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let fields = fields(input)?;
            owner()?
                .check_snapshot_in(tx, scope, &fields, &input["expected"])
                .await?;
            if self.0 {
                if fields.len() != 1 {
                    return Err(Error::Invalid.into());
                }
                if owner()?
                    .remove_in(tx, scope, &fields[0].0, &fields[0].1)
                    .await?
                    == Removed::NotFound
                {
                    return Err(Error::NotFound.into());
                }
            } else {
                let selected_roles = roles(input)?;
                let selected_mode = mode(input)?;
                if owner()?
                    .set_is_unchanged(tx.sql(), scope, &fields, &selected_roles, selected_mode)
                    .await?
                {
                    return Ok(FieldRestrictions::unchanged_set(
                        &fields,
                        &selected_roles,
                        selected_mode,
                    )
                    .into());
                }
                owner()?
                    .put_many_mode_in(tx, scope, &fields, &selected_roles, selected_mode)
                    .await?;
            }
            Ok(json!({"fields":fields}).into())
        })
    }
}
fn field_schema() -> Value {
    json!({"type":"array","items":{"type":"array","items":{"type":"string","maxLength":200}}})
}
fn read_input() -> Value {
    json!({"type":"object","properties":{"fields":field_schema()}})
}
fn set_input() -> Value {
    json!({"type":"object","required":["fields","roles","mode","expected"],"properties":{"fields":field_schema(),"roles":{"type":"array","items":{"type":"integer","minimum":1}},"mode":{"type":"string","enum":["withhold","mask"]},"expected":{"type":"array","items":{}}}})
}
fn remove_input() -> Value {
    json!({"type":"object","required":["fields","expected"],"properties":{"fields":field_schema(),"expected":{"type":"array","items":{}}}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! { Contribution::new(DEFINITIONS, "base/authz_agent.field_restrictions", Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions { operations: &[
    Operation { key:READ,title:"Read field restrictions",summary:"Read the current restriction snapshot and available fields before reviewing a change.",keywords:&["field","restriction","mask"],capability:bilibi_agent_api::SIGNED_IN,input:read_input,output,handler:Handler::Read(&Read),channels:Channels::Every,step_up:&[] },
    Operation { key:SET,title:"Change field restrictions",summary:"Set the roles and withholding mode for fields using the snapshot from field_restriction.read.",keywords:&["field","restriction","mask"],capability:MANAGE,input:set_input,output,handler:Handler::SafeWrite(&Write(false)),channels:Channels::Every,step_up:&[] },
    Operation { key:REMOVE,title:"Remove a field restriction",summary:"Remove one restriction using the snapshot from field_restriction.read.",keywords:&["field","restriction","remove"],capability:MANAGE,input:remove_input,output,handler:Handler::SafeWrite(&Write(true)),channels:Channels::Every,step_up:&[] },
], guides:&[] }) }
