//! Per-tenant AI Connect switch (`agent_access.enabled`).
//!
//! Each tenant defaults to On (`true`). Administrators holding
//! `admin.agent.tenant-switch.manage` (granted to `tenant_owner` and
//! `core_admin`, subject to direct deny) may turn AI Connect off for the
//! tenant from `/settings/ai-connections` or through the reviewed
//! `core.agent.tenant_ai.switch_off` operation. Turning it off cancels
//! pending reviews and 2FA confirmations in that tenant without revoking
//! connections or altering stored switches or permissions. Turning it back
//! on is browser-only (`Pending::HumanOnly`).
use crate::{self_service, AgentAccess, OAuthError};
use bilibi_agent_api::{
    json::Output,
    page::{Call, PageContracts},
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{ProofClient, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

const ID: &str = "core/agent";
const PAGES_SERVICE: &str = "core/agent.pages";
const DISABLED_IN_TX_SETTING: &str = "bilibi.ai_tenant_disabled_in_tx";

/// Tenant setting controlling whether AI Connect requests are admitted for this tenant.
pub const TENANT_AI_ENABLED: &str = "agent_access.enabled";
/// Tenant capability controlling who may turn AI Connect on or off for this tenant.
pub const MANAGE_TENANT_SWITCH: &str = "admin.agent.tenant-switch.manage";
/// Reviewed agent operation turning AI Connect off for the caller's working tenant.
pub const SWITCH_OFF_TENANT_AI: &str = "core.agent.tenant_ai.switch_off";
pub(crate) const CONFIRM_TENANT_OFF_EVENT: &str = "confirm_tenant_ai_off";
pub(crate) const TENANT_OFF_REVIEW_REASON: &str =
    "An administrator turned AI Connect off in this tenant.";
/// Shown on `/ai/reviews/{id}` while AI Connect is off in that tenant: avoids
/// claiming "Nothing was done." because an earlier batch of a grouped review
/// may already have saved.
pub(crate) const TENANT_OFF_REVIEW_PAGE_MESSAGE: &str =
    "An administrator turned AI Connect off in this tenant. Ask your administrator to turn AI Connect back on.";

struct Ready {
    access: Arc<AgentAccess>,
    contracts: Arc<PageContracts>,
}

static READY: OnceLock<Ready> = OnceLock::new();

pub(crate) fn bind(
    access: Arc<AgentAccess>,
    contracts: Arc<PageContracts>,
) -> bilibi_module_registry::Result<()> {
    READY.set(Ready { access, contracts }).map_err(|_| {
        RegistryError::Service("duplicate agent tenant-switch operation binding".into())
    })
}

fn ready() -> bilibi_agent_api::Result<&'static Ready> {
    READY
        .get()
        .ok_or_else(|| AgentError::Backend(Error::Internal))
}

fn map_authz_error(error: Error) -> AgentError {
    match error {
        Error::Forbidden => AgentError::Forbidden,
        other => AgentError::Backend(other),
    }
}

/// Whether AI Connect is currently turned on in `tenant` (defaults to `true`).
pub(crate) async fn is_enabled(
    client: &dyn ProofClient,
    settings: &Settings,
    tenant: i64,
) -> Result<bool> {
    let value = settings
        .get_tenant(client, tenant, TENANT_AI_ENABLED)
        .await?;
    Ok(value.as_bool().unwrap_or(true))
}

/// Whether AI Connect admits an agent request in `tenant` on this transaction.
/// Accepts the closing re-proof of the exact transaction that just committed
/// `core.agent.tenant_ai.switch_off` while every other transaction fails closed.
pub(crate) async fn is_enabled_for_request(
    client: &dyn ProofClient,
    settings: &Settings,
    tenant: i64,
) -> Result<bool> {
    if is_enabled(client, settings, tenant).await? {
        return Ok(true);
    }
    let disabled_here = client
        .query_opt(
            "SELECT NULLIF(current_setting($1, true), '')",
            &[&DISABLED_IN_TX_SETTING],
        )
        .await?
        .and_then(|row| row.get::<_, Option<String>>(0));
    Ok(disabled_here.as_deref() == Some(tenant.to_string().as_str()))
}

pub(crate) struct SwitchOffOutcome {
    pub changed: bool,
    pub cancelled_reviews: usize,
    pub cancelled_confirmations: usize,
    pub held_jobs: usize,
    pub cancelled_jobs: usize,
}

pub(crate) async fn switch_off_in(
    access: &AgentAccess,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
) -> bilibi_agent_api::Result<SwitchOffOutcome> {
    bilibi_authz::authorize_key(tx.sql(), scope, MANAGE_TENANT_SWITCH)
        .await
        .map_err(map_authz_error)?;
    access
        .settings
        .lock_tenant_override(tx, scope, TENANT_AI_ENABLED)
        .await
        .map_err(AgentError::Backend)?;
    let was_enabled = is_enabled(tx.sql(), &access.settings, scope.tenant())
        .await
        .map_err(AgentError::Backend)?;
    access
        .settings
        .put(tx, scope, Target::Tenant, TENANT_AI_ENABLED, json!(false))
        .await
        .map_err(AgentError::Backend)?;
    let tenant_text = scope.tenant().to_string();
    tx.sql()
        .query_one(
            "SELECT set_config($1, $2, true)",
            &[&DISABLED_IN_TX_SETTING, &tenant_text],
        )
        .await
        .map_err(|error| AgentError::Backend(Error::from(error)))?;
    let cancelled_reviews = access
        .reviews
        .cancel_tenant_in(tx.sql(), scope.tenant(), TENANT_OFF_REVIEW_REASON)
        .await?;
    let cancelled_confirmations =
        crate::confirmations::cancel_pending_for_tenant_in(tx.sql(), scope.tenant())
            .await
            .map_err(AgentError::Backend)?;
    let tenant_for_chat = scope.tenant();
    let has_queued_chat: bool = !tx
        .sql()
        .query(
            "SELECT seq FROM core_agent_chat_messages \
             WHERE tenant_id=$1 AND direction='staff' AND status IN ('queued','delivered') \
             FOR UPDATE",
            &[&tenant_for_chat],
        )
        .await
        .map_err(|error| AgentError::Backend(Error::from(error)))?
        .is_empty();
    if has_queued_chat {
        tx.mutate(move |sql| {
            Box::pin(async move {
                let (_, changes) = crate::chat_shutoff::fail_queued_for_tenant_in(
                    sql,
                    tenant_for_chat,
                    crate::chat::REASON_TENANT_OFF,
                )
                .await?;
                Ok(((), changes))
            })
        })
        .await
        .map_err(AgentError::Backend)?;
    } else {
        tx.sql()
            .execute(
                "SELECT pg_notify($1, $2)",
                &[
                    &crate::chat::CHAT_NOTIFY_CHANNEL,
                    &format!("tenant:{tenant_for_chat}"),
                ],
            )
            .await
            .map_err(|error| AgentError::Backend(Error::from(error)))?;
    }
    let working_connections: Vec<i64> = tx
        .sql()
        .query(
            "SELECT id FROM core_agent_connections WHERE COALESCE(acting_tenant_id,tenant_id)=$1 AND revoked_at IS NULL",
            &[&scope.tenant()],
        )
        .await
        .map_err(|error| AgentError::Backend(Error::from(error)))?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    if !working_connections.is_empty() {
        bilibi_step_up::clear_agent_fresh(tx.sql(), &working_connections)
            .await
            .map_err(AgentError::Backend)?;
    }
    let queue_outcome = access
        .queue
        .hold_ai_for_tenant(tx, scope, "ai_tenant_off")
        .await
        .map_err(AgentError::Backend)?;
    let review_count = cancelled_reviews.len();
    let confirmation_count = cancelled_confirmations.len();
    let held_job_count = queue_outcome.held.len();
    let cancelled_job_count = queue_outcome.cancelled.len();
    let tenant = scope.tenant();
    let reviews = access.reviews.clone();
    let confirmations = access.confirmations.clone();
    let connections = access.connections.clone();
    let chat_changes = access.chat_changes.clone();
    tx.after_commit(move || {
        reviews.notify(cancelled_reviews);
        for confirm_id in cancelled_confirmations {
            let _ = confirmations.send(confirm_id);
        }
        let change = bilibi_ui::page::Change { tenant, user: None };
        let _ = connections.send(change.clone());
        let _ = chat_changes.send(change);
    });
    Ok(SwitchOffOutcome {
        changed: was_enabled,
        cancelled_reviews: review_count,
        cancelled_confirmations: confirmation_count,
        held_jobs: held_job_count,
        cancelled_jobs: cancelled_job_count,
    })
}

pub(crate) async fn switch_off_from_page(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
) -> bilibi_agent_api::Result<()> {
    let ready = ready()?;
    ready
        .contracts
        .submit(
            db,
            &Call {
                scope,
                credential,
                service: PAGES_SERVICE,
                event: CONFIRM_TENANT_OFF_EVENT,
                contract: SWITCH_OFF_TENANT_AI,
            },
            json!({}),
        )
        .await
        .map(|_| ())
}

/// Browser-only re-enable of AI Connect for `scope.tenant()`.
/// Refuses agent, impersonated, delegated, and non-staff scopes.
pub(crate) async fn enable_in_browser(
    access: &AgentAccess,
    db: &mut Db,
    scope: &Scope,
) -> std::result::Result<bool, OAuthError> {
    self_service(scope)?;
    let client = db.get_mut().await?;
    let mut tx = access
        .mutations
        .begin(
            client,
            scope.mutation_context("agent_access.tenant_switch.enable"),
        )
        .await?;
    bilibi_authz::authorize_key(tx.sql(), scope, MANAGE_TENANT_SWITCH)
        .await
        .map_err(|error| match error {
            Error::Forbidden => OAuthError::AccessDenied,
            other => OAuthError::Other(other),
        })?;
    access
        .settings
        .lock_tenant_override(&tx, scope, TENANT_AI_ENABLED)
        .await?;
    let was_enabled = is_enabled(tx.sql(), &access.settings, scope.tenant()).await?;
    access
        .settings
        .put(
            &mut tx,
            scope,
            Target::Tenant,
            TENANT_AI_ENABLED,
            json!(true),
        )
        .await?;
    access.queue.clear_ai_hold_for_tenant(&tx, scope).await?;
    let tenant = scope.tenant();
    crate::standing::resume_for_tenant_in(&mut tx, tenant).await?;
    let connections = access.connections.clone();
    let chat_changes = access.chat_changes.clone();
    tx.after_commit(move || {
        let change = bilibi_ui::page::Change { tenant, user: None };
        let _ = connections.send(change.clone());
        let _ = chat_changes.send(change);
    });
    tx.commit().await?;
    Ok(!was_enabled)
}

fn switch_off_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn switch_off_output_schema() -> Value {
    json!({
        "type": "object",
        "x-plan-only": true,
        "description": "Review: summary and effects. Commit: enabled=false, cancellation counts, and held/cancelled AI-queued job counts. Never opened in a review card: use plan and commit.",
        "additionalProperties": false,
        "required": ["enabled", "changed", "cancelled_reviews", "cancelled_confirmations", "held_jobs", "cancelled_jobs"],
        "properties": {
            "enabled": { "type": "boolean" },
            "changed": { "type": "boolean" },
            "cancelled_reviews": { "type": "integer" },
            "cancelled_confirmations": { "type": "integer" },
            "held_jobs": { "type": "integer" },
            "cancelled_jobs": { "type": "integer" }
        }
    })
}

struct SwitchOffTenantAi;

impl WriteHandler for SwitchOffTenantAi {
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
        client: &'a dyn bilibi_agent_api::OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = &ready()?.access;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_key(sql, scope, MANAGE_TENANT_SWITCH)
                .await
                .map_err(map_authz_error)?;
            let currently_enabled = is_enabled(sql, &access.settings, scope.tenant())
                .await
                .map_err(AgentError::Backend)?;
            Ok(Output::from(json!({
                "summary": "Turn AI Connect off in this tenant",
                "enabled": false,
                "was_enabled": currently_enabled,
                "effects": [
                    "Every AI request whose working tenant is this tenant will be refused with 403 ai_tenant_off.",
                    "Open reviews and pending 2FA confirmations in this tenant will be cancelled.",
                    "AI-started background jobs that are not running (including retries, deferrals and later continuation slices) are held for workers that support browser resume (bulk imports, undo and bulk updates) or cancelled for other workers; running attempts finish their current slice.",
                    "No AI connection is revoked and each connection keeps its switch and permission level.",
                    "Turning AI Connect back on requires an administrator in the browser on AI Connect settings and does not resume held jobs by itself."
                ]
            })))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = &ready()?.access;
            let outcome = switch_off_in(access, tx, scope).await?;
            Ok(Output::from(json!({
                "enabled": false,
                "changed": outcome.changed,
                "cancelled_reviews": outcome.cancelled_reviews,
                "cancelled_confirmations": outcome.cancelled_confirmations,
                "held_jobs": outcome.held_jobs,
                "cancelled_jobs": outcome.cancelled_jobs,
            })))
        })
    }
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.tenant_switch",
        Provenance { module: ID, source: file!(), line: line!() },
        &Definitions {
            operations: &[Operation {
                key: SWITCH_OFF_TENANT_AI,
                title: "Turn AI Connect off in this tenant",
                summary: "Turn AI Connect off for this tenant, cancelling pending reviews and 2FA confirmations and holding or cancelling queued AI background jobs (including retries and later slices) while keeping connections and permissions intact. Turning AI Connect back on is browser-only.",
                keywords: &["ai", "tenant", "switch", "off", "disable", "stop", "kill"],
                capability: MANAGE_TENANT_SWITCH,
                input: switch_off_input_schema,
                output: switch_off_output_schema,
                handler: Handler::SafeWrite(&SwitchOffTenantAi),
                channels: Channels::Every,
                step_up: &[],
            }],
            guides: &[],
        },
    )
}
