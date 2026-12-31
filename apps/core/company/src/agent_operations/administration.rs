//! Reviewed Company administration operations shared by the browser pages and AI Connect.
use super::{invalid, reserve_writable_company};
use crate::{FieldError, WriteError};
use bilibi_agent_api::{Channels, Definitions, Guide, Handler, Operation, DEFINITIONS};
use bilibi_module_registry::{Contribution, Provenance};
use serde_json::{json, Value};

mod departments;
mod primary_company;
mod reference_types;

use departments::{
    department_create_schema, department_delete_schema, department_head_schema,
    department_list_schema, department_status_schema, DepartmentAvailableTypes, DepartmentCreate,
    DepartmentDelete, DepartmentHead, DepartmentList, DepartmentStatus,
};
use primary_company::{primary_create_schema, primary_schema, PrimaryCreate, PrimaryDesignate};
use reference_types::{
    reference_create_schema, reference_delete_schema, reference_list_schema,
    reference_toggle_schema, reference_update_schema, ReferenceCreate, ReferenceDelete,
    ReferenceList, ReferenceToggle, ReferenceUpdate,
};

pub(crate) const DEPARTMENT_LIST: &str = "core.company.department.list";
pub(crate) const DEPARTMENT_AVAILABLE_TYPES: &str = "core.company.department.available_types";
pub(crate) const DEPARTMENT_CREATE: &str = "core.company.department.create";
pub(crate) const DEPARTMENT_STATUS: &str = "core.company.department.change_status";
pub(crate) const DEPARTMENT_HEAD: &str = "core.company.department.set_head";
pub(crate) const DEPARTMENT_DELETE: &str = "core.company.department.delete";
pub(crate) const REFERENCE_LIST: &str = "core.company.reference_type.list";
pub(crate) const REFERENCE_CREATE: &str = "core.company.reference_type.create";
pub(crate) const REFERENCE_UPDATE: &str = "core.company.reference_type.update";
pub(crate) const REFERENCE_TOGGLE: &str = "core.company.reference_type.toggle";
pub(crate) const REFERENCE_DELETE: &str = "core.company.reference_type.delete";
pub(crate) const PRIMARY_DESIGNATE: &str = "core.company.primary.designate";
pub(crate) const PRIMARY_CREATE: &str = "core.company.primary.create";
/// Every administration write records its own operation key as history, so
/// they may share a plan with each other. A plan that adds any other write is
/// refused, so none of these changes is recorded under the generic AI write.
const WRITES: &[&str] = &[
    DEPARTMENT_CREATE,
    DEPARTMENT_STATUS,
    DEPARTMENT_HEAD,
    DEPARTMENT_DELETE,
    REFERENCE_CREATE,
    REFERENCE_UPDATE,
    REFERENCE_TOGGLE,
    REFERENCE_DELETE,
    PRIMARY_DESIGNATE,
    PRIMARY_CREATE,
];
pub(crate) const REFERENCE_IN_USE: &str = "is still in use";
pub(crate) const ARCHIVED_INPUT: &str = "is archived and read-only";

fn positive(input: &Value, field: &'static str) -> bilibi_agent_api::Result<i64> {
    input[field]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(vec![FieldError::new(field, "must be a positive ID")]))
}

fn write_error(error: WriteError) -> bilibi_agent_api::Error {
    match error {
        WriteError::Invalid(errors) => invalid(errors),
        WriteError::NotFound => bilibi_agent_api::Error::NotFound,
        WriteError::Archived => invalid(vec![FieldError::new("company_id", ARCHIVED_INPUT)]),
        WriteError::Stale => bilibi_database::Error::Conflict.into(),
        WriteError::InUse => invalid(vec![FieldError::new("id", REFERENCE_IN_USE)]),
        WriteError::Access(error) => error.into(),
    }
}

fn data_output() -> Value {
    json!({"type":"object"})
}
fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object"}})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/company.administration-agent", Provenance { module: "core/company", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation {
            key: "core.company.department.choices",
            title: "Find a department",
            summary: "List active departments where you have a desk. Omit company_id to use your current desk.",
            keywords: &["department", "choice", "request"],
            capability: bilibi_agent_api::SIGNED_IN,
            input: || json!({"type":"object","properties":{
                "company_id":{"type":"integer","minimum":1},
                "search":{"type":"string"}
            }}),
            output: || json!({"type":"array","items":{"type":"object","required":["id","name"],
                "properties":{"id":{"type":"integer"},"name":{"type":"string"}}
            }}),
            handler: Handler::Read(&departments::DepartmentChoices),
            channels: Channels::Only {
                channels: &[bilibi_tenancy::Channel::Web, bilibi_tenancy::Channel::Api, bilibi_tenancy::Channel::Mcp],
                reason: "Choosing a department requires a signed-in staff account.",
            },
            step_up: &[],
        },
        Operation { key: DEPARTMENT_LIST, title: "List a company's departments", summary: "Read departments with their type, status, head and version.", keywords: &["department", "division", "head"], capability: crate::VIEW, input: department_list_schema, output: list_output, handler: Handler::Read(&DepartmentList), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_AVAILABLE_TYPES, title: "List available department types", summary: "Read active types that can be added to this company.", keywords: &["department", "type", "add"], capability: crate::UPDATE, input: department_list_schema, output: list_output, handler: Handler::Read(&DepartmentAvailableTypes), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_CREATE, title: "Add a department", summary: "Add one available department type to a writable company.", keywords: &["department", "division", "add"], capability: crate::UPDATE, input: department_create_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentCreate), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_STATUS, title: "Change a department's status", summary: "Activate, suspend or deactivate a department using its current version.", keywords: &["department", "status"], capability: crate::UPDATE, input: department_status_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentStatus), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_HEAD, title: "Set a department head", summary: "Appoint an eligible affiliation or clear the current head.", keywords: &["department", "head", "lead"], capability: crate::UPDATE, input: department_head_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentHead), channels: Channels::Every, step_up: &[] },
        Operation { key: DEPARTMENT_DELETE, title: "Remove a department", summary: "Permanently remove a department from its company.", keywords: &["department", "remove", "delete"], capability: crate::UPDATE, input: department_delete_schema, output: data_output, handler: Handler::SafeWrite(&DepartmentDelete), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_LIST, title: "List company reference types", summary: "Read legal entity types or department types with their versions.", keywords: &["legal entity", "department type", "catalog"], capability: crate::LIST, input: reference_list_schema, output: list_output, handler: Handler::Read(&ReferenceList), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_CREATE, title: "Create a company reference type", summary: "Create a legal entity type or department type.", keywords: &["legal entity", "department type", "catalog"], capability: crate::CREATE, input: reference_create_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceCreate), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_UPDATE, title: "Update a company reference type", summary: "Update a legal entity type or department type using its current version.", keywords: &["legal entity", "department type", "catalog"], capability: crate::UPDATE, input: reference_update_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceUpdate), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_TOGGLE, title: "Change reference type availability", summary: "Activate or deactivate a legal entity type or department type.", keywords: &["legal entity", "department type", "active"], capability: crate::UPDATE, input: reference_toggle_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceToggle), channels: Channels::Every, step_up: &[] },
        Operation { key: REFERENCE_DELETE, title: "Delete a company reference type", summary: "Delete an unused legal entity type or department type.", keywords: &["legal entity", "department type", "delete"], capability: crate::DELETE, input: reference_delete_schema, output: data_output, handler: Handler::SafeWrite(&ReferenceDelete), channels: Channels::Every, step_up: &[] },
        Operation { key: PRIMARY_DESIGNATE, title: "Designate the primary company", summary: "Choose the platform operator tenant's primary company when none is set.", keywords: &["primary", "operator", "setup"], capability: crate::UPDATE, input: primary_schema, output: data_output, handler: Handler::SafeWrite(&PrimaryDesignate), channels: Channels::Every, step_up: &[] },
        Operation { key: PRIMARY_CREATE, title: "Create the primary company", summary: "Create and assign the platform operator tenant's first primary company atomically.", keywords: &["primary", "operator", "setup"], capability: crate::CREATE, input: primary_create_schema, output: data_output, handler: Handler::SafeWrite(&PrimaryCreate), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "core.company.administration", title: "Company administration", summary: "Departments, reference types and the primary company.", keywords: &["department", "legal entity", "primary", "operator"], capability: crate::LIST, body: "Use core.company.department.available_types to choose a type to add. Use core.company.department.list before changing a department, and send its current version with status, head or removal requests. Department heads are affiliation IDs offered for that company. Use core.company.reference_type.list to get the version before editing, setting availability or deleting a type. Send is_active as the intended state when setting availability. Reference types are installation-wide and require platform-operator standing, Company list access and the action's live capability. Use core.company.primary.designate or core.company.primary.create only while the platform operator tenant has no primary company." }],
}) }
