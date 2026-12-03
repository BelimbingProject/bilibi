//! The Company detail fields of `core.company.update`: legal entity type,
//! structured metadata and business activities. Preview reads the held values
//! for the review; commit writes each through the page's own owner mutation
//! (`page_data::save_detail_in`), so both entry points share one set of rules
//! and one history.
use super::invalid;
use crate::FieldError;
use bilibi_agent_api::OperationClient;
use bilibi_database::MutationTransaction;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

/// Takes the detail fields out of an update's `fields`, each validated and
/// normalised as the page's own detail edit does.
pub(super) fn take_details(
    fields: &mut crate::CompanyFieldValues,
) -> bilibi_agent_api::Result<Vec<(String, Value)>> {
    if fields.contains_key("business_activities") && fields.contains_key("scope_activities") {
        return Err(invalid(vec![FieldError::new(
            "business_activities",
            "cannot be combined with scope_activities in one patch",
        )]));
    }
    crate::page_data::DETAIL_FIELDS
        .into_iter()
        .filter_map(|field| fields.remove(field).map(|value| (field, value)))
        .map(|(field, value)| {
            crate::page_data::detail_value(field, &value)
                .map(|value| (field.to_owned(), value))
                .map_err(|error| invalid(vec![error]))
        })
        .collect()
}

fn detail_error(error: crate::WriteError) -> bilibi_agent_api::Error {
    match error {
        crate::WriteError::Invalid(errors) => invalid(errors),
        crate::WriteError::NotFound => bilibi_agent_api::Error::NotFound,
        crate::WriteError::Archived | crate::WriteError::InUse => {
            bilibi_agent_api::Error::Forbidden
        }
        crate::WriteError::Stale => bilibi_database::Error::Conflict.into(),
        crate::WriteError::Access(error) => error.into(),
    }
}

/// Adds the detail fields `core.company.get` returns beside the Company's facts.
pub(super) async fn read(
    client: &dyn OperationClient,
    scope: &Scope,
    id: i64,
    value: &mut Value,
) -> bilibi_agent_api::Result<()> {
    let row = client
        .query_opt(
            "SELECT metadata,scope_activities FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &id],
        )
        .await?
        .ok_or(bilibi_database::Error::NotFound)?;
    value["metadata"] = row.get::<_, Option<Value>>(0).unwrap_or(Value::Null);
    value["scope_activities"] = row.get::<_, Option<Value>>(1).unwrap_or(Value::Null);
    Ok(())
}

/// The review's `changes` for the detail fields, from the values now held.
pub(super) async fn preview_changes(
    client: &dyn OperationClient,
    scope: &Scope,
    company_id: i64,
    details: &[(String, Value)],
) -> bilibi_agent_api::Result<Vec<Value>> {
    for (field, value) in details {
        if let Some(type_id) = value.as_i64().filter(|_| field == "legal_entity_type_id") {
            if client
                .query_opt(
                    "SELECT id FROM company_legal_entity_types WHERE id=$1",
                    &[&type_id],
                )
                .await?
                .is_none()
            {
                return Err(invalid(vec![FieldError::new(
                    "legal_entity_type_id",
                    "does not name a Legal Entity Type",
                )]));
            }
        }
    }
    let held = client
        .query_opt(
            "SELECT legal_entity_type_id,metadata,scope_activities FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &company_id],
        )
        .await?
        .ok_or(bilibi_database::Error::NotFound)?;
    let mut changes = Vec::new();
    for (field, to) in details {
        let from = match field.as_str() {
            "legal_entity_type_id" => json!(held.get::<_, Option<i64>>(0)),
            "metadata" => held.get::<_, Option<Value>>(1).unwrap_or(Value::Null),
            "scope_activities" | "business_activities" => {
                held.get::<_, Option<Value>>(2).unwrap_or(Value::Null)
            }
            _ => Value::Null,
        };
        if field == "business_activities" {
            crate::page_data::activities_replaceable(&from)
                .map_err(|error| invalid(vec![error]))?;
        }
        changes.push(json!({"field":field,"from":from,"to":to}));
    }
    Ok(changes)
}

/// Writes each detail field in turn, each moving the version on; returns the
/// last version.
pub(super) async fn commit(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company_id: i64,
    mut version: i64,
    details: Vec<(String, Value)>,
) -> bilibi_agent_api::Result<i64> {
    for (field, value) in details {
        version = crate::page_data::save_detail_in(tx, scope, company_id, version, &field, value)
            .await
            .map_err(detail_error)?;
    }
    Ok(version)
}

/// The detail fields of the update operation's `fields` schema.
pub(super) fn schema_fields() -> [(&'static str, Value); 4] {
    [
        (
            "legal_entity_type_id",
            crate::web::fields::LEGAL_ENTITY_TYPE_ID
                .input(json!({"type":"integer","minimum":1,"nullable":true})),
        ),
        (
            "metadata",
            json!({"type":"object","additionalProperties":true,"nullable":true,"description":"Structured Company metadata. Null clears it."}),
        ),
        (
            "scope_activities",
            json!({"type":"object","additionalProperties":true,"nullable":true,"description":"Structured business-activity data. Use business_activities for a list of names. Null clears the field."}),
        ),
        (
            "business_activities",
            json!({"type":"array","items":{"type":"string","maxLength":255},"nullable":true,"description":"Business activity names. Use scope_activities for structured data. Null clears the field."}),
        ),
    ]
}
