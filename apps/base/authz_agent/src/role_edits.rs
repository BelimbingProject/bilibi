//! Changing and deleting a custom role (`base.authz_agent.role.update` and
//! `.delete`): the review reads what the change does, and the commit runs it
//! through `Grants` on the plan's transaction. The role page calls the same
//! contracts.
use super::{positive, role, role_errors, role_json, staff, Bound, STEP_UP_ROLE_CAPABILITY};
use bilibi_authz::{grants::Grants, roles};
use bilibi_database::{Error, MutationTransaction};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

/// The capability keys an edit lists, each a staff capability.
fn listed_capabilities(grants: &Grants, input: &Value) -> bilibi_agent_api::Result<Vec<String>> {
    let mut keys = std::collections::BTreeSet::new();
    for (at, key) in input["capabilities"]
        .as_array()
        .ok_or_else(|| {
            bilibi_agent_api::invalid("capabilities", "must be a list of capability keys")
        })?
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
        keys.insert(key.to_owned());
    }
    Ok(keys.into_iter().collect())
}

/// The custom role an edit or delete names; a system role is refused.
async fn custom_role(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<roles::RoleDetails> {
    let details = role(client, scope, positive(input, "role_id")?).await?;
    if details.role.is_system {
        return Err(bilibi_agent_api::invalid(
            "role_id",
            "is a system role; reconciliation owns it",
        ));
    }
    Ok(details)
}

/// The label and description an edit leaves the role with: the input's,
/// trimmed as the Roles page trims them, or the stored ones.
fn edited_text(input: &Value, field: &str, current: &str) -> Option<String> {
    input
        .get(field)
        .filter(|value| !value.is_null())
        .map(|_| bilibi_agent_api::text_field(input, field).trim().to_owned())
        .filter(|value| value != current)
}

/// What `base.authz_agent.role.update` changes, read without writing.
pub(super) async fn review_update(
    bound: &Bound,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let details = custom_role(client, scope, input).await?;
    let name = edited_text(input, "name", &details.role.name);
    let description = edited_text(input, "description", &details.role.description);
    if name.is_some() || description.is_some() {
        let errors = bound
            .grants
            .check_role_update(
                client,
                scope,
                details.role.id,
                name.as_deref().unwrap_or(&details.role.name),
                description.as_deref().unwrap_or(&details.role.description),
            )
            .await?;
        if !errors.is_empty() {
            return Err(role_errors(errors));
        }
    }
    let changes = match input.get("capabilities") {
        None | Some(Value::Null) => Default::default(),
        Some(_) => {
            let keys = listed_capabilities(&bound.grants, input)?;
            bound
                .grants
                .check_role_capabilities(client, scope, details.role.id, &keys)
                .await?
        }
    };
    let mut parts = Vec::new();
    if let Some(name) = &name {
        parts.push(format!("rename it to {name}"));
    }
    if description.is_some() {
        parts.push("change its description".to_owned());
    }
    if !changes.added.is_empty() {
        parts.push(format!("grant {} capabilities", changes.added.len()));
    }
    if !changes.removed.is_empty() {
        parts.push(format!("remove {} capabilities", changes.removed.len()));
    }
    let summary = if parts.is_empty() {
        format!("Leave the {} role as it is", details.role.name)
    } else {
        format!(
            "Change the {} role: {}",
            details.role.name,
            parts.join(", ")
        )
    };
    Ok(json!({
        "summary": summary,
        "role": role_json(&details.role),
        "name": name, "description": description,
        "current_name": details.role.name, "current_description": details.role.description,
        "capabilities_added": changes.added, "capabilities_removed": changes.removed,
        "step_up": if changes.is_empty() { vec![] } else { vec![STEP_UP_ROLE_CAPABILITY] },
    }))
}

/// What `base.authz_agent.role.delete` deletes, read without writing.
pub(super) async fn review_delete(
    bound: &Bound,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let details = custom_role(client, scope, input).await?;
    bound
        .grants
        .check_role_delete(client, scope, details.role.id)
        .await?;
    Ok(json!({
        "summary": format!("Delete the {} role", details.role.name),
        "role": role_json(&details.role),
        "capabilities": details.capabilities.iter().map(|held| held.key.clone()).collect::<Vec<_>>(),
        "step_up": [],
    }))
}

/// The reviewed change, on the plan's transaction.
pub(super) async fn commit_update(
    grants: &Grants,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &Value,
    facts: &Value,
) -> bilibi_agent_api::Result<()> {
    let role = facts["role"]["id"].as_i64().ok_or(Error::Internal)?;
    if facts["name"].is_string() || facts["description"].is_string() {
        let text = |field: &str, current: &str| facts[field].as_str().unwrap_or(current).to_owned();
        let name = text("name", facts["current_name"].as_str().unwrap_or_default());
        let description = text(
            "description",
            facts["current_description"].as_str().unwrap_or_default(),
        );
        let errors = grants
            .update_role_in(tx, scope, role, &name, &description)
            .await?;
        if !errors.is_empty() {
            return Err(role_errors(errors));
        }
    }
    if input
        .get("capabilities")
        .is_some_and(|value| !value.is_null())
    {
        let keys = listed_capabilities(grants, input)?;
        grants
            .set_role_capabilities_in(tx, scope, role, &keys)
            .await?;
    }
    Ok(())
}

/// The reviewed delete, on the plan's transaction.
pub(super) async fn commit_delete(
    grants: &Grants,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    facts: &Value,
) -> bilibi_agent_api::Result<()> {
    let role = facts["role"]["id"].as_i64().ok_or(Error::Internal)?;
    grants.delete_role_in(tx, scope, role).await?;
    Ok(())
}

pub(super) fn update_schema() -> Value {
    json!({"type":"object","required":["role_id"],"properties":{
        "role_id":super::id_schema(),
        "name":{"type":"string","maxLength":255,"description":"The new label. Omit to keep it. The code stays as created."},
        "description":{"type":"string","maxLength":1000,"description":"The new description. Omit to keep it; an empty string clears it."},
        "capabilities":{"type":"array","items":super::capability_schema(),"description":"The complete list of capability keys the role grants after the change. Added keys reach all records; kept keys keep their reach. Omit to keep them."}
    }})
}

pub(super) fn delete_schema() -> Value {
    json!({"type":"object","required":["role_id"],"properties":{"role_id":super::id_schema()}})
}
