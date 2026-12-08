//! Short-lived browser 2FA confirmations for an AI connection:
//! - Raising a connection permission requested by the AI
//! - Any Base Step-up check the AI hits during work
//!
//! No credential enters the URL (`/ai/confirm/{32-char hex}`). Opening or
//! confirming requires the signed-in human owner in the browser while the
//! originating connection's browser-session switch stays live.
use crate::{
    change, self_service, working, AgentAccess, Connection, OAuthError, STEP_UP_PERMISSION,
};
use bilibi_agent_api::plans::PlannedOperation;
use bilibi_authz::roles::active_role_codes;
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_tenancy::{AgentPermission, Scope};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};
use tokio::sync::broadcast::error::RecvError;
use tokio_postgres::Transaction;

/// How long a browser 2FA confirmation link stays open.
const CONFIRM_LIFETIME_SECONDS: f64 = 600.0;

#[derive(Clone, Debug)]
pub struct CreatedConfirmation {
    pub id: String,
    pub expires_at: SystemTime,
}

#[derive(Clone, Debug)]
pub struct Confirmation {
    pub id: String,
    pub connection_id: i64,
    pub app_name: String,
    pub kind: String,
    pub operation: String,
    pub target_id: Option<i64>,
    pub reason: String,
    pub step_up_tenant: i64,
    pub step_up_user: i64,
    pub step_up_tenant_name: Option<String>,
    pub requested_permission: Option<AgentPermission>,
    pub status: String,
    pub expires_at: SystemTime,
}

impl Confirmation {
    pub fn pending(&self) -> bool {
        self.status == "pending"
    }
}

pub(crate) fn valid_confirm_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn utc_rfc3339(ts: SystemTime) -> Option<String> {
    let ts = jiff::Timestamp::try_from(ts).ok()?;
    let whole = jiff::Timestamp::from_second(ts.as_second()).ok()?;
    Some(whole.to_string())
}

/// Cancels all pending confirmations whose working or target tenant is `tenant`
/// inside the caller's open transaction, returning the cancelled confirmation
/// IDs to broadcast after commit.
pub(crate) async fn cancel_pending_for_tenant_in(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
) -> bilibi_database::Result<Vec<String>> {
    let rows = sql
        .query(
            "UPDATE core_agent_confirmations SET status='cancelled',cancelled_by='tenant_ai_switch',ended_at=now() WHERE (tenant_id=$1 OR step_up_tenant_id=$1) AND status='pending' RETURNING id",
            &[&tenant],
        )
        .await?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Cancels all pending confirmations and clears any unused single-use
/// confirmation proofs on `connection_ids` inside the caller's open
/// transaction, returning the cancelled confirmation IDs to broadcast after
/// commit.
pub(crate) async fn cancel_pending_in(
    sql: &Transaction<'_>,
    connection_ids: &[i64],
) -> bilibi_database::Result<Vec<String>> {
    if connection_ids.is_empty() {
        return Ok(Vec::new());
    }
    bilibi_step_up::clear_agent_fresh(sql, connection_ids).await?;
    let rows = sql
        .query(
            "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE connection_id=ANY($1) AND status='pending' RETURNING id",
            &[&connection_ids],
        )
        .await?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Cancels pending confirmations of `kind` on `connection` inside the caller's
/// open transaction and returns the cancelled IDs to broadcast after commit.
pub(crate) async fn cancel_pending_kind_in(
    sql: &Transaction<'_>,
    connection: i64,
    kind: &str,
    except_id: Option<&str>,
) -> bilibi_database::Result<Vec<String>> {
    let rows = sql
        .query(
            "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE connection_id=$1 AND kind=$2 AND status='pending' AND ($3::text IS NULL OR id<>$3) RETURNING id",
            &[&connection, &kind, &except_id],
        )
        .await?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Cancels all pending confirmations and clears any unused single-use
/// confirmation proofs tied to a terminated browser session, waking waiting
/// AI polls.
pub(crate) async fn cancel_pending_for_session(
    db: &Db,
    sender: &tokio::sync::broadcast::Sender<String>,
    session: &str,
) {
    let Ok(client) = db.get().await else {
        return;
    };
    let Ok(rows) = client
        .query(
            "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE browser_session_hash=sha256(convert_to($1,'UTF8')) AND status='pending' RETURNING id",
            &[&session],
        )
        .await
    else {
        return;
    };
    if let Ok(connections) = client
        .query(
            "SELECT id FROM core_agent_connections WHERE enabled_session_id=$1 AND revoked_at IS NULL",
            &[&session],
        )
        .await
    {
        let ids: Vec<i64> = connections.into_iter().map(|row| row.get(0)).collect();
        let _ = bilibi_step_up::clear_agent_fresh(&**client, &ids).await;
    }
    for row in rows {
        let _ = sender.send(row.get(0));
    }
}

impl AgentAccess {
    pub(crate) fn notify_confirmations(&self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            let _ = self.confirmations.send(id);
        }
    }

    /// Locks, in connection order, the connections with an unexpired pending
    /// permission raise in `tenant` and returns those raises with the
    /// connection state they were locked at (its resulting workplace).
    pub(crate) async fn pending_raises_in(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
    ) -> bilibi_database::Result<Vec<tokio_postgres::Row>> {
        sql.query(
            "SELECT c.id,c.requested_permission,conn.id,conn.tenant_id,conn.user_id,conn.enabled_session_id,conn.acting_tenant_id,conn.acting_user_id,conn.acting_company_id,conn.identity_id,c.step_up_user_id FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id WHERE c.step_up_tenant_id=$1 AND c.kind='permission' AND c.status='pending' AND c.expires_at>now() ORDER BY conn.id FOR UPDATE OF conn",
            &[&tenant],
        )
        .await
        .map_err(Into::into)
    }

    /// Cancels, inside a role-cap write, each unexpired pending permission
    /// raise in `tenant` that the edit itself makes ineligible: its requested
    /// level fits the working membership's effective cap under `before` and
    /// exceeds it under `after`. A raise whose working membership is
    /// unavailable, or whose connection no longer works in `tenant`, is left
    /// for its own status check. Each affected connection is audited.
    pub(crate) async fn cancel_capped_raises_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        before: &BTreeMap<String, AgentPermission>,
        after: &BTreeMap<String, AgentPermission>,
    ) -> bilibi_database::Result<Vec<String>> {
        let mut ids = Vec::<String>::new();
        for row in self.pending_raises_in(tx.sql(), tenant).await? {
            let requested =
                crate::permission_from_code(row.get::<_, &str>(1)).map_err(|_| Error::Internal)?;
            let target = working::WorkingTarget {
                connection_id: row.get(2),
                tenant: row.get(3),
                user: row.get(4),
                enabled_session: row.get(5),
                acting: row.get::<_, Option<i64>>(6).zip(row.get(7)),
                acting_company: row.get(8),
                identity: row.get(9),
            };
            let working = match self.working_scope_for(tx.sql(), &target).await {
                Ok(working) => working,
                Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => continue,
                Err(OAuthError::Other(error)) => return Err(error),
                Err(_) => return Err(Error::Internal),
            };
            if (working.tenant(), working.user()) != (tenant, row.get::<_, i64>(10)) {
                continue;
            }
            let active = active_role_codes(tx.sql(), &working).await?;
            if requested <= crate::role_caps::cap_for(before, &active)
                && requested > crate::role_caps::cap_for(after, &active)
            {
                ids.push(row.get(0));
            }
        }
        if ids.is_empty() {
            return Ok(ids);
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .query(
                        "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE step_up_tenant_id=$1 AND id=ANY($2) AND kind='permission' AND status='pending' AND expires_at>now() RETURNING id,connection_id,requested_permission",
                        &[&tenant, &ids],
                    )
                    .await?;
                let mut cancelled = Vec::with_capacity(rows.len());
                let mut changes = Vec::with_capacity(rows.len());
                for row in rows {
                    cancelled.push(row.get(0));
                    let requested: String = row.get(2);
                    changes.push(change(
                        "agent_connection",
                        row.get(1),
                        json!({"permission_request": "pending", "requested_permission": requested}),
                        json!({"permission_request": "cancelled", "requested_permission": requested, "reason": "role_cap_lowered"}),
                    ));
                }
                Ok((cancelled, changes))
            })
        })
        .await
    }

    /// Records a pending permission raise inside an open write transaction,
    /// cancelling any superseded request for the same connection.
    pub(crate) async fn create_permission_confirmation_in(
        &self,
        tx: &MutationTransaction<'_>,
        scope: &Scope,
        cap_scope: &Scope,
        connection: &Connection,
        requested: AgentPermission,
    ) -> std::result::Result<(CreatedConfirmation, Vec<String>), OAuthError> {
        let enabled_session = connection
            .enabled_session
            .as_deref()
            .ok_or(OAuthError::AccessDenied)?;
        let session = crate::secrets::digest(enabled_session);
        if scope
            .agent()
            .is_some_and(|agent| agent.browser_session_fingerprint() != Some(session.as_slice()))
        {
            return Err(OAuthError::AccessDenied);
        }
        if requested <= connection.permission || requested == AgentPermission::Review {
            return Err(OAuthError::InvalidRequest);
        }
        self.settings
            .lock_tenant_override(tx, cap_scope, crate::ROLE_PERMISSION_CAPS)
            .await?;
        let sql = tx.sql();
        let cap = crate::role_caps::effective_cap(sql, &self.settings, cap_scope).await?;
        if requested > cap {
            return Err(OAuthError::PermissionCapped(cap));
        }
        let (working_tenant, working_user) = connection
            .acting
            .unwrap_or((connection.tenant, connection.user));
        self.settings
            .lock_tenant_override_shared(sql, working_tenant, crate::TENANT_AI_ENABLED)
            .await?;
        if !crate::tenant_switch::is_enabled(sql, &self.settings, working_tenant).await? {
            return Err(OAuthError::TenantOff);
        }
        let cancelled = cancel_pending_kind_in(sql, connection.id, "permission", None).await?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let row = sql
            .query_one(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,expires_at) VALUES($1,$4,$5,$4,$5,$6,$2,$3,$7,'permission',$8,'code_required',$9,now()+make_interval(secs => $10::double precision)) RETURNING expires_at",
                &[
                    &id,
                    &connection.tenant,
                    &connection.user,
                    &working_tenant,
                    &working_user,
                    &connection.id,
                    &session,
                    &STEP_UP_PERMISSION,
                    &requested.code(),
                    &CONFIRM_LIFETIME_SECONDS,
                ],
            )
            .await?;
        Ok((
            CreatedConfirmation {
                id,
                expires_at: row.get(0),
            },
            cancelled,
        ))
    }

    /// Records a pending 2FA confirmation when any AI commit hits
    /// `Error::StepUpRequired`, so the person can type their 2FA code in
    /// Bilibi instead of chat.
    pub async fn create_step_up_confirmation(
        &self,
        db: &Db,
        scope: &Scope,
        operation: &str,
        reason: &str,
        operations: &[PlannedOperation],
    ) -> std::result::Result<CreatedConfirmation, OAuthError> {
        let agent = scope.agent().ok_or(OAuthError::AccessDenied)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(OAuthError::AccessDenied)?;
        if operation.is_empty()
            || operation.len() > 255
            || reason.is_empty()
            || reason.len() > 100
            || operation == STEP_UP_PERMISSION
        {
            return Err(OAuthError::InvalidRequest);
        }
        let target_id = if let Some((field, _)) = self.step_up.confirmation_target(operation) {
            let mut matching = operations.iter().filter(|op| op.key == operation);
            let target = matching
                .next()
                .and_then(|op| op.input[field].as_i64())
                .filter(|id| *id > 0)
                .ok_or(OAuthError::InvalidRequest)?;
            if matching.next().is_some() {
                return Err(OAuthError::InvalidRequest);
            }
            Some(target)
        } else {
            None
        };
        let client = db.get().await?;
        let connection = self
            .connection(&**client, agent.connection(), false)
            .await?;
        let Some(enabled_session) = connection.enabled_session.as_deref() else {
            return Err(OAuthError::InvalidGrant);
        };
        if !connection.live
            || crate::secrets::digest(enabled_session).as_slice() != session
            || !self
                .holder_live(
                    &**client,
                    connection.tenant,
                    connection.user,
                    connection.identity,
                    enabled_session,
                )
                .await?
        {
            return Err(OAuthError::InvalidGrant);
        }
        let (step_up_tenant, step_up_user) = if operation == bilibi_user::SIGN_IN {
            if let Some(target) = operations
                .iter()
                .find(|op| op.key == working::SWITCH_TENANT)
                .and_then(|op| op.input.get("tenant_id").and_then(Value::as_i64))
                .filter(|id| *id > 0 && *id != scope.tenant())
            {
                match self.entry(&**client, scope, &connection, target).await {
                    Ok(Some(entering)) => (entering.tenant(), entering.user()),
                    Ok(None) => (connection.tenant, connection.user),
                    Err(_) => return Err(OAuthError::AccessDenied),
                }
            } else {
                (scope.tenant(), scope.user())
            }
        } else {
            (scope.tenant(), scope.user())
        };
        let id = uuid::Uuid::new_v4().simple().to_string();
        let row = client
            .query_one(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,expires_at,target_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'step_up',$10,$11,now()+make_interval(secs => $12::double precision),$13) RETURNING expires_at",
                &[
                    &id,
                    &scope.tenant(),
                    &scope.user(),
                    &step_up_tenant,
                    &step_up_user,
                    &connection.id,
                    &connection.tenant,
                    &connection.user,
                    &session,
                    &operation,
                    &reason,
                    &CONFIRM_LIFETIME_SECONDS,
                    &target_id,
                ],
            )
            .await?;
        Ok(CreatedConfirmation {
            id,
            expires_at: row.get(0),
        })
    }

    /// Long-polling status check for the AI (`core.agent.confirm.status`),
    /// matching `review_status`: waits up to 25 seconds for the person to
    /// confirm or cancel in the browser.
    pub async fn confirmation_status(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: &str,
        wait_seconds: u64,
    ) -> std::result::Result<Value, OAuthError> {
        if !valid_confirm_id(id) {
            return Err(OAuthError::NotFound);
        }
        let agent = scope.agent().ok_or(OAuthError::AccessDenied)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(OAuthError::AccessDenied)?;
        let read = async |db: &Db| {
            let client = db.get().await?;
            let row = client
                .query_opt(
                    "SELECT c.kind,c.operation,c.status,c.expires_at<=now() AS expired,c.browser_session_hash=$5 AS same_session,c.requested_permission,c.expires_at,conn.permission_level,conn.revoked_at IS NULL AS live,conn.enabled_session_id,conn.tenant_id,conn.user_id,conn.identity_id,conn.acting_tenant_id,conn.acting_user_id,conn.acting_company_id,c.target_id FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id WHERE c.id=$1 AND ((c.tenant_id=$2 AND c.user_id=$3) OR c.kind='permission') AND c.connection_id=$4",
                    &[&id, &scope.tenant(), &scope.user(), &agent.connection(), &session],
                )
                .await?
                .ok_or(OAuthError::NotFound)?;
            if !row.get::<_, bool>(4) {
                return Err(OAuthError::AccessDenied);
            }
            let kind: String = row.get(0);
            let operation: String = row.get(1);
            let mut status: String = row.get(2);
            let expired: bool = row.get(3);
            let live: bool = row.get(8);
            let enabled_session: Option<String> = row.get(9);
            let conn_tenant: i64 = row.get(10);
            let conn_user: i64 = row.get(11);
            let conn_identity: Option<i64> = row.get(12);
            let target_id: Option<i64> = row.get(16);
            let working_target = working::WorkingTarget {
                connection_id: agent.connection(),
                tenant: conn_tenant,
                user: conn_user,
                enabled_session: enabled_session.as_deref(),
                acting: row
                    .get::<_, Option<i64>>(13)
                    .zip(row.get::<_, Option<i64>>(14)),
                acting_company: row.get(15),
                identity: conn_identity,
            };
            if status == "pending" {
                if expired {
                    let _ = client
                        .execute(
                            "UPDATE core_agent_confirmations SET status='expired',ended_at=now() WHERE id=$1 AND status='pending' AND expires_at<=now()",
                            &[&id],
                        )
                        .await;
                    status = "expired".to_owned();
                } else {
                    let session_ok = match enabled_session.as_deref() {
                        Some(live_session)
                            if live
                                && crate::secrets::digest(live_session).as_slice() == session =>
                        {
                            self.holder_live(
                                &**client,
                                conn_tenant,
                                conn_user,
                                conn_identity,
                                live_session,
                            )
                            .await?
                        }
                        _ => false,
                    };
                    if !session_ok {
                        let _ = client
                            .execute(
                                "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                                &[&id],
                            )
                            .await;
                        status = "cancelled".to_owned();
                    } else if kind == "permission" {
                        let requested = row
                            .get::<_, Option<String>>(5)
                            .as_deref()
                            .map(crate::permission_from_code)
                            .transpose()?;
                        let cap_ok = match self.working_scope_for(&**client, &working_target).await
                        {
                            Ok(cap_scope) => {
                                let cap = crate::role_caps::effective_cap(
                                    &**client,
                                    &self.settings,
                                    &cap_scope,
                                )
                                .await?;
                                requested.is_some_and(|req| req <= cap)
                            }
                            Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => false,
                            Err(error) => return Err(error),
                        };
                        if !cap_ok {
                            let _ = client
                                .execute(
                                    "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                                    &[&id],
                                )
                                .await;
                            status = "cancelled".to_owned();
                        }
                    }
                }
            }
            let mut body = json!({
                "confirm_id": id,
                "kind": kind,
                "operation": operation,
                "status": status,
                "expires_at": utc_rfc3339(row.get(6)),
            });
            if status == "confirmed" {
                let stored = crate::permission_from_code(&row.get::<_, String>(7))?;
                let cap = match self.working_scope_for(&**client, &working_target).await {
                    Ok(cap_scope) => {
                        crate::role_caps::effective_cap(&**client, &self.settings, &cap_scope)
                            .await?
                    }
                    Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => {
                        AgentPermission::Review
                    }
                    Err(error) => return Err(error),
                };
                let effective = stored.min(cap);
                body["step_up_window_opened"] = json!(target_id.is_none());
                body["permission"] = json!(effective.code());
                body["permission_cap"] = json!(cap.code());
            } else if kind == "permission" {
                body["requested_permission"] = json!(row.get::<_, Option<String>>(5));
            }
            Ok::<Value, OAuthError>(body)
        };
        self.ensure_session_bridge();
        let mut receiver = self.confirmations.subscribe();
        let first = read(db).await?;
        if first["status"].as_str() != Some("pending") || wait_seconds == 0 {
            return Ok(first);
        }
        db.release();
        let wait = Duration::from_secs(wait_seconds.min(25));
        let _ = tokio::time::timeout(wait, async {
            loop {
                match receiver.recv().await {
                    Ok(changed) if changed == id => break,
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) | Err(RecvError::Closed) => break,
                }
            }
        })
        .await;
        read(db).await
    }

    /// Loads one confirmation for `/ai/confirm/{id}` in the browser. Refuses
    /// other accounts, agents and impersonators, and marks expired or
    /// switched-off confirmations closed.
    pub async fn load_confirmation(
        &self,
        db: &Db,
        scope: &Scope,
        id: &str,
    ) -> std::result::Result<Confirmation, OAuthError> {
        self_service(scope)?;
        if !valid_confirm_id(id) {
            return Err(OAuthError::NotFound);
        }
        let client = db.get().await?;
        let owner = self.viewer_connections_owner(&**client, scope).await?;
        let row = client
            .query_opt(
                "SELECT c.connection_id,conn.tenant_id,conn.user_id,c.browser_session_hash,c.kind,c.operation,c.reason,c.requested_permission,c.status,c.expires_at,c.expires_at<=now() AS expired,COALESCE(conn.display_label,conn.agent_id),conn.revoked_at IS NULL AS live,conn.enabled_session_id,c.step_up_tenant_id,c.step_up_user_id,t.name,c.tenant_id,c.user_id,conn.identity_id,c.target_id,c.cancelled_by FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id LEFT JOIN tenants t ON t.id=c.step_up_tenant_id AND c.step_up_tenant_id<>$2 WHERE c.id=$1",
                &[&id, &scope.tenant()],
            )
            .await?
            .ok_or(OAuthError::NotFound)?;
        let conf_tenant: i64 = row.get(17);
        let conf_user: i64 = row.get(18);
        let conn_identity: Option<i64> = row.get(19);
        let cancelled_by: Option<String> = row.get(21);
        if !owner.owns_connection(conf_tenant, conf_user, conn_identity) {
            return Err(OAuthError::NotFound);
        }
        let connection_id: i64 = row.get(0);
        let conn_tenant: i64 = row.get(1);
        let conn_user: i64 = row.get(2);
        let stored_hash: Vec<u8> = row.get(3);
        let kind: String = row.get(4);
        let operation: String = row.get(5);
        let reason: String = row.get(6);
        let requested: Option<String> = row.get(7);
        let mut status: String = row.get(8);
        let expires_at: SystemTime = row.get(9);
        let expired: bool = row.get(10);
        let app_name: String = row.get(11);
        let live: bool = row.get(12);
        let enabled_session: Option<String> = row.get(13);
        let step_up_tenant: i64 = row.get(14);
        let step_up_user: i64 = row.get(15);
        let step_up_tenant_name: Option<String> = row.get(16);
        let requested_permission = requested
            .as_deref()
            .map(crate::permission_from_code)
            .transpose()?;

        if status == "pending"
            || (status == "cancelled" && cancelled_by.as_deref() == Some("tenant_ai_switch"))
        {
            let tenant_enabled =
                crate::tenant_switch::is_enabled(&**client, &self.settings, conf_tenant).await?
                    && (step_up_tenant == conf_tenant
                        || crate::tenant_switch::is_enabled(
                            &**client,
                            &self.settings,
                            step_up_tenant,
                        )
                        .await?);
            if !tenant_enabled {
                return Err(OAuthError::TenantOff);
            }
        }

        if status == "pending" {
            if expired {
                let _ = client
                    .execute(
                        "UPDATE core_agent_confirmations SET status='expired',ended_at=now() WHERE id=$1 AND status='pending'",
                        &[&id],
                    )
                    .await;
                let _ = self.confirmations.send(id.to_owned());
                status = "expired".to_owned();
            } else {
                let session_ok = match enabled_session.as_deref() {
                    Some(session)
                        if live
                            && crate::secrets::digest(session).as_slice()
                                == stored_hash.as_slice() =>
                    {
                        self.holder_live(&**client, conn_tenant, conn_user, conn_identity, session)
                            .await?
                    }
                    _ => false,
                };
                if !session_ok {
                    let _ = client
                        .execute(
                            "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                            &[&id],
                        )
                        .await;
                    let _ = self.confirmations.send(id.to_owned());
                    status = "cancelled".to_owned();
                } else if kind == "permission" {
                    let cap_scope = match self.connection(&**client, connection_id, false).await {
                        Ok(connection)
                            if connection.live
                                && connection
                                    .acting
                                    .unwrap_or((connection.tenant, connection.user))
                                    == (step_up_tenant, step_up_user) =>
                        {
                            match self.working_for_connection(&**client, &connection).await {
                                Ok(target) => Some(target),
                                Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => {
                                    None
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        Ok(_) | Err(OAuthError::InvalidGrant) => None,
                        Err(error) => return Err(error),
                    };
                    let cap_ok = match (cap_scope.as_ref(), requested_permission) {
                        (Some(cap_scope), Some(req)) => {
                            req <= crate::role_caps::effective_cap(
                                &**client,
                                &self.settings,
                                cap_scope,
                            )
                            .await?
                        }
                        _ => false,
                    };
                    if !cap_ok {
                        let _ = client
                            .execute(
                                "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                                &[&id],
                            )
                            .await;
                        let _ = self.confirmations.send(id.to_owned());
                        status = "cancelled".to_owned();
                    }
                }
            }
        }
        Ok(Confirmation {
            id: id.to_owned(),
            connection_id,
            app_name,
            kind,
            operation,
            target_id: row.get(20),
            reason,
            step_up_tenant,
            step_up_user,
            step_up_tenant_name,
            requested_permission,
            status,
            expires_at,
        })
    }

    /// Fallback provider destination for an unenrolled `StepUp` control.
    pub(crate) async fn step_up_prompt(&self, scope: &Scope, back: &str) -> String {
        self.step_up.prompt(scope, back).await.unwrap_or_default()
    }

    /// Confirms a pending `/ai/confirm/{id}` request after locking its
    /// connection and confirmation rows and verifying a fresh 2FA code. A
    /// permission raise is rechecked before it is applied.
    pub async fn submit_confirmation(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: &str,
        code: &str,
    ) -> std::result::Result<Confirmation, OAuthError> {
        self_service(scope)?;
        if !valid_confirm_id(id) {
            return Err(OAuthError::NotFound);
        }
        let tenant = scope.tenant();
        let user = scope.user();
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("agent_access.confirmation.confirm"),
            )
            .await?;

        let owner = self.viewer_connections_owner(tx.sql(), scope).await?;
        let locator = tx
            .sql()
            .query_opt(
                "SELECT c.connection_id,c.tenant_id,c.user_id,conn.identity_id,c.step_up_tenant_id FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id WHERE c.id=$1",
                &[&id],
            )
            .await?;
        let Some(locator) = locator else {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        };
        let connection_id: i64 = locator.get(0);
        let conf_tenant: i64 = locator.get(1);
        let conf_user: i64 = locator.get(2);
        let locator_step_up_tenant: i64 = locator.get(4);
        if !owner.owns_connection(conf_tenant, conf_user, locator.get(3)) {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        }
        // Acquire shared tenant-switch lock(s) in deterministic tenant order
        // before locking the confirmation row so a concurrent switch-off cannot
        // deadlock or race with confirming a pending 2FA request.
        let mut lock_tenants = vec![conf_tenant];
        if locator_step_up_tenant != conf_tenant {
            lock_tenants.push(locator_step_up_tenant);
            lock_tenants.sort_unstable();
        }
        for lock_tenant in lock_tenants {
            self.settings
                .lock_tenant_override_shared(tx.sql(), lock_tenant, crate::TENANT_AI_ENABLED)
                .await?;
        }

        let connection = match self.connection(tx.sql(), connection_id, true).await {
            Ok(conn) if conn.live => conn,
            Ok(_) | Err(OAuthError::InvalidGrant) => {
                tx.rollback().await?;
                return self.load_confirmation(db, scope, id).await;
            }
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error);
            }
        };
        let (conn_tenant, conn_user, conn_identity) =
            (connection.tenant, connection.user, connection.identity);
        if !owner.owns_connection(conf_tenant, conf_user, conn_identity) {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        }

        let row = tx
            .sql()
            .query_opt(
                "SELECT browser_session_hash,kind,operation,step_up_tenant_id,step_up_user_id,requested_permission,status,expires_at<=now() AS expired,target_id FROM core_agent_confirmations WHERE id=$1 FOR UPDATE",
                &[&id],
            )
            .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        };
        let stored_hash: Vec<u8> = row.get(0);
        let kind: String = row.get(1);
        let operation: String = row.get(2);
        let step_up_tenant: i64 = row.get(3);
        let step_up_user: i64 = row.get(4);
        let requested_code: Option<String> = row.get(5);
        let requested = requested_code
            .as_deref()
            .map(crate::permission_from_code)
            .transpose()?;
        let status: String = row.get(6);
        let expired: bool = row.get(7);
        if status != "pending" || expired {
            tx.rollback().await?;
            return self.load_confirmation(db, scope, id).await;
        }
        if !crate::tenant_switch::is_enabled(tx.sql(), &self.settings, conf_tenant).await?
            || (step_up_tenant != conf_tenant
                && !crate::tenant_switch::is_enabled(tx.sql(), &self.settings, step_up_tenant)
                    .await?)
        {
            tx.rollback().await?;
            return self.load_confirmation(db, scope, id).await;
        }

        let holder = match connection.enabled_session.as_deref() {
            Some(session)
                if crate::secrets::digest(session).as_slice() == stored_hash.as_slice() =>
            {
                crate::portable::holder_authority(
                    &self.sessions,
                    &self.users,
                    tx.sql(),
                    conn_tenant,
                    conn_user,
                    conn_identity,
                    session,
                )
                .await?
            }
            _ => None,
        };
        let Some((_, holder_auth)) = holder else {
            tx.rollback().await?;
            return self.load_confirmation(db, scope, id).await;
        };

        let (working_tenant, working_user) = connection.acting.unwrap_or((conn_tenant, conn_user));
        let working_admitted = (kind != "permission"
            || (working_tenant, working_user) == (step_up_tenant, step_up_user))
            && (working_tenant == conn_tenant || holder_auth.admits_tenant(working_tenant));
        if !working_admitted {
            tx.rollback().await?;
            let _ = client
                .execute(
                    "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                    &[&id],
                )
                .await;
            let _ = self.confirmations.send(id.to_owned());
            return self.load_confirmation(db, scope, id).await;
        }

        let proof_account = (step_up_tenant, step_up_user);
        let presenting = if proof_account != (tenant, user) {
            let (proof_tenant, proof_user) = proof_account;
            let admitted = proof_tenant == conn_tenant || holder_auth.admits_tenant(proof_tenant);
            let target_scope = if admitted {
                match self
                    .users
                    .acting_scope(tx.sql(), scope, proof_tenant, proof_user)
                    .await
                {
                    Ok(target_scope) => Some(target_scope),
                    Err(
                        Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid,
                    ) => None,
                    Err(error) => {
                        let _ = tx.rollback().await;
                        return Err(error.into());
                    }
                }
            } else {
                None
            };
            let Some(target_scope) = target_scope else {
                tx.rollback().await?;
                let _ = client
                    .execute(
                        "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                        &[&id],
                    )
                    .await;
                let _ = self.confirmations.send(id.to_owned());
                return self.load_confirmation(db, scope, id).await;
            };
            target_scope.presenting_step_up(code)
        } else {
            scope.clone().presenting_step_up(code)
        };
        if kind == "permission" {
            let cap_scope = match self.working_for_connection(tx.sql(), &connection).await {
                Ok(cap_scope) => Some(cap_scope),
                Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => None,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            };
            let cap_ok = match (cap_scope.as_ref(), requested) {
                (Some(cap_scope), Some(req)) => {
                    req <= crate::role_caps::effective_cap(tx.sql(), &self.settings, cap_scope)
                        .await?
                }
                _ => false,
            };
            if !cap_ok {
                tx.rollback().await?;
                let _ = client
                    .execute(
                        "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND status='pending'",
                        &[&id],
                    )
                    .await;
                let _ = self.confirmations.send(id.to_owned());
                return self.load_confirmation(db, scope, id).await;
            }
        }

        let target_id: Option<i64> = row.get(8);
        let target = target_id.map_or_else(
            || format!("agent_connection:{connection_id}"),
            |id| id.to_string(),
        );
        let step_up_result = if kind == "permission" {
            self.step_up
                .require_code_for_connection(
                    &presenting,
                    connection_id,
                    STEP_UP_PERMISSION,
                    &target,
                )
                .await
        } else {
            self.step_up
                .confirm_for_connection(tx.sql(), &presenting, connection_id, &operation, &target)
                .await
        };
        if let Err(error) = step_up_result {
            let _ = tx.rollback().await;
            return Err(error.into());
        }

        let old_permission = connection.permission.code().to_owned();
        let confirm_id = id.to_owned();
        let is_permission = kind == "permission";
        let requested_code = requested.map(AgentPermission::code).map(str::to_owned);
        let cancelled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let mut changes = Vec::new();
                    let mut cancelled = Vec::new();
                    if is_permission {
                        let requested = requested_code.ok_or(Error::Internal)?;
                        sql.execute(
                            "UPDATE core_agent_connections SET permission_level=$2,updated_at=now() WHERE id=$1",
                            &[&connection_id, &requested],
                        )
                        .await?;
                        changes.push(change(
                            "agent_connection",
                            connection_id,
                            json!({"permission":old_permission}),
                            json!({"permission":requested,"via":"confirm_link"}),
                        ));
                        cancelled = cancel_pending_kind_in(
                            sql,
                            connection_id,
                            "permission",
                            Some(&confirm_id),
                        )
                        .await?;
                    }
                    sql.execute(
                        "UPDATE core_agent_confirmations SET status='confirmed',ended_at=now() WHERE id=$1",
                        &[&confirm_id],
                    )
                    .await?;
                    if !is_permission {
                        changes.push(change(
                            "agent_connection",
                            connection_id,
                            json!({"confirmation":confirm_id,"status":"pending"}),
                            json!({"confirmation":confirm_id,"status":"confirmed","kind":kind}),
                        ));
                    }
                    Ok((cancelled, changes))
                })
            })
            .await?;
        let recipients = if is_permission {
            self.connection_owner_recipients(tx.sql(), conn_tenant, conn_user, conn_identity)
                .await?
        } else {
            Vec::new()
        };
        tx.commit().await?;
        let _ = self.confirmations.send(id.to_owned());
        self.notify_confirmations(cancelled);
        self.notify_recipients(recipients);
        self.load_confirmation(db, scope, id).await
    }

    /// Cancels a pending confirmation from `/ai/confirm/{id}` and wakes waiting AI polls.
    pub async fn cancel_confirmation(
        &self,
        db: &Db,
        scope: &Scope,
        id: &str,
    ) -> std::result::Result<Confirmation, OAuthError> {
        self_service(scope)?;
        if !valid_confirm_id(id) {
            return Err(OAuthError::NotFound);
        }
        let client = db.get().await?;
        let owner = self.viewer_connections_owner(&**client, scope).await?;
        let _ = client
            .execute(
                "UPDATE core_agent_confirmations c SET status='cancelled',ended_at=now() FROM core_agent_connections conn WHERE c.id=$1 AND conn.id=c.connection_id AND (($4::bigint IS NOT NULL AND conn.identity_id=$4) OR (conn.identity_id IS NULL AND c.tenant_id=$2 AND c.user_id=$3)) AND c.status='pending'",
                &[
                    &id,
                    &owner.tenant(),
                    &owner.user(),
                    &owner.portable_identity(),
                ],
            )
            .await?;
        let _ = self.confirmations.send(id.to_owned());
        self.load_confirmation(db, scope, id).await
    }
}
