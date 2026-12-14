//! Process definitions a tenant edits (ADR 44): the step catalogue Domains
//! contribute, the document, its one draft and immutable versions, and the two
//! doors that change them, the step editor page and the agent operations.
pub(crate) mod catalogue;
pub(crate) mod describe;
pub(crate) mod document;
pub(crate) mod edit;
mod editor;
pub(crate) mod operations;
mod step_form;
pub(crate) mod store;
pub(crate) mod web;

use bilibi_authz::{CapabilityDefinition, RoleDefinition};
use bilibi_module_registry::{Contribution, Provenance};

pub(crate) const MODULE: &str = "base/workflow";
pub const VIEW: &str = "workflow.definition.view";
pub(crate) const MANAGE: &str = "workflow.definition.manage";
pub(crate) const PUBLISH: &str = "workflow.definition.publish";
pub(crate) const PUBLISH_STEP_UP: &str = "base.workflow.definition.publish";
/// The audit kind a definition's history is read by.
pub(crate) const AUDIT: &str = "base/workflow.definition";
const CAPABILITIES: &[&str] = &[VIEW, MANAGE, PUBLISH];

bilibi_step_up::declare!(
    "base/workflow",
    bilibi_step_up::Operation::new(PUBLISH_STEP_UP, "Publish a sensitive workflow")
);

inventory::submit! { Contribution::new(
    bilibi_authz::VOCABULARY, "workflow.definition.vocabulary",
    Provenance { module: MODULE, source: file!(), line: line!() },
    &bilibi_authz::VocabularyContribution {
        domains: &["workflow"],
        verbs: &["publish"],
        capabilities: &[
            CapabilityDefinition::tenant(VIEW),
            CapabilityDefinition::tenant(MANAGE),
            CapabilityDefinition::tenant(PUBLISH),
        ],
        roles: &[
            RoleDefinition { code: "tenant_owner", name: "Tenant Owner", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: CAPABILITIES },
            RoleDefinition::extension("tenant_admin", CAPABILITIES),
        ],
        system_principals: &[],
    }
) }

bilibi_menu::contribute!(
    "base/workflow",
    bilibi_menu::MenuItem::page("admin.workflow", "Workflow", web::INDEX)
        .icon("queue-list")
        .under("admin")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(58)
);
