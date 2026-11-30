//! Short-lived browser 2FA confirmations for an AI connection:
//! - Turning on "Save without asking me" requested by the AI
//! - Any Base Step-up check the AI hits during work
//!
//! No credential enters the URL (`/ai/confirm/{32-char hex}`). Opening or
//! confirming requires the signed-in human owner in the browser while the
//! originating connection's browser-session switch stays live.
use crate::{
    change, self_service, working, AgentAccess, Connection, OAuthError, STEP_UP_SAVE_WITHOUT_ASKING,
};
use bilibi_agent_api::plans::PlannedOperation;
use bilibi_database::{Db, Error};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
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
    pub reason: String,
    pub step_up_tenant: i64,
    pub step_up_user: i64,
    pub step_up_tenant_name: Option<String>,
    pub save_without_asking_until: Option<SystemTime>,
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

/// Cancels all pending confirmations on `connection_ids` inside the caller's
/// open transaction and returns the cancelled IDs to broadcast after commit.
pub(crate) async fn cancel_pending_in(
    sql: &Transaction<'_>,
    connection_ids: &[i64],
) -> bilibi_database::Result<Vec<String>> {
    if connection_ids.is_empty() {
        return Ok(Vec::new());
    }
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

/// Cancels all pending confirmations tied to a terminated browser session and
/// wakes waiting AI polls.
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

    /// Records a pending "Save without asking me" confirmation inside an open
    /// write transaction (`core.agent.save_without_asking.enable`), cancelling
    /// any superseded pending request for the same connection.
    pub(crate) async fn create_save_without_asking_confirmation_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        connection: &Connection,
        until: Option<SystemTime>,
    ) -> std::result::Result<(CreatedConfirmation, Vec<String>), OAuthError> {
        let agent = scope.agent().ok_or(OAuthError::AccessDenied)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(OAuthError::AccessDenied)?;
        if let Some(ts) = until {
            let future: bool = sql
                .query_one("SELECT $1::timestamptz > now()", &[&ts])
                .await?
                .get(0);
            if !future {
                return Err(OAuthError::InvalidRequest);
            }
        }
        let cancelled =
            cancel_pending_kind_in(sql, connection.id, "save_without_asking", None).await?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let row = sql
            .query_one(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,save_without_asking_until,expires_at) VALUES($1,$2,$3,$2,$3,$4,$5,$6,$7,'save_without_asking',$8,'code_required',$9,CASE WHEN $9::timestamptz IS NOT NULL THEN LEAST(now()+make_interval(secs => $10::double precision),$9::timestamptz) ELSE now()+make_interval(secs => $10::double precision) END) RETURNING expires_at",
                &[
                    &id,
                    &scope.tenant(),
                    &scope.user(),
                    &connection.id,
                    &connection.tenant,
                    &connection.user,
                    &session,
                    &STEP_UP_SAVE_WITHOUT_ASKING,
                    &until,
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
            || operation == STEP_UP_SAVE_WITHOUT_ASKING
        {
            return Err(OAuthError::InvalidRequest);
        }
        let client = self.db.get().await?;
        let connection = self
            .connection(&**client, agent.connection(), false)
            .await?;
        let Some(enabled_session) = connection.enabled_session.as_deref() else {
            return Err(OAuthError::InvalidGrant);
        };
        if !connection.live
            || crate::secrets::digest(enabled_session).as_slice() != session
            || !self
                .sessions
                .is_live(
                    &**client,
                    connection.tenant,
                    connection.user,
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
                    Ok(None) => (scope.tenant(), scope.user()),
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
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'step_up',$10,$11,now()+make_interval(secs => $12::double precision)) RETURNING expires_at",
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
        let read = || async {
            let client = self.db.get().await?;
            let row = client
                .query_opt(
                    "SELECT c.kind,c.operation,c.status,(c.expires_at<=now() OR (c.save_without_asking_until IS NOT NULL AND c.save_without_asking_until<=now())) AS expired,c.browser_session_hash=$5 AS same_session,c.save_without_asking_until,c.expires_at,(conn.save_without_asking AND (conn.save_without_asking_until IS NULL OR conn.save_without_asking_until>now())) AS active_auto_save,conn.save_without_asking_until AS live_until,conn.revoked_at IS NULL AS live,conn.enabled_session_id,c.connection_tenant_id,c.connection_user_id FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id WHERE c.id=$1 AND c.tenant_id=$2 AND c.user_id=$3 AND c.connection_id=$4",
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
            let live: bool = row.get(9);
            let enabled_session: Option<String> = row.get(10);
            let conn_tenant: i64 = row.get(11);
            let conn_user: i64 = row.get(12);
            if status == "pending" {
                if expired {
                    let _ = client
                        .execute(
                            "UPDATE core_agent_confirmations SET status='expired',ended_at=now() WHERE id=$1 AND status='pending' AND (expires_at<=now() OR (save_without_asking_until IS NOT NULL AND save_without_asking_until<=now()))",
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
                            self.sessions
                                .is_live(&**client, conn_tenant, conn_user, live_session)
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
                body["step_up_window_opened"] = json!(true);
                let active: bool = row.get(7);
                let live_until: Option<SystemTime> = active
                    .then(|| row.get::<_, Option<SystemTime>>(8))
                    .flatten();
                body["save_without_asking"] = json!(active);
                body["save_without_asking_until"] = json!(live_until.and_then(utc_rfc3339));
            } else if kind == "save_without_asking" {
                let requested_until: Option<SystemTime> = row.get(5);
                body["requested_until"] = json!(requested_until.and_then(utc_rfc3339));
            }
            Ok::<Value, OAuthError>(body)
        };
        self.ensure_session_bridge();
        let mut receiver = self.confirmations.subscribe();
        let first = read().await?;
        if first["status"].as_str() != Some("pending") || wait_seconds == 0 {
            return Ok(first);
        }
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
        read().await
    }

    /// Loads one confirmation for `/ai/confirm/{id}` in the browser. Refuses
    /// other accounts, agents and impersonators, and marks expired or
    /// switched-off confirmations closed.
    pub async fn load_confirmation(
        &self,
        scope: &Scope,
        id: &str,
    ) -> std::result::Result<Confirmation, OAuthError> {
        self_service(scope)?;
        if !valid_confirm_id(id) {
            return Err(OAuthError::NotFound);
        }
        let client = self.db.get().await?;
        let row = client
            .query_opt(
                "SELECT c.connection_id,c.connection_tenant_id,c.connection_user_id,c.browser_session_hash,c.kind,c.operation,c.reason,c.save_without_asking_until,c.status,c.expires_at,(c.expires_at<=now() OR (c.save_without_asking_until IS NOT NULL AND c.save_without_asking_until<=now())) AS expired,conn.agent_id,conn.revoked_at IS NULL AS live,conn.enabled_session_id,c.step_up_tenant_id,c.step_up_user_id,t.name FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id LEFT JOIN tenants t ON t.id=c.step_up_tenant_id AND c.step_up_tenant_id<>c.tenant_id WHERE c.id=$1 AND c.tenant_id=$2 AND c.user_id=$3",
                &[&id, &scope.tenant(), &scope.user()],
            )
            .await?
            .ok_or(OAuthError::NotFound)?;
        let connection_id: i64 = row.get(0);
        let conn_tenant: i64 = row.get(1);
        let conn_user: i64 = row.get(2);
        let stored_hash: Vec<u8> = row.get(3);
        let kind: String = row.get(4);
        let operation: String = row.get(5);
        let reason: String = row.get(6);
        let until: Option<SystemTime> = row.get(7);
        let mut status: String = row.get(8);
        let expires_at: SystemTime = row.get(9);
        let expired: bool = row.get(10);
        let app_name: String = row.get(11);
        let live: bool = row.get(12);
        let enabled_session: Option<String> = row.get(13);
        let step_up_tenant: i64 = row.get(14);
        let step_up_user: i64 = row.get(15);
        let step_up_tenant_name: Option<String> = row.get(16);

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
                        self.sessions
                            .is_live(&**client, conn_tenant, conn_user, session)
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
                }
            }
        }
        Ok(Confirmation {
            id: id.to_owned(),
            connection_id,
            app_name,
            kind,
            operation,
            reason,
            step_up_tenant,
            step_up_user,
            step_up_tenant_name,
            save_without_asking_until: until,
            status,
            expires_at,
        })
    }

    /// Enrolled 2FA methods for the scope a confirmation will verify against.
    pub(crate) async fn confirmation_enrolled_methods(
        &self,
        scope: &Scope,
        conf: &Confirmation,
    ) -> bilibi_database::Result<Vec<bilibi_step_up::Method>> {
        if (conf.step_up_tenant, conf.step_up_user) == (scope.tenant(), scope.user()) {
            return self.step_up.enrolled_methods(scope).await;
        }
        let target_scope = {
            let client = self.db.get().await?;
            match self
                .users
                .acting_scope(&**client, scope, conf.step_up_tenant, conf.step_up_user)
                .await
            {
                Ok(target) => target,
                Err(Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid) => {
                    return Ok(Vec::new());
                }
                Err(error) => return Err(error),
            }
        };
        self.step_up.enrolled_methods(&target_scope).await
    }

    /// Confirms a pending `/ai/confirm/{id}` request after locking its
    /// connection and confirmation rows and verifying a fresh 2FA code: enables
    /// "Save without asking me" when requested, opens the connection's sliding
    /// 2FA window, and wakes `core.agent.confirm.status`.
    pub async fn submit_confirmation(
        &self,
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
        let mut client = self.db.get().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut client,
                scope.mutation_context("agent_access.confirmation.confirm"),
            )
            .await?;

        let locator = tx
            .sql()
            .query_opt(
                "SELECT connection_id,connection_tenant_id,connection_user_id FROM core_agent_confirmations WHERE id=$1 AND tenant_id=$2 AND user_id=$3",
                &[&id, &tenant, &user],
            )
            .await?;
        let Some(locator) = locator else {
            tx.rollback().await?;
            return Err(OAuthError::NotFound);
        };
        let connection_id: i64 = locator.get(0);
        let conn_tenant: i64 = locator.get(1);
        let conn_user: i64 = locator.get(2);

        let conn = tx
            .sql()
            .query_opt(
                "SELECT enabled_session_id,save_without_asking,save_without_asking_until::text,acting_tenant_id,acting_user_id FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL FOR UPDATE",
                &[&connection_id, &conn_tenant, &conn_user],
            )
            .await?;
        let Some(conn) = conn else {
            tx.rollback().await?;
            drop(client);
            return self.load_confirmation(scope, id).await;
        };

        let row = tx
            .sql()
            .query_opt(
                "SELECT browser_session_hash,kind,operation,step_up_tenant_id,step_up_user_id,save_without_asking_until,status,(expires_at<=now() OR (save_without_asking_until IS NOT NULL AND save_without_asking_until<=now())) AS expired FROM core_agent_confirmations WHERE id=$1 AND tenant_id=$2 AND user_id=$3 FOR UPDATE",
                &[&id, &tenant, &user],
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
        let until: Option<SystemTime> = row.get(5);
        let status: String = row.get(6);
        let expired: bool = row.get(7);
        if status != "pending" || expired {
            tx.rollback().await?;
            drop(client);
            return self.load_confirmation(scope, id).await;
        }

        let enabled_session: Option<String> = conn.get(0);
        let live_session = match enabled_session.as_deref() {
            Some(session)
                if crate::secrets::digest(session).as_slice() == stored_hash.as_slice()
                    && self
                        .sessions
                        .is_live(tx.sql(), conn_tenant, conn_user, session)
                        .await? =>
            {
                Some(session)
            }
            _ => None,
        };
        let Some(live_session) = live_session else {
            tx.rollback().await?;
            drop(client);
            return self.load_confirmation(scope, id).await;
        };

        let working_tenant: i64 = conn.get::<_, Option<i64>>(3).unwrap_or(conn_tenant);
        let working_user: i64 = conn.get::<_, Option<i64>>(4).unwrap_or(conn_user);
        let working_admitted = (working_tenant, working_user) == (tenant, user)
            && (working_tenant == conn_tenant
                || self
                    .sessions
                    .authority_of(tx.sql(), conn_tenant, conn_user, live_session)
                    .await?
                    .is_some_and(|authority| authority.admits_tenant(working_tenant)));
        if !working_admitted {
            tx.rollback().await?;
            let _ = client
                .execute(
                    "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND status='pending'",
                    &[&id, &tenant, &user],
                )
                .await;
            drop(client);
            let _ = self.confirmations.send(id.to_owned());
            return self.load_confirmation(scope, id).await;
        }

        let presenting = if kind == "step_up" && (step_up_tenant, step_up_user) != (tenant, user) {
            let admitted = if step_up_tenant == conn_tenant {
                true
            } else {
                self.sessions
                    .authority_of(tx.sql(), conn_tenant, conn_user, live_session)
                    .await?
                    .is_some_and(|authority| authority.admits_tenant(step_up_tenant))
            };
            let target_scope = if admitted {
                match self
                    .users
                    .acting_scope(tx.sql(), scope, step_up_tenant, step_up_user)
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
                        "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND status='pending'",
                        &[&id, &tenant, &user],
                    )
                    .await;
                drop(client);
                let _ = self.confirmations.send(id.to_owned());
                return self.load_confirmation(scope, id).await;
            };
            target_scope.presenting_step_up(code)
        } else {
            scope.clone().presenting_step_up(code)
        };

        let target = format!("agent_connection:{connection_id}");
        let step_up_result = if kind == "save_without_asking" {
            self.step_up
                .require_code_for_connection(
                    &presenting,
                    connection_id,
                    STEP_UP_SAVE_WITHOUT_ASKING,
                    &target,
                )
                .await
        } else {
            self.step_up
                .confirm_for_connection(&presenting, connection_id, &operation, &target)
                .await
        };
        if let Err(error) = step_up_result {
            let _ = tx.rollback().await;
            return Err(error.into());
        }

        let old_enabled: bool = conn.get(1);
        let old_until: Option<String> = conn.get(2);
        let confirm_id = id.to_owned();
        let is_auto_save = kind == "save_without_asking";
        let cancelled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let mut changes = Vec::new();
                    let mut cancelled = Vec::new();
                    if is_auto_save {
                        let after = sql
                            .query_one(
                                "UPDATE core_agent_connections SET save_without_asking=true,save_without_asking_until=$4,updated_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3 RETURNING save_without_asking_until::text",
                                &[&connection_id, &conn_tenant, &conn_user, &until],
                            )
                            .await?;
                        let new_until: Option<String> = after.get(0);
                        changes.push(change(
                            "agent_connection",
                            connection_id,
                            json!({"save_without_asking":old_enabled,"save_without_asking_until":old_until}),
                            json!({"save_without_asking":true,"save_without_asking_until":new_until,"via":"confirm_link"}),
                        ));
                        cancelled = cancel_pending_kind_in(
                            sql,
                            connection_id,
                            "save_without_asking",
                            Some(&confirm_id),
                        )
                        .await?;
                    }
                    sql.execute(
                        "UPDATE core_agent_confirmations SET status='confirmed',ended_at=now() WHERE id=$1",
                        &[&confirm_id],
                    )
                    .await?;
                    // Every confirmation is evidence on its connection, even one that
                    // only satisfied a step-up check and changed no setting.
                    if !is_auto_save {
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
        tx.commit().await?;
        let _ = self.confirmations.send(id.to_owned());
        self.notify_confirmations(cancelled);
        if is_auto_save {
            self.connections_changed_for(conn_tenant, conn_user);
        }
        // Release this connection before the reload takes its own.
        drop(client);
        self.load_confirmation(scope, id).await
    }

    /// Cancels a pending confirmation from `/ai/confirm/{id}` and wakes waiting AI polls.
    pub async fn cancel_confirmation(
        &self,
        scope: &Scope,
        id: &str,
    ) -> std::result::Result<Confirmation, OAuthError> {
        self_service(scope)?;
        if !valid_confirm_id(id) {
            return Err(OAuthError::NotFound);
        }
        let client = self.db.get().await?;
        let _ = client
            .execute(
                "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND status='pending'",
                &[&id, &scope.tenant(), &scope.user()],
            )
            .await?;
        drop(client);
        let _ = self.confirmations.send(id.to_owned());
        self.load_confirmation(scope, id).await
    }
}
