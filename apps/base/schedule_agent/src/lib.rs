//! Operation contracts and `/system/schedule` page wiring for `base/schedule`.
//! `base/schedule` sits below `base/session` and `base/agent_api`, so this
//! module sits above both and connects `/system/schedule` to `PageContracts`.
mod reads;
mod schemas;
mod writes;

use bilibi_agent_api::{
    page::{Call, PageContracts},
    Channels, Definitions, Guide, Handler, Operation, DEFINITIONS,
};
use bilibi_database::Error;
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES,
    },
    Contribution, Layer, Module, Provenance, RegistryError, Service,
};
use bilibi_schedule::{
    Schedule, SchedulePage, ScheduleWrite, ScheduleWriter, EXECUTE, MANAGE, TENANT_RUN,
    TENANT_VIEW, VIEW,
};
use bilibi_settings::Settings;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveRequest, PageService};
use serde_json::Value;
use std::sync::{Arc, OnceLock};

pub(crate) const ID: &str = "base/schedule_agent";
const PAGES: &str = "base/schedule_agent.pages";

pub const TASK_LIST: &str = "base.schedule_agent.task.list";
pub const RUN_LIST: &str = "base.schedule_agent.run.list";
pub const RETENTION_READ: &str = "base.schedule_agent.retention.read";
pub const TENANT_TASK_LIST: &str = "base.schedule_agent.tenant_task.list";
pub const TENANT_RUN_LIST: &str = "base.schedule_agent.tenant_run.list";

pub const TASK_ENABLE: &str = "base.schedule_agent.task.enable";
pub const TASK_DISABLE: &str = "base.schedule_agent.task.disable";
pub const TASK_PAUSE: &str = "base.schedule_agent.task.pause";
pub const TASK_RESUME: &str = "base.schedule_agent.task.resume";
pub const TASK_RUN_NOW: &str = "base.schedule_agent.task.run_now";
pub const TENANT_TASK_RUN_NOW: &str = "base.schedule_agent.tenant_task.run_now";
pub const TASK_SET_TIME: &str = "base.schedule_agent.task.set_time";
pub const TASK_RESET_TIME: &str = "base.schedule_agent.task.reset_time";
pub const RETENTION_SET: &str = "base.schedule_agent.retention.set";

pub(crate) struct Bound {
    pub schedule: Arc<Schedule>,
    pub settings: Arc<Settings>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();

pub(crate) fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}

macro_rules! provenance {
    () => {
        Provenance {
            module: ID,
            source: file!(),
            line: line!(),
        }
    };
}

struct PageWriter(Arc<PageContracts>);
impl ScheduleWriter for PageWriter {
    fn submit<'a>(
        &'a self,
        request: &'a mut LiveRequest<'_, Scope>,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> ScheduleWrite<'a> {
        Box::pin(async move {
            let call = Call {
                scope: request.scope,
                credential: request.credential,
                service: PAGES,
                event,
                contract,
            };
            let key = input.get("key").and_then(Value::as_str).map(str::to_owned);
            let result = self.0.submit(request.db, &call, input).await;
            if contract == TASK_RUN_NOW
                && matches!(&result, Err(bilibi_agent_api::Error::InvalidInput(fields)) if fields.get("key").is_some_and(|messages| messages.iter().any(|message| message == bilibi_schedule::Refusal::Overlap.message())))
            {
                if let Some(key) = key {
                    let recorded = async {
                        let client = request.db.get().await.map_err(Error::from)?;
                        bound()?
                            .schedule
                            .record_manual_overlap(
                                &**client,
                                request.scope,
                                &key,
                                jiff::Timestamp::now(),
                            )
                            .await?;
                        Ok::<(), bilibi_agent_api::Error>(())
                    }
                    .await;
                    if let Err(error) = recorded {
                        bilibi_module_registry::server_log!(
                            Error,
                            "schedule overlap history recording unavailable: key={key} {error}"
                        );
                    }
                }
            }
            result
                .map(|outcome| {
                    outcome
                        .get("result")
                        .and_then(|result| result.get("changed"))
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                })
                .map_err(reads::map_page_error)
        })
    }
}

inventory::submit! { Contribution::new(DEFINITIONS, "base/schedule_agent", provenance!(), &Definitions {
    operations: &[
        Operation {
            key: TASK_LIST,
            title: "List scheduled tasks",
            summary: "Inspect every installed scheduled task, whether it is enabled or paused, permissions a person denied, effective schedule, timing version, execution principal, declared permission bound, and latest run facts.",
            keywords: &["schedule", "task", "cron", "job", "retention", "enable", "pause", "what runs automatically", "background jobs"],
            capability: VIEW,
            input: schemas::task_list_schema,
            output: schemas::tasks_output,
            handler: Handler::Read(&reads::Read::Tasks),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: RUN_LIST,
            title: "List schedule run history",
            summary: "Read paged schedule run history across the installation, filtered by search text, tenant ID, status, or calendar dates.",
            keywords: &["schedule", "run", "history", "job"],
            capability: VIEW,
            input: schemas::run_list_schema,
            output: schemas::runs_output,
            handler: Handler::Read(&reads::Read::Runs),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: RETENTION_READ,
            title: "Read schedule history retention",
            summary: "Read the installation-wide days to keep finished schedule runs and occurrences.",
            keywords: &["schedule", "retention", "history", "days"],
            capability: VIEW,
            input: schemas::empty_schema,
            output: schemas::retention_output,
            handler: Handler::Read(&reads::Read::Retention),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TENANT_TASK_LIST,
            title: "List tenant scheduled tasks",
            summary: "Inspect each-tenant scheduled tasks, whether this tenant has consented to run them, and this tenant's latest run outcomes.",
            keywords: &["schedule", "task", "tenant", "consent", "automation"],
            capability: TENANT_VIEW,
            input: schemas::task_list_schema,
            output: schemas::tasks_output,
            handler: Handler::Read(&reads::Read::TenantTasks),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TENANT_RUN_LIST,
            title: "List tenant schedule run history",
            summary: "Read paged schedule run history for this tenant, filtered by search text, status, or calendar dates.",
            keywords: &["schedule", "run", "history", "tenant"],
            capability: TENANT_VIEW,
            input: schemas::tenant_run_list_schema,
            output: schemas::runs_output,
            handler: Handler::Read(&reads::Read::TenantRuns),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_ENABLE,
            title: "Enable a scheduled task",
            summary: "Enable a scheduled task that is disabled or waiting for a person.",
            keywords: &["schedule", "enable", "start", "task"],
            capability: MANAGE,
            input: schemas::key_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::Enable),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_DISABLE,
            title: "Disable a scheduled task",
            summary: "Disable a scheduled task and stop its future and queued runs.",
            keywords: &["schedule", "disable", "stop", "task"],
            capability: MANAGE,
            input: schemas::key_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::Disable),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_PAUSE,
            title: "Pause a scheduled task",
            summary: "Pause a scheduled task and cancel its queued runs until it is resumed.",
            keywords: &["schedule", "pause", "suppress", "task"],
            capability: MANAGE,
            input: schemas::key_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::Pause),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_RESUME,
            title: "Resume a paused scheduled task",
            summary: "Resume a paused scheduled task so future due occurrences can run again.",
            keywords: &["schedule", "resume", "unpause", "task"],
            capability: MANAGE,
            input: schemas::key_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::Resume),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_RUN_NOW,
            title: "Run a scheduled task now",
            summary: "Queue one immediate manual occurrence of an enabled, unpaused scheduled task, run by the scheduler principal like a scheduled one (each-tenant tasks fan out across consented tenants).",
            keywords: &["schedule", "run now", "trigger", "manual", "task"],
            capability: EXECUTE,
            input: schemas::key_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::RunNow),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TENANT_TASK_RUN_NOW,
            title: "Run a scheduled task now for this tenant",
            summary: "Queue one immediate manual run of an enabled, unpaused each-tenant scheduled task in this tenant as yourself.",
            keywords: &["schedule", "run now", "tenant", "manual", "task"],
            capability: TENANT_RUN,
            input: schemas::key_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::TenantRunNow),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_SET_TIME,
            title: "Set a scheduled task's time",
            summary: "Override a fixed-time task's daily, weekly, or monthly wall-clock time and IANA timezone, fenced by timing_version from task.list.",
            keywords: &["schedule", "time", "timezone", "cron", "clock"],
            capability: MANAGE,
            input: schemas::set_time_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::SetTime),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: TASK_RESET_TIME,
            title: "Reset a scheduled task's time to default",
            summary: "Clear a scheduled task's time override so it uses its code-contributed time and timezone again, fenced by timing_version.",
            keywords: &["schedule", "reset", "time", "default", "timezone"],
            capability: MANAGE,
            input: schemas::reset_time_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::ResetTime),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: RETENTION_SET,
            title: "Save schedule history retention",
            summary: "Set how many days finished schedule runs and occurrences are kept (0 keeps all runs).",
            keywords: &["schedule", "retention", "history", "days"],
            capability: MANAGE,
            input: schemas::retention_set_schema,
            output: schemas::write_output,
            handler: Handler::SafeWrite(&writes::Write::SetRetention),
            channels: Channels::Every,
            step_up: &[],
        },
    ],
    guides: &[
        Guide {
            key: "base.schedule_agent",
            title: "Schedule administration and automation access",
            summary: "Enable, pause, run, time-shift, and configure retention for scheduled tasks, and check the automation access a blocked task needs.",
            keywords: &["schedule", "automation", "scheduler", "system principal", "enable", "pause", "run"],
            capability: VIEW,
            body: "An installed scheduled task runs without any approval: it is enabled, and its system principals hold their declared permissions, until a person switches something off. Read base.schedule_agent.task.list to see every task with enabled, paused, denied (permissions a person denied or withdrew, which block the task), time_dropped (an update removed the custom time; set it again), timing_version, execution_principal and execution_capabilities. Fix a blocked task with .enable or .resume, or, for denied permissions, through base.authz_agent.system_principal.set (rule clear) or base.authz_agent.automation_consent.set (granted=true), both protected by 2FA step-up. Use base.schedule_agent.task.pause, .resume, .disable, .run_now, .set_time, .reset_time, and base.schedule_agent.retention.set for ongoing schedule management, and base.schedule_agent.run.list to inspect run outcomes; a failed run carries its reason.",
        },
        Guide {
            key: "base.schedule_agent.tenant",
            title: "Tenant scheduled tasks and automation access",
            summary: "Inspect each-tenant schedules, trigger a manual run in your tenant, or restore automation access.",
            keywords: &["schedule", "tenant", "run now", "automation", "consent"],
            capability: TENANT_VIEW,
            body: "Read base.schedule_agent.tenant_task.list to see each-tenant scheduled tasks (including execution_principal and execution_capabilities), whether access is in place in this tenant, and recent outcomes. Scheduled runs happen here without any approval unless someone withdrew access; to give it back, use base.authz_agent.automation_consent.set (kind=schedule, granted=true) for tasks running as the shared scheduler principal, or base.authz_agent.system_principal.set (rule clear) for a task with its own execution_principal (protected by 2FA step-up). To run an enabled, unpaused each-tenant task immediately as yourself, use base.schedule_agent.tenant_task.run_now, and inspect outcomes with base.schedule_agent.tenant_run.list.",
        },
    ],
}) }

inventory::submit! { Contribution::new(ROUTES, "schedule.board", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get,
    path: "/system/schedule",
    service: PAGES,
    operation: "board",
    access: Access::AnyOf(&[VIEW, TENANT_VIEW]),
    framed: true,
}) }

inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("save_time", TASK_SET_TIME),
        ("run_now", TASK_RUN_NOW),
        ("run_now", TENANT_TASK_RUN_NOW),
        ("resume", TASK_RESUME),
        ("enable", TASK_ENABLE),
        ("pause", TASK_PAUSE),
        ("disable", TASK_DISABLE),
        ("reset_time", TASK_RESET_TIME),
        ("save_retention", RETENTION_SET),
    ],
    pending: Pending::None,
}) }

inventory::submit! {
    Module {
        id: ID,
        layer: Layer::Base,
        dependencies: &[
            "base/agent_api",
            "base/authz",
            "base/database",
            "base/datetime",
            "base/locale",
            "base/module_registry",
            "base/schedule",
            "base/settings",
            "base/tenancy",
            "base/ui",
        ],
        migrations: &[],
        services: &[Service {
            id: PAGES,
            factory: |services| {
                Ok(Arc::new(PageService::<Scope, Error>(Arc::new(SchedulePage::new(
                    services.get("base/schedule.store")?,
                    services.get("base/settings.store")?,
                    services.get("base/datetime.display")?,
                    services.get("base/locale.locales")?,
                    services.get("base/tenancy.tenants")?,
                    Arc::new(PageWriter(services.get(bilibi_agent_api::page::SERVICE)?)),
                )))))
            },
        }],
    }
}

inventory::submit! { bilibi_module_registry::Ready {
    module: ID,
    check: |services| BOUND
        .set(Bound {
            schedule: services.get("base/schedule.store")?,
            settings: services.get("base/settings.store")?,
        })
        .map_err(|_| RegistryError::Service("duplicate schedule agent binding".into())),
} }

bilibi_authz::page_history!(
    "base/schedule_agent",
    PAGES,
    ["board"],
    bilibi_authz::history::Shows::Sets(&[
        job("base/schedule.timing", "Time"),
        job("base/schedule.suppression", "Pause"),
        job("base/schedule.review", "Job"),
        job("base/settings", "Days to keep runs")
            .holding(&[("scope", "global"), ("key", bilibi_schedule::KEEP_DAYS)]),
    ])
);
/// One kind of change to the scheduled jobs, headed by the job's key.
const fn job(kind: &'static str, title: &'static str) -> bilibi_authz::history::HistorySet {
    bilibi_authz::history::HistorySet::new(kind, title, &["key"], &[MANAGE])
}
