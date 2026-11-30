//! Short-lived browser 2FA confirmations for an AI connection:
//! - Turning on "Save without asking me" requested by the AI
//! - Any Base Step-up check the AI hits during work
//!
//! No credential enters the URL (`/ai/confirm/{32-char hex}`). Opening or
//! confirming requires the signed-in human owner in the browser while the
//! originating connection's browser-session switch stays live.
use crate::{
    change, self_service, AgentAccess, Connection, OAuthError, STEP_UP_SAVE_WITHOUT_ASKING,
};
use bilibi_database::Error;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::{Duration, SystemTime};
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

impl AgentAccess {
    /// Records a pending "Save without asking me" confirmation inside an open
    /// write transaction (`core.agent.save_without_asking.enable`).
    pub(crate) async fn create_save_without_asking_confirmation_in(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        connection: &Connection,
        until: Option<SystemTime>,
    ) -> std::result::Result<CreatedConfirmation, OAuthError> {
        let agent = scope.agent().ok_or(OAuthError::AccessDenied)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(OAuthError::AccessDenied)?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let row = sql
            .query_one(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,save_without_asking_until,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,'save_without_asking',$8,'code_required',$9,now()+make_interval(secs => $10::double precision)) RETURNING expires_at",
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
        Ok(CreatedConfirmation {
            id,
            expires_at: row.get(0),
        })
    }

    /// Records a pending 2FA confirmation when any AI commit hits
    /// `Error::StepUpRequired`, so the person can type their 2FA code in
    /// Bilibi instead of chat.
    pub async fn create_step_up_confirmation(
        &self,
        scope: &Scope,
        operation: &str,
        reason: &str,
    ) -> std::result::Result<CreatedConfirmation, OAuthError> {
        let agent = scope.agent().ok_or(OAuthError::AccessDenied)?;
        let session = agent
            .browser_session_fingerprint()
            .ok_or(OAuthError::AccessDenied)?;
        if operation.is_empty() || operation.len() > 255 || reason.is_empty() || reason.len() > 100
        {
            return Err(OAuthError::InvalidRequest);
        }
        let client = self.db.get().await?;
        let conn = client
            .query_opt(
                "SELECT tenant_id,user_id FROM core_agent_connections WHERE id=$1 AND revoked_at IS NULL AND enabled_session_id IS NOT NULL",
                &[&agent.connection()],
            )
            .await?
            .ok_or(OAuthError::InvalidGrant)?;
        let (conn_tenant, conn_user): (i64, i64) = (conn.get(0), conn.get(1));
        let id = uuid::Uuid::new_v4().simple().to_string();
        let row = client
            .query_one(
                "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,'step_up',$8,$9,now()+make_interval(secs => $10::double precision)) RETURNING expires_at",
                &[
                    &id,
                    &scope.tenant(),
                    &scope.user(),
                    &agent.connection(),
                    &conn_tenant,
                    &conn_user,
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
                    "SELECT c.kind,c.operation,c.status,c.expires_at<=now() AS expired,c.browser_session_hash=$5 AS same_session,c.save_without_asking_until,c.expires_at,(conn.save_without_asking AND (conn.save_without_asking_until IS NULL OR conn.save_without_asking_until>now())) AS active_auto_save,conn.save_without_asking_until AS live_until FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id WHERE c.id=$1 AND c.tenant_id=$2 AND c.user_id=$3 AND c.connection_id=$4",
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
            if status == "pending" && expired {
                let _ = client
                    .execute(
                        "UPDATE core_agent_confirmations SET status='expired',ended_at=now() WHERE id=$1 AND status='pending' AND expires_at<=now()",
                        &[&id],
                    )
                    .await;
                status = "expired".to_owned();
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
        let first = read().await?;
        if first["status"].as_str() != Some("pending") || wait_seconds == 0 {
            return Ok(first);
        }
        let mut receiver = self.confirmations.subscribe();
        let wait = Duration::from_secs(wait_seconds.min(25));
        let _ = tokio::time::timeout(wait, async {
            loop {
                if receiver.recv().await.ok().as_deref() == Some(id) {
                    break;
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
                "SELECT c.connection_id,c.connection_tenant_id,c.connection_user_id,c.browser_session_hash,c.kind,c.operation,c.reason,c.save_without_asking_until,c.status,c.expires_at,c.expires_at<=now() AS expired,conn.agent_id,conn.revoked_at IS NULL AS live,conn.enabled_session_id FROM core_agent_confirmations c JOIN core_agent_connections conn ON conn.id=c.connection_id WHERE c.id=$1 AND c.tenant_id=$2 AND c.user_id=$3",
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
            save_without_asking_until: until,
            status,
            expires_at,
        })
    }

    /// Confirms a pending `/ai/confirm/{id}` request after verifying a fresh
    /// 2FA code: enables "Save without asking me" when requested, opens the
    /// connection's sliding 2FA window, and wakes `core.agent.confirm.status`.
    pub async fn submit_confirmation(
        &self,
        scope: &Scope,
        id: &str,
        code: &str,
    ) -> std::result::Result<Confirmation, OAuthError> {
        self_service(scope)?;
        let conf = self.load_confirmation(scope, id).await?;
        if !conf.pending() {
            return Ok(conf);
        }
        let presenting = scope.clone().presenting_step_up(code);
        let target = format!("agent_connection:{}", conf.connection_id);
        if conf.kind == "save_without_asking" {
            self.step_up
                .require_code_for_connection(
                    &presenting,
                    conf.connection_id,
                    STEP_UP_SAVE_WITHOUT_ASKING,
                    &target,
                )
                .await?;
        } else {
            self.step_up
                .confirm_for_connection(&presenting, conf.connection_id, &conf.operation, &target)
                .await?;
        }
        let mut client = self.db.get().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut client,
                scope.mutation_context("agent_access.confirmation.confirm"),
            )
            .await?;
        let tenant = scope.tenant();
        let user = scope.user();
        let confirm_id = id.to_owned();
        let sessions = self.sessions.clone();
        let outcome = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_opt(
                            "SELECT c.connection_id,c.connection_tenant_id,c.connection_user_id,c.browser_session_hash,c.kind,c.save_without_asking_until,c.status,c.expires_at<=now() AS expired FROM core_agent_confirmations c WHERE c.id=$1 AND c.tenant_id=$2 AND c.user_id=$3 FOR UPDATE",
                            &[&confirm_id, &tenant, &user],
                        )
                        .await?;
                    let Some(row) = row else {
                        return Err(Error::NotFound);
                    };
                    let status: String = row.get(6);
                    let expired: bool = row.get(7);
                    if status != "pending" || expired {
                        return Err(Error::Conflict);
                    }
                    let connection_id: i64 = row.get(0);
                    let conn_tenant: i64 = row.get(1);
                    let conn_user: i64 = row.get(2);
                    let stored_hash: Vec<u8> = row.get(3);
                    let kind: String = row.get(4);
                    let until: Option<SystemTime> = row.get(5);
                    let conn = sql
                        .query_opt(
                            "SELECT enabled_session_id,save_without_asking,save_without_asking_until::text FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL FOR UPDATE",
                            &[&connection_id, &conn_tenant, &conn_user],
                        )
                        .await?;
                    let Some(conn) = conn else {
                        return Err(Error::Conflict);
                    };
                    let enabled_session: Option<String> = conn.get(0);
                    let live = match enabled_session.as_deref() {
                        Some(session)
                            if crate::secrets::digest(session).as_slice() == stored_hash.as_slice() =>
                        {
                            sessions.is_live(sql, conn_tenant, conn_user, session).await?
                        }
                        _ => false,
                    };
                    if !live {
                        return Err(Error::Conflict);
                    }
                    let mut changes = Vec::new();
                    if kind == "save_without_asking" {
                        let old_enabled: bool = conn.get(1);
                        let old_until: Option<String> = conn.get(2);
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
                    }
                    sql.execute(
                        "UPDATE core_agent_confirmations SET status='confirmed',ended_at=now() WHERE id=$1",
                        &[&confirm_id],
                    )
                    .await?;
                    // Every confirmation is evidence on its connection, even one that
                    // only satisfied a step-up check and changed no setting.
                    if kind != "save_without_asking" {
                        changes.push(change(
                            "agent_connection",
                            connection_id,
                            json!({"confirmation":confirm_id,"status":"pending"}),
                            json!({"confirmation":confirm_id,"status":"confirmed","kind":kind}),
                        ));
                    }
                    Ok(((conn_tenant, conn_user, kind == "save_without_asking"), changes))
                })
            })
            .await;
        match outcome {
            Ok((conn_tenant, conn_user, auto_save_changed)) => {
                tx.commit().await?;
                let _ = self.confirmations.send(id.to_owned());
                if auto_save_changed {
                    self.connections_changed_for(conn_tenant, conn_user);
                }
            }
            Err(Error::Conflict) => tx.rollback().await?,
            Err(Error::NotFound) => {
                tx.rollback().await?;
                return Err(OAuthError::NotFound);
            }
            Err(error) => return Err(error.into()),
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

    /// Ends any pending confirmations on a connection that was switched off,
    /// transferred or revoked.
    pub(crate) async fn cancel_confirmations_for_connection(&self, connection: i64) {
        let Ok(client) = self.db.get().await else {
            return;
        };
        let Ok(rows) = client
            .query(
                "UPDATE core_agent_confirmations SET status='cancelled',ended_at=now() WHERE connection_id=$1 AND status='pending' RETURNING id",
                &[&connection],
            )
            .await
        else {
            return;
        };
        for row in rows {
            let _ = self.confirmations.send(row.get(0));
        }
    }
}
