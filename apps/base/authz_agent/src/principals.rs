//! Reviewed administration of the installed vocabulary's named principals.
use crate::{Bound, SYSTEM_LIST};
use bilibi_authz::{
    authorize_key, effective_capabilities_in_company, effective_system, system_default, Effective,
    Reach,
};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::GenericClient;

pub const LIST: &str = "base.authz_agent.system_principal.list";
pub const SET: &str = "base.authz_agent.system_principal.set";
const GRANT: &str = "admin.authz.system-principal.grant";
const REVOKE: &str = "admin.authz.system-principal.revoke";

fn capability_description(vocabulary: &bilibi_authz::Vocabulary, key: &str) -> &'static str {
    vocabulary
        .capabilities
        .get(key)
        .map_or("", |owned| owned.definition.description)
}

fn rule(current: &Effective, key: &str) -> &'static str {
    if current.direct_denied.contains(key) {
        "deny"
    } else if current.direct_allowed.contains(key) {
        "allow"
    } else {
        "clear"
    }
}

pub(crate) async fn list(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Value> {
    authorize_key(client, scope, SYSTEM_LIST).await?;
    let actor = effective_capabilities_in_company(client, scope, scope.user(), None).await?;
    let vocabulary = bound.grants.vocabulary();
    let mut companies = HashMap::<(String, String), Vec<i64>>::new();
    let mut all_ids = Vec::new();
    for row in client
        .query(
            "SELECT principal, capability, company_ids FROM authz_system_grants WHERE tenant_id=$1",
            &[&scope.tenant()],
        )
        .await?
    {
        let ids: Vec<i64> = row.get(2);
        all_ids.extend_from_slice(&ids);
        companies.insert((row.get(0), row.get(1)), ids);
    }
    let names = bound.grants.company_names(client, scope, &all_ids).await?;
    let mut entries = Vec::new();
    for principal in vocabulary.system_principals.values() {
        let current = effective_system(client, scope.tenant(), principal.name).await?;
        for key in principal.capabilities {
            let company_ids = companies
                .get(&(principal.name.to_owned(), (*key).to_owned()))
                .cloned()
                .unwrap_or_default();
            let company_names: Vec<String> = company_ids
                .iter()
                .map(|id| names.get(id).cloned().unwrap_or_else(|| format!("#{id}")))
                .collect();
            let rule = rule(&current, key);
            let can_allow = actor.allowed.contains(GRANT) && actor.reaches(key, Reach::All);
            // Clearing a deny gives the key back, so it takes what an allow takes.
            let can_clear = actor.allowed.contains(REVOKE) && (rule != "deny" || can_allow);
            entries.push(json!({
                "principal": principal.name, "capability": key,
                "capability_description": capability_description(vocabulary, key),
                "rule": rule, "granted": current.allowed.contains(key),
                "company_ids": company_ids,
                "company_names": company_names,
                "can_allow": can_allow,
                "can_deny": actor.allowed.contains(GRANT),
                "can_clear": can_clear,
            }));
        }
    }
    Ok(json!({"entries": entries}))
}

pub(crate) async fn review(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    authorize_key(client, scope, SYSTEM_LIST).await?;
    bound
        .grants
        .verify_principal(client, scope, scope.user())
        .await?;
    let principal = input["principal"].as_str().unwrap_or_default();
    let key = input["capability"].as_str().unwrap_or_default();
    let declaration = bound
        .grants
        .vocabulary()
        .system_principals
        .get(principal)
        .ok_or_else(|| {
            bilibi_agent_api::invalid("principal", "is not an installed system principal")
        })?;
    if !declaration.capabilities.contains(&key) {
        return Err(bilibi_agent_api::invalid(
            "capability",
            "is outside this principal's declared bounds",
        ));
    }
    let next = input["rule"].as_str().unwrap_or_default();
    let expected = input["expected_rule"].as_str().unwrap_or_default();
    if !["allow", "deny", "clear"].contains(&next) {
        return Err(bilibi_agent_api::invalid(
            "rule",
            "must be allow, deny or clear",
        ));
    }
    if !["allow", "deny", "clear"].contains(&expected) {
        return Err(bilibi_agent_api::invalid(
            "expected_rule",
            "must be the stored rule from the latest read",
        ));
    }
    // These are exactly the owner's gates: a stored deny is a grant rule;
    // removing either stored rule requires revoke authority, and clearing a
    // deny gives the key back, so it also takes what an allow takes. A stale
    // `expected_rule` is refused below.
    authorize_key(client, scope, if next == "clear" { REVOKE } else { GRANT }).await?;
    if next == "allow" || (next == "clear" && expected == "deny") {
        authorize_key(client, scope, GRANT).await?;
        if !effective_capabilities_in_company(client, scope, scope.user(), None)
            .await?
            .reaches(key, Reach::All)
        {
            return Err(Error::Forbidden.into());
        }
    }
    let requested = company_ids(input, next)?;
    let normalized = match requested {
        Some(ids) => Some(
            bound
                .grants
                .prove_system_companies(client, scope, &ids)
                .await
                .map_err(|error| match error {
                    Error::NotFound => bilibi_agent_api::invalid(
                        "company_ids",
                        "names a company that is not in this tenant",
                    ),
                    Error::Forbidden => {
                        bilibi_agent_api::invalid("company_ids", "names an archived company")
                    }
                    Error::Invalid => bilibi_agent_api::invalid(
                        "company_ids",
                        "must be at most 100 positive company ids",
                    ),
                    other => other.into(),
                })?,
        ),
        None => None,
    };
    let current = effective_system(client, scope.tenant(), principal).await?;
    if rule(&current, key) != expected {
        return Err(Error::Conflict.into());
    }
    let mut current_company_ids: Vec<i64> = client
        .query_opt(
            "SELECT company_ids FROM authz_system_grants WHERE tenant_id=$1 AND principal=$2 AND capability=$3",
            &[&scope.tenant(), &principal, &key],
        )
        .await
        .map_err(Error::from)?
        .map(|row| row.get(0))
        .unwrap_or_default();
    current_company_ids.sort_unstable();
    if let Some(mut expected_companies) = optional_company_ids(input, "expected_company_ids")? {
        expected_companies.sort_unstable();
        expected_companies.dedup();
        if current_company_ids != expected_companies {
            return Err(Error::Conflict.into());
        }
    }
    let mut name_ids = current_company_ids.clone();
    if let Some(ids) = &normalized {
        name_ids.extend_from_slice(ids);
    }
    let names = bound.grants.company_names(client, scope, &name_ids).await?;
    let resolve = |ids: &[i64]| -> Vec<String> {
        ids.iter()
            .map(|id| names.get(id).cloned().unwrap_or_else(|| format!("#{id}")))
            .collect()
    };
    let company_names = normalized.as_deref().map(resolve);
    let current_company_names = resolve(&current_company_ids);
    let summary = match (&company_names, next) {
        (Some(names), "allow") if names.is_empty() => format!(
            "Set {key} on system principal {principal} to {next} in this tenant (no named companies)"
        ),
        (Some(names), "allow") => format!(
            "Set {key} on system principal {principal} to {next} in this tenant (companies: {})",
            names.join(", ")
        ),
        (_, rule) if rule != "allow" && !current_company_names.is_empty() => format!(
            "Set {key} on system principal {principal} to {next} in this tenant (clears named companies: {})",
            current_company_names.join(", ")
        ),
        _ => format!("Set {key} on system principal {principal} to {next} in this tenant"),
    };
    Ok(json!({
        "summary": summary,
        "principal": principal, "capability": key,
        "capability_description": capability_description(bound.grants.vocabulary(), key),
        "rule": next,
        "current_rule": expected, "currently_granted": current.allowed.contains(key),
        "default_granted": system_default(client, scope.tenant(), key).await?,
        "company_ids": normalized,
        "company_names": company_names,
        "current_company_ids": current_company_ids,
        "current_company_names": current_company_names,
        "step_up": [crate::STEP_UP_SYSTEM],
    }))
}

/// `None` leaves the stored list. A present list, including an empty one,
/// replaces it, and only an allow may pass one.
fn company_ids(input: &Value, rule: &str) -> bilibi_agent_api::Result<Option<Vec<i64>>> {
    let Some(ids) = optional_company_ids(input, "company_ids")? else {
        return Ok(None);
    };
    if rule != "allow" {
        return Err(bilibi_agent_api::invalid(
            "company_ids",
            "is only set when the rule is allow",
        ));
    }
    Ok(Some(ids))
}

fn optional_company_ids(input: &Value, field: &str) -> bilibi_agent_api::Result<Option<Vec<i64>>> {
    let Some(value) = input.get(field) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(bilibi_agent_api::invalid(
            field,
            "must be a list of company ids",
        ));
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_i64() else {
            return Err(bilibi_agent_api::invalid(
                field,
                "must be a list of company ids",
            ));
        };
        ids.push(id);
    }
    Ok(Some(ids))
}

pub(crate) fn input_schema() -> Value {
    let rule = json!({"type":"string","enum":["allow","deny","clear"]});
    json!({"type":"object","required":["principal","capability","rule","expected_rule"],"properties":{
        "principal":{"type":"string","maxLength":200},
        "capability":{"type":"string","maxLength":255},
        "rule":rule,"expected_rule":rule,
        "expected_company_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"Optional concurrency guard from the latest read: refuses Conflict if the stored company_ids changed."},
        "company_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"On allow only. Up to 100 companies this principal may file a document under. Omit, or pass null, to leave the stored list. An empty list names no company. Refused on deny or clear. Naming companies does not narrow other authorization decisions."},
    }})
}

pub(crate) fn output_schema() -> Value {
    json!({"type":"object","description":"Installed principal/capability pairs with stored rule (allow, deny or clear), effective access (every declared pair is held unless the rule is deny), company_ids (companies an allow names for filing; empty names none) and this administrator's allowed actions. Use the stored rule as expected_rule when planning a change."})
}

/// The History of the Automation access page: what each automatic job may do,
/// for whoever may allow or withdraw it.
pub(crate) struct AutomationHistory;
impl bilibi_authz::history::HistoryOwner for AutomationHistory {
    fn trail<'a>(
        &'a self,
        db: &'a bilibi_database::Db,
        scope: &'a Scope,
        _address: &'a std::collections::BTreeMap<String, String>,
        reader: bilibi_authz::history::Reader,
    ) -> bilibi_tenancy::ProofFuture<'a, Option<bilibi_authz::history::Trail>> {
        use bilibi_authz::history::{holds_any, Reader, Trail, TrailSet};
        Box::pin(async move {
            if reader == Reader::Editor && !holds_any(db, scope, &[GRANT, REVOKE]).await? {
                return Ok(None);
            }
            Ok(Trail::sets(vec![TrailSet::new(
                "authz.system_principal",
                "Automation access",
                &["principal", "capability"],
            )]))
        })
    }
}
