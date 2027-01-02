//! Owner-proven status transitions, versioned process runs, worker leases
//! and the human action gate. All callbacks share the caller's audited
//! transaction; hooks perform database effects only. Committed transitions
//! are delivered through the durable outbox.
mod approval;
mod approval_contract;
mod approval_dialog;
mod approval_email;
mod approval_history_view;
mod approval_policy;
mod approval_policy_web;
mod approval_reads;
mod approval_store;
mod approval_web;
mod authoring;
mod definitions;
mod engine;
mod history;
mod intent;
mod maintenance;
mod outbox;
mod pending;
mod process;
mod reference_contract;
mod runs;
mod seeds;
mod web;
pub use approval::{
    candidate_scope, ApprovalAccess, ApprovalAdapter, ApprovalBlock, ApprovalCase,
    ApprovalDecisionAction, ApprovalIdentities, ApprovalOutcome, ApprovalPageSection,
    ApprovalSubject, ApprovalSummary, ApprovalTable, ApprovalTableColumn, ApprovalVote,
    DeletionName, DeletionProgress,
};
pub use approval_contract::{
    approval_decision_schema, approval_delegation_schema, approval_policy_schema,
    approval_recall_schema, approval_review_schema, approval_revoke_schema, ApprovalContract,
    ApprovalContractKind,
};
pub use approval_email::{EMAIL_NOTIFICATIONS, EMAIL_TEMPLATE};
pub use approval_policy::{
    ApprovalComparison, ApprovalCondition, ApprovalFact, ApprovalFactKind, ApprovalMode,
    ApprovalPolicy, ApprovalRule, ApprovalSeat, ApprovalSelector, ApprovalStage,
};
pub use approval_store::{
    ApprovalCover, ApprovalException, ApprovalHistory, ApprovalItem, ApprovalPage,
    ApprovalPolicyChange, ApprovalQuery, ApprovalRequest, ControlException,
};
pub use authoring::catalogue::{
    weighted_paths, Described, Plain, ProcessOwner, ProcessRules, Publication, StepField,
    StepFieldKind, StepKind, StepOutcome, StepRules, Terminal, WeightedPath, COMPLETED,
    PATH_NAME_MAX, STEPS_MAX,
};
pub use authoring::document::{
    Document, DocumentDependency, DocumentStep, Join, Problem, DOCUMENT_MAX_BYTES, LABEL_MAX,
};
pub use authoring::web::INDEX as DEFINITIONS_PATH;
/// Needed to see the tenant's workflow definitions.
pub use authoring::VIEW as DEFINITIONS_VIEW;
use bilibi_database::{Change, Result};
use bilibi_tenancy::Scope;
pub use definitions::{
    Action, Contribution, Edge, Flow, Guard, HumanAction, HumanActionHandler, HumanOutcome,
    OwnedSubject, Registry, Status, Transition, CONTRIBUTIONS,
};
pub const SERVICE: &str = "base/workflow.engine";
pub use engine::{Engine, Request};
pub use history::{Fact as HistoryFact, Page as HistoryPage};
pub use maintenance::MaintenanceSummary;
pub use outbox::{DeliveryOutcome, DeliverySummary, Listener, TransitionEvent, TransitionListener};
pub use pending::{PendingCursor, PendingEntry, PendingPage, PendingQuery};
pub use process::{
    Dependency, DependencyDefinition, DependencyMode, Process, ProcessAdapter, ProcessDefinition,
    RunFacts, Step, StepDefinition,
};
pub use reference_contract::ReferencePage;
pub use runs::{
    ActionRequest, ActionResult, AvailableAction, AvailableActions, Claim, ClaimOptions, Claimed,
    Completion, Event, EventPage, Run, RunCommand, RunView, StartOptions, WorkCommand, WorkItem,
    WorkView,
};
pub use seeds::FLOW_SEEDS;
use serde_json::Value;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio_postgres::Transaction;
#[doc(hidden)]
pub use {
    bilibi_agent_api as __api, bilibi_module_registry as __registry, inventory as __inventory,
};

pub type OwnerFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
#[derive(Clone, Debug)]
pub struct Subject {
    pub id: i64,
    pub tenant: i64,
    pub status: String,
    pub version: i64,
    pub facts: Value,
}
#[derive(Clone, Copy, Debug)]
pub enum Load {
    Read,
    Lock,
}
#[derive(Clone, Copy, Debug)]
pub enum Operation {
    Read,
    Transition,
    RecordInitial,
    RecordComment,
    /// Installed owner binds an existing subject and its history, under its
    /// own explicit adoption policy; never a tenant guessed from history.
    Adopt,
    /// Process run operations, asked of both the subject and process adapters.
    /// `ReadRun` never grants execution.
    StartRun,
    ReadRun,
    ReconcileRun,
    CompleteWork,
    SignalRun,
    PauseRun,
    ResumeRun,
    SupersedeRun,
    /// Worker lease operations; a leaseholder's completion asks `CompleteWork`.
    ClaimWork,
    HeartbeatWork,
    FailWork,
    BlockClaimedWork,
    /// Owner or operator finishing unfinished work with a reason.
    WaiveWork,
    BlockWork,
    /// A signed-in person executing a human action on the locked subject;
    /// listing available actions asks `Read`. A work-bound action then asks
    /// both adapters `CompleteWork` for its run.
    ExecuteAction,
}
/// The owner facade accepts the kernel transaction, scopes every query, locks
/// and rereads on `Load::Lock`, and enforces live record policy even on edges
/// without a capability. Never open/commit another transaction in a callback.
pub trait SubjectAdapter: Send + Sync {
    /// Maintenance locks only: prove the tenant and lock the owner row using
    /// this system scope. Executes no business policy or effect. Owners opt in;
    /// the default defers their runs until they implement this seam.
    fn maintenance_load<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _scope: &'a bilibi_authz::SystemScope,
        _id: i64,
    ) -> OwnerFuture<'a, Subject> {
        Box::pin(async { Err(bilibi_database::Error::Invalid) })
    }
    fn load<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        id: i64,
        mode: Load,
    ) -> OwnerFuture<'a, Subject>;
    fn authorize<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        operation: Operation,
    ) -> OwnerFuture<'a, ()>;
    /// Return every owner mutation for capture. Compare against the locked
    /// status/version and increment the version; no effects outside PostgreSQL.
    fn persist<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        to: &'a str,
        request: &'a Request,
    ) -> OwnerFuture<'a, Vec<Change>>;
}

inventory::submit! { bilibi_module_registry::Module {
    id:"base/workflow",layer:bilibi_module_registry::Layer::Base,
    dependencies:&["base/table_columns", "base/module_registry","base/database","base/audit","base/authz","base/tenancy","base/queue","base/schedule","base/settings","base/grid", "base/ui","base/locale","base/datetime","base/notifications","base/principal_directory","base/step_up","base/agent_api","base/party_ids","base/templates","base/menu"],
    migrations:&[("workflow-001-status-kernel",include_str!("../migrations/001-status.sql")),
        ("workflow-002-process-graphs",include_str!("../migrations/002-process.sql")),
        ("workflow-003-human-actions",include_str!("../migrations/003-human-actions.sql")),
        ("workflow-004-outbox",include_str!("../migrations/004-outbox.sql")),
        ("base-workflow-005-approvals", include_str!("../migrations/005-approvals.sql")),
        ("base-workflow-006-approval-controls",include_str!("../migrations/006-approval-controls.sql")),
        ("base-workflow-007-approval-exception-context",include_str!("../migrations/007-approval-exception-context.sql")),
        ("base-workflow-008-maintenance-bounds",include_str!("../migrations/008-maintenance-bounds.sql")),
        ("base-workflow-009-outbox-failure",include_str!("../migrations/009-outbox-failure.sql")),
        ("base-workflow-010-definitions",include_str!("../migrations/010-definitions.sql")),
        ("base-workflow-011-approval-upgrade",include_str!("../migrations/011-approval-upgrade.sql"))],
    services:&[bilibi_module_registry::Service {id:"base/workflow.engine",factory:|services| {
        let origin = std::env::var("APP_ORIGIN")
            .unwrap_or_else(|_| "http://localhost:3000".into())
            .trim_end_matches('/')
            .to_owned();
        Ok(Arc::new(Engine::new(
            services.get("base/database.mutations")?, services.get("base/tenancy.authentication")?,
            Registry::from_inventory()?, services.get("base/queue.store")?,
        ).with_approval_services(services.get("base/settings.store")?, services.get("base/notifications.sink")?, services.get("base/step_up.gate")?)
        .with_approval_email(approval_email::MailerServices {
            templates: services.get(bilibi_templates::SERVICE)?,
            locales: services.get("base/locale.locales")?,
            origin,
        })))
    }}, bilibi_module_registry::Service {id:seeds::FLOW_SEEDS,factory:|services| {
        Ok(Arc::new(bilibi_database::seeds::SeedService(Arc::new(seeds::FlowSeeds {
            registry: services.get::<Engine>("base/workflow.engine")?.registry.clone(),
        }))))
    }}, bilibi_module_registry::Service {id:"base/workflow.delivery",factory:|services| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(outbox::Delivery {
            engine: services.get("base/workflow.engine")?,
        }))))
    }}, bilibi_module_registry::Service {id:"base/workflow.maintenance",factory:|services| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(maintenance::Maintenance {
            engine: services.get("base/workflow.engine")?, schedule: services.get("base/schedule.store")?,
            settings: services.get("base/settings.store")?,
        }))))
    }}, bilibi_module_registry::Service {id:"base/workflow.pages",factory:|services| {
        Ok(Arc::new(bilibi_ui::page::PageService::<Scope, bilibi_database::Error>(Arc::new(web::Pages { views: services.get(bilibi_grid::PAGE_VIEWS)?,
            engine: services.get("base/workflow.engine")?, contracts: services.get("base/agent_api.pages")?,
            display: services.get("base/datetime.display")?, locales: services.get("base/locale.locales")?,
            directory: services.get("base/principal_directory.directory")?,
        }))))
    }},bilibi_module_registry::Service{id:"base/workflow.approval-reads",factory:|services|{
        let engine: Arc<Engine> = services.get("base/workflow.engine")?;
        reference_contract::bind(engine.clone())?;
        approval_reads::bind(engine.clone())?;
        approval_email::bind(engine.clone())?;
        approval_email::register_emails(engine.clone())?;
        authoring::operations::bind(engine.clone())?;
        services.get::<bilibi_notifications::NotificationBoundary>("base/notifications.sink")?.register_todos(Arc::new(approval_reads::ApprovalTodos {
            engine, directory: services.get("base/principal_directory.directory")?,
        }))?;
        Ok(Arc::new(()))
    }},bilibi_module_registry::Service{id:authoring::web::PAGES,factory:|services|{
        Ok(Arc::new(bilibi_ui::page::PageService::<Scope,bilibi_database::Error>(Arc::new(authoring::web::Pages{ views: services.get(bilibi_grid::PAGE_VIEWS)?,
            engine:services.get("base/workflow.engine")?,contracts:services.get("base/agent_api.pages")?,
            display:services.get("base/datetime.display")?,locales:services.get("base/locale.locales")?,
        }))))
    }},bilibi_module_registry::Service{id:"base/workflow.approval-pages",factory:|services|{
        approval_web::bind_history(services.get("base/workflow.engine")?, services.get("base/tenancy.parties")?)?;
        Ok(Arc::new(bilibi_ui::page::PageService::<Scope,bilibi_database::Error>(Arc::new(approval_web::Pages{ views: services.get(bilibi_grid::PAGE_VIEWS)?,
            engine:services.get("base/workflow.engine")?,contracts:services.get("base/agent_api.pages")?,
            parties:services.get("base/tenancy.parties")?,directory:services.get("base/principal_directory.directory")?,display:services.get("base/datetime.display")?,locales:services.get("base/locale.locales")?,
        }))))
    }}],
} }

inventory::submit! { bilibi_module_registry::Contribution::new(
bilibi_authz::VOCABULARY,"workflow.vocabulary",bilibi_module_registry::Provenance {module:"base/workflow",source:file!(),line:line!()},
&bilibi_authz::VocabularyContribution {domains:&["workflow"],verbs:&["approve"],
    capabilities:&[bilibi_authz::CapabilityDefinition::platform("admin.workflow.definition.manage"),
        bilibi_authz::CapabilityDefinition::tenant(web::APPROVE)],
    roles:&[],system_principals:&[]}) }
