//! Audit records for sign-in, sign-out, pending-token and SCIM door refusals.
//!
//! Proved accounts and proved sessions record one refusal row on the caller's
//! connection outside any rolled-back transaction. Unauthenticated callers
//! (unknown addresses, throttled requests, rejected pending tokens and host
//! SCIM pre-auth refusals) are counted per minute and flushed as one guest
//! action per key with a `count`, never one row per hit. No password, bearer,
//! pending token, email address or CSRF value ever enters a payload.
use crate::{
    identity::Audience,
    scim::{ScimError, ScimRequest},
    UserService,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Background, Db};
use bilibi_tenancy::{AccountKind, Scope};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_postgres::GenericClient;

const SIGN_IN_REFUSED: &str = "user.sign_in.refused";
const SIGN_OUT: &str = "session.sign_out";
const SCIM_REFUSED: &str = "user.scim.refused";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum DoorKey {
    SignIn {
        kind: &'static str,
        reason: &'static str,
    },
    ScimHost {
        status: u16,
        reason: &'static str,
    },
}

type Counts = BTreeMap<DoorKey, u64>;

#[derive(Default)]
struct Window {
    minute: u64,
    counts: Counts,
}

#[derive(Default)]
pub(crate) struct DoorCounts {
    window: Mutex<Window>,
}

fn minute() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 60)
}

impl DoorCounts {
    fn state(&self) -> MutexGuard<'_, Window> {
        self.window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn absorb(self: &Arc<Self>, background: &Arc<Background>, key: DoorKey) {
        let now = minute();
        let (closed, opened_new) = {
            let mut window = self.state();
            if window.minute != now {
                let closed = std::mem::take(&mut window.counts);
                window.minute = now;
                *window.counts.entry(key).or_insert(0) += 1;
                (closed, true)
            } else {
                *window.counts.entry(key).or_insert(0) += 1;
                (Counts::new(), false)
            }
        };
        if !closed.is_empty() {
            flush(background, closed);
        }
        if opened_new && tokio::runtime::Handle::try_current().is_ok() {
            let counts = self.clone();
            let background = background.clone();
            tokio::spawn(async move {
                let into = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs() % 60);
                tokio::time::sleep(Duration::from_secs(60 - into)).await;
                let closed = {
                    let mut window = counts.state();
                    if window.minute != now {
                        return;
                    }
                    std::mem::take(&mut window.counts)
                };
                if !closed.is_empty() {
                    flush(&background, closed);
                }
            });
        }
    }
}

fn guest() -> Attribution {
    Attribution {
        tenant: None,
        actor_type: "guest",
        actor_id: 0,
        impersonator_id: None,
        actor_role: None,
        system_principal: None,
        trace_id: None,
        agent_self_report: None,
        client_identity: None,
        actor_tenant: None,
        agent_permission: None,
        agent_connection: None,
    }
}

fn flush(background: &Arc<Background>, closed: Counts) {
    background.spawn(
        "flushing aggregated sign-in and SCIM refusals",
        move |db| async move {
            let who = guest();
            for (key, count) in closed {
                let (event, payload) = match key {
                    DoorKey::SignIn { kind, reason } => (
                        SIGN_IN_REFUSED,
                        json!({
                            "result": "refused",
                            "kind": kind,
                            "reason": reason,
                            "count": count,
                        }),
                    ),
                    DoorKey::ScimHost { status, reason } => (
                        SCIM_REFUSED,
                        json!({
                            "result": "refused",
                            "status": status,
                            "reason": reason,
                            "count": count,
                        }),
                    ),
                };
                let written = match db.get().await {
                    Ok(client) => record_action(&**client, &who, None, event, payload, false).await,
                    Err(error) => Err(error.into()),
                };
                if let Err(error) = written {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "warning: aggregated {event} refusals were not audited: {error}"
                    );
                }
            }
        },
    );
}

fn account_attribution(tenant: i64, user: i64, audience: Audience) -> Attribution {
    Attribution {
        tenant: Some(tenant),
        actor_type: "user",
        actor_id: user,
        impersonator_id: None,
        actor_role: matches!(audience, Audience::Customer { .. }).then(|| "customer".to_owned()),
        system_principal: None,
        trace_id: None,
        agent_self_report: None,
        client_identity: None,
        actor_tenant: None,
        agent_permission: None,
        agent_connection: None,
    }
}

/// Records a sign-in refusal for a located account on the caller's connection.
pub(crate) async fn sign_in_refused(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
    audience: Audience,
    reason: &'static str,
) {
    let who = account_attribution(tenant, user, audience);
    if let Err(error) = record_action(
        client,
        &who,
        None,
        SIGN_IN_REFUSED,
        json!({"result": "refused", "reason": reason}),
        false,
    )
    .await
    {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: a {SIGN_IN_REFUSED} action ({reason}) was not recorded: {error}"
        );
    }
}

/// Records a sign-out CSRF mismatch on a proved session without storing the CSRF value.
pub(crate) async fn sign_out_refused(client: &(impl GenericClient + Sync), scope: &Scope) {
    if let Err(error) = record_action(
        client,
        &Attribution::from_scope(scope),
        None,
        SIGN_OUT,
        json!({"result": "refused", "reason": "csrf_mismatch"}),
        false,
    )
    .await
    {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: a {SIGN_OUT} refusal was not recorded: {error}"
        );
    }
}

fn scim_class(error: &ScimError) -> &'static str {
    if error.kind == "invalidFilter" {
        "filter"
    } else {
        match error.status {
            401 => "unauthorized",
            403 => "forbidden",
            404 => "missing",
            409 => "conflict",
            400 | 405 => "invalid",
            _ => "unavailable",
        }
    }
}

fn scim_method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        _ => "other",
    }
}

fn scim_resource(resource: &str) -> &'static str {
    match resource {
        "Users" => "Users",
        "Groups" => "Groups",
        "ServiceProviderConfig" => "ServiceProviderConfig",
        "Schemas" => "Schemas",
        "ResourceTypes" => "ResourceTypes",
        _ => "unknown",
    }
}

/// Records a SCIM refusal for a located provider outside any rolled-back
/// transaction, carrying the error class and provider ID. Never stores the bearer.
pub(crate) async fn scim_refused(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    provider: i64,
    error: &ScimError,
    request: &ScimRequest<'_>,
) {
    let principal = format!("core.user.scim.{provider}");
    let Ok(mut who) = Attribution::system(Some(&principal)) else {
        return;
    };
    who.tenant = Some(tenant);
    let result = if error.status >= 500 {
        "failed"
    } else {
        "refused"
    };
    let payload = json!({
        "result": result,
        "class": scim_class(error),
        "status": error.status,
        "method": scim_method(request.method),
        "resource": scim_resource(request.resource),
        "provider": provider,
    });
    if let Err(err) = record_action(client, &who, None, SCIM_REFUSED, payload, false).await {
        bilibi_module_registry::server_log!(
            Warning,
            "warning: a {SCIM_REFUSED} action was not recorded: {err}"
        );
    }
}

impl UserService {
    /// Records a sign-in refusal asynchronously on a background unit so the
    /// response does not wait for the audit write.
    pub(crate) fn record_sign_in_refused_async(
        &self,
        tenant: i64,
        user: i64,
        audience: Audience,
        reason: &'static str,
    ) {
        self.background
            .spawn("recording locked sign-in refusal", move |db| async move {
                match db.get().await {
                    Ok(client) => sign_in_refused(&**client, tenant, user, audience, reason).await,
                    Err(error) => {
                        bilibi_module_registry::server_log!(
                            Warning,
                            "warning: a {SIGN_IN_REFUSED} action ({reason}) was not recorded: {error}"
                        );
                    }
                }
            });
    }

    /// Folds an unauthenticated sign-in door refusal (throttle, unknown address,
    /// oversized password, or rejected pending token) into the current minute's
    /// guest aggregate.
    pub fn count_sign_in_refusal(&self, kind: &'static str, reason: &'static str) {
        self.door_counts
            .absorb(&self.background, DoorKey::SignIn { kind, reason });
    }

    /// Folds an unauthenticated SCIM refusal (401, 429, 415, 413, 400) into the
    /// current minute's guest aggregate.
    pub fn count_scim_host_refusal(&self, status: u16, reason: &'static str) {
        self.door_counts
            .absorb(&self.background, DoorKey::ScimHost { status, reason });
    }

    /// Records a sign-out CSRF mismatch on a proved session without storing the
    /// CSRF value.
    pub async fn record_sign_out_refused(&self, db: &Db, scope: &Scope) {
        match db.get().await {
            Ok(client) => sign_out_refused(&**client, scope).await,
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: a {SIGN_OUT} refusal was not recorded: {error}"
                );
            }
        }
    }

    pub(crate) fn count_unproved_sign_in(&self, audience: Audience, reason: &'static str) {
        let kind = match audience {
            Audience::Staff => "sign-in",
            Audience::Customer { .. } => "portal-sign-in",
        };
        self.count_sign_in_refusal(kind, reason);
    }

    pub(crate) fn count_pending_rejected(&self, kind: AccountKind) {
        let door = match kind {
            AccountKind::Staff => "sign-in",
            AccountKind::Customer => "portal-sign-in",
        };
        self.count_sign_in_refusal(door, "pending_rejected");
    }
}
