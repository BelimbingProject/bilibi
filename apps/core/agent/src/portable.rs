//! Portable-identity ownership, browser tenant-switch continuity, and holder
//! session verification for AI Connect (`migrations/017-portable-identity.sql`).
//!
//! A connection approved from a portable staff session carries `identity_id`
//! and follows that person across their live staff memberships while keeping
//! tenant-SSO sessions and `company-provider` grants strictly tenant-bound.
use crate::{
    change, confirmations, own_connection_access, permission_from_code, revoke_rows, self_service,
    AgentAccess, AgentClaims, ConnectionSummary, OAuthError,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_session::{
    AuthenticationAuthority, CredentialRevoker, RevocationAccount, RevocationFuture,
};
use bilibi_tenancy::Scope;
use bilibi_user::{RotatedTenantSession, TenantSessionSwitch, TenantSwitchFuture};
use serde_json::json;
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row, Transaction};

const SUMMARY_SELECT: &str = "SELECT c.id,c.agent_id,COALESCE(c.display_label,c.agent_id),c.seen_agent_ids,c.revoked_at,c.end_reason,c.self_reported_agents,c.observed_clients,c.created_at,c.approved_client,c.enabled_session_id,wt.name,c.permission_level,c.acting_tenant_id,c.acting_user_id,c.acting_company_id,c.tenant_id,c.user_id,c.identity_id FROM core_agent_connections c LEFT JOIN tenants wt ON wt.id=COALESCE(c.acting_tenant_id,c.tenant_id) AND COALESCE(c.acting_tenant_id,c.tenant_id)<>$1";

/// Which AI connections a verified caller may read and control.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ConnectionOwner {
    Portable {
        tenant: i64,
        user: i64,
        identity: i64,
    },
    TenantBound {
        tenant: i64,
        user: i64,
    },
}

impl ConnectionOwner {
    pub(crate) fn tenant(self) -> i64 {
        match self {
            Self::Portable { tenant, .. } | Self::TenantBound { tenant, .. } => tenant,
        }
    }

    pub(crate) fn user(self) -> i64 {
        match self {
            Self::Portable { user, .. } | Self::TenantBound { user, .. } => user,
        }
    }

    pub(crate) fn portable_identity(self) -> Option<i64> {
        match self {
            Self::Portable { identity, .. } => Some(identity),
            Self::TenantBound { .. } => None,
        }
    }

    pub(crate) fn owns_connection(
        self,
        conn_tenant: i64,
        conn_user: i64,
        conn_identity: Option<i64>,
    ) -> bool {
        match self {
            Self::Portable {
                tenant,
                user,
                identity,
            } => {
                conn_identity == Some(identity)
                    || (conn_identity.is_none() && (conn_tenant, conn_user) == (tenant, user))
            }
            Self::TenantBound { tenant, user } => {
                conn_identity.is_none() && (conn_tenant, conn_user) == (tenant, user)
            }
        }
    }

    pub(crate) fn owns_confirmation(
        self,
        conf_tenant: i64,
        conf_user: i64,
        conn_identity: Option<i64>,
    ) -> bool {
        match self {
            Self::Portable {
                tenant,
                user,
                identity,
            } => {
                conn_identity == Some(identity)
                    || (conn_identity.is_none() && (conf_tenant, conf_user) == (tenant, user))
            }
            Self::TenantBound { tenant, user } => {
                conn_identity.is_none() && (conf_tenant, conf_user) == (tenant, user)
            }
        }
    }
}

impl AgentAccess {
    /// Resolves whether `scope` manages portable connections across the
    /// person's `identity_id` or only tenant-bound connections in `scope`.
    pub(crate) async fn viewer_connections_owner(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> std::result::Result<ConnectionOwner, OAuthError> {
        own_connection_access(scope)?;
        if let Some(agent) = scope.agent() {
            let row = client
                .query_opt(
                    "SELECT tenant_id,user_id,identity_id,enabled_session_id FROM core_agent_connections WHERE id=$1 AND revoked_at IS NULL",
                    &[&agent.connection()],
                )
                .await?
                .ok_or(OAuthError::AccessDenied)?;
            let conn_tenant: i64 = row.get(0);
            let conn_user: i64 = row.get(1);
            let conn_identity: Option<i64> = row.get(2);
            let enabled_session: Option<String> = row.get(3);
            if let (Some(identity), Some(session)) = (conn_identity, enabled_session.as_deref()) {
                if self
                    .holder_authority(client, conn_tenant, conn_user, Some(identity), session)
                    .await?
                    .is_some_and(|(_, authority)| authority.is_portable())
                {
                    return Ok(ConnectionOwner::Portable {
                        tenant: scope.tenant(),
                        user: scope.user(),
                        identity,
                    });
                }
            }
            return Ok(ConnectionOwner::TenantBound {
                tenant: scope.tenant(),
                user: scope.user(),
            });
        }
        if let Some((_, authority)) = self.sessions.scope_authority(client, scope).await? {
            if authority.is_portable() {
                if let Some(identity) = self
                    .users
                    .portable_identity_of(client, scope.tenant(), scope.user())
                    .await?
                {
                    return Ok(ConnectionOwner::Portable {
                        tenant: scope.tenant(),
                        user: scope.user(),
                        identity,
                    });
                }
            }
        }
        Ok(ConnectionOwner::TenantBound {
            tenant: scope.tenant(),
            user: scope.user(),
        })
    }

    /// Verifies that `session` is live and authorized to hold the switch of a
    /// connection owned by `(conn_tenant, conn_user, conn_identity)`, without
    /// renewing browser idle activity.
    pub(crate) async fn holder_authority(
        &self,
        client: &(impl GenericClient + Sync),
        conn_tenant: i64,
        conn_user: i64,
        conn_identity: Option<i64>,
        session: &str,
    ) -> Result<Option<(Scope, AuthenticationAuthority)>> {
        let Some((holder, authority)) = self.sessions.live_session(client, session).await? else {
            return Ok(None);
        };
        if (holder.tenant(), holder.user()) == (conn_tenant, conn_user) {
            return Ok(Some((holder, authority)));
        }
        let Some(identity) = conn_identity else {
            return Ok(None);
        };
        if !authority.is_portable() {
            return Ok(None);
        }
        if self
            .users
            .holds_portable_identity(client, holder.tenant(), holder.user(), identity)
            .await?
        {
            return Ok(Some((holder, authority)));
        }
        Ok(None)
    }

    pub(crate) async fn holder_live(
        &self,
        client: &(impl GenericClient + Sync),
        conn_tenant: i64,
        conn_user: i64,
        conn_identity: Option<i64>,
        session: &str,
    ) -> Result<bool> {
        Ok(self
            .holder_authority(client, conn_tenant, conn_user, conn_identity, session)
            .await?
            .is_some())
    }

    /// Host-edge check for whether `claims` currently holds a live browser
    /// session switch, across portable memberships when `claims.identity` is set.
    pub async fn session_switch_on(&self, db: &Db, claims: &AgentClaims) -> Result<bool> {
        let Some(session) = claims.enabled_session.as_deref() else {
            return Ok(false);
        };
        let client = db.get().await?;
        self.holder_live(
            &**client,
            claims.tenant,
            claims.user,
            claims.identity,
            session,
        )
        .await
    }

    pub(crate) async fn connection_owner_recipients(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        identity: Option<i64>,
    ) -> Result<Vec<(i64, i64)>> {
        let mut recipients = vec![(tenant, user)];
        if let Some(identity) = identity {
            for member in self.users.identity_memberships(client, identity).await? {
                if !recipients.contains(&member) {
                    recipients.push(member);
                }
            }
        }
        Ok(recipients)
    }

    pub(crate) fn notify_recipients(&self, recipients: impl IntoIterator<Item = (i64, i64)>) {
        for (tenant, user) in recipients {
            self.connections_changed_for(tenant, user);
        }
    }

    /// The person's own connections, live first and newest first within each group.
    pub async fn list_connections(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> std::result::Result<Vec<ConnectionSummary>, OAuthError> {
        self_service(scope)?;
        let client = db.get().await?;
        self.list_connections_on(&**client, scope).await
    }

    pub(crate) async fn list_connections_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> std::result::Result<Vec<ConnectionSummary>, OAuthError> {
        let owner = self.viewer_connections_owner(client, scope).await?;
        let query = format!(
            "{SUMMARY_SELECT} WHERE (($4::bigint IS NOT NULL AND c.identity_id=$4) OR (c.identity_id IS NULL AND c.tenant_id=$2 AND c.user_id=$3)) ORDER BY (c.revoked_at IS NULL) DESC,c.id DESC"
        );
        let rows = client
            .query(
                &query,
                &[
                    &scope.tenant(),
                    &owner.tenant(),
                    &owner.user(),
                    &owner.portable_identity(),
                ],
            )
            .await?;
        let mut summaries = Vec::with_capacity(rows.len());
        for row in &rows {
            summaries.push(self.summarize_connection_row(client, scope, row).await?);
        }
        Ok(summaries)
    }

    pub(crate) async fn live_connection_summary_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> std::result::Result<ConnectionSummary, OAuthError> {
        let owner = self.viewer_connections_owner(client, scope).await?;
        let query = format!(
            "{SUMMARY_SELECT} WHERE c.id=$5 AND (($4::bigint IS NOT NULL AND c.identity_id=$4) OR (c.identity_id IS NULL AND c.tenant_id=$2 AND c.user_id=$3)) AND c.revoked_at IS NULL"
        );
        let row = client
            .query_opt(
                &query,
                &[
                    &scope.tenant(),
                    &owner.tenant(),
                    &owner.user(),
                    &owner.portable_identity(),
                    &id,
                ],
            )
            .await?
            .ok_or(OAuthError::NotFound)?;
        self.summarize_connection_row(client, scope, &row).await
    }

    async fn summarize_connection_row(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        row: &Row,
    ) -> std::result::Result<ConnectionSummary, OAuthError> {
        let revoked_at: Option<SystemTime> = row.get(4);
        let session: Option<String> = revoked_at.is_none().then(|| row.get(10)).flatten();
        let conn_tenant: i64 = row.get(16);
        let conn_user: i64 = row.get(17);
        let conn_identity: Option<i64> = row.get(18);
        let enabled = match session.as_deref() {
            Some(s) => self
                .holder_authority(client, conn_tenant, conn_user, conn_identity, s)
                .await?
                .is_some(),
            None => false,
        };
        let permission_code: String = row.get(12);
        let stored_permission = permission_from_code(&permission_code)?;
        let working_target = crate::working::WorkingTarget {
            connection_id: row.get(0),
            tenant: conn_tenant,
            user: conn_user,
            enabled_session: session.as_deref(),
            acting: row
                .get::<_, Option<i64>>(13)
                .zip(row.get::<_, Option<i64>>(14)),
            acting_company: row.get(15),
            identity: conn_identity,
        };
        let working_scope = match self.working_scope_for(client, &working_target).await {
            Ok(target) => Some(target),
            Err(OAuthError::TenantUnavailable | OAuthError::InvalidGrant) => None,
            Err(error) => return Err(error),
        };
        let working_available = working_scope.is_some();
        let permission_cap = match working_scope.as_ref() {
            Some(cap_scope) => {
                crate::role_caps::effective_cap(client, &self.settings, cap_scope).await?
            }
            None => bilibi_tenancy::AgentPermission::Full,
        };
        let permission = stored_permission.min(permission_cap);
        Ok(ConnectionSummary {
            id: row.get(0),
            agent_id: row.get(1),
            label: row.get(2),
            seen_agent_ids: serde_json::from_value(row.get(3)).unwrap_or_default(),
            revoked_at,
            end_reason: row.get(5),
            self_reported_agents: serde_json::from_value(row.get(6)).unwrap_or_default(),
            observed_clients: serde_json::from_value(row.get(7)).unwrap_or_default(),
            created_at: row.get(8),
            approved_client: bilibi_session::client_name(Some(&row.get::<_, String>(9))),
            enabled,
            permission,
            stored_permission,
            permission_cap,
            working_available,
            working_in: row.get(11),
        })
    }

    /// Turn one owned connection on for this exact browser session, or off
    /// regardless of which session currently holds it. Enabling a portable
    /// connection in another tenant sets its working membership there and
    /// resets permissions to Ask before saving when the working tenant changed.
    pub async fn set_enabled(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        enabled: bool,
    ) -> std::result::Result<(), OAuthError> {
        self_service(scope)?;
        let client = db.get_mut().await?;
        let owner = self.viewer_connections_owner(&**client, scope).await?;
        let session = if enabled {
            Some(self.sessions.client(&**client, scope).await?.id)
        } else {
            None
        };
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("agent_access.connection.switch"),
            )
            .await?;
        let (scope_tenant, scope_user) = (scope.tenant(), scope.user());
        let (owner_tenant, owner_user, owner_identity) =
            (owner.tenant(), owner.user(), owner.portable_identity());
        let updated_session = session.clone();
        let (previous_session, conn_tenant, conn_user, conn_identity, cancelled) = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_opt(
                            "SELECT tenant_id,user_id,identity_id,enabled_session_id,permission_level,acting_tenant_id,acting_user_id FROM core_agent_connections WHERE id=$1 AND (($4::bigint IS NOT NULL AND identity_id=$4) OR (identity_id IS NULL AND tenant_id=$2 AND user_id=$3)) AND revoked_at IS NULL FOR UPDATE",
                            &[&id, &owner_tenant, &owner_user, &owner_identity],
                        )
                        .await?
                        .ok_or(Error::NotFound)?;
                    let conn_tenant: i64 = row.get(0);
                    let conn_user: i64 = row.get(1);
                    let conn_identity: Option<i64> = row.get(2);
                    let previous: Option<String> = row.get(3);
                    let old_permission: String = row.get(4);
                    let acting_tenant: Option<i64> = row.get(5);
                    let old_working = acting_tenant.unwrap_or(conn_tenant);
                    let move_working = enabled && conn_identity.is_some();
                    let tenant_changed = move_working && old_working != scope_tenant;
                    let new_permission = if tenant_changed {
                        "review".to_owned()
                    } else {
                        old_permission.clone()
                    };
                    if tenant_changed {
                        let (next_acting_t, next_acting_u) = if conn_tenant == scope_tenant {
                            (None, None)
                        } else {
                            (Some(scope_tenant), Some(scope_user))
                        };
                        sql.execute(
                            "UPDATE core_agent_connections SET enabled_session_id=$2,previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$3,acting_user_id=$4,acting_company_id=NULL,permission_level='review',switched_at=clock_timestamp(),updated_at=now() WHERE id=$1",
                            &[&id, &updated_session, &next_acting_t, &next_acting_u],
                        )
                        .await?;
                    } else if move_working {
                        let (next_acting_t, next_acting_u) = if conn_tenant == scope_tenant {
                            (None, None)
                        } else {
                            (Some(scope_tenant), Some(scope_user))
                        };
                        sql.execute(
                            "UPDATE core_agent_connections SET enabled_session_id=$2,acting_tenant_id=$3,acting_user_id=$4,updated_at=now() WHERE id=$1",
                            &[&id, &updated_session, &next_acting_t, &next_acting_u],
                        )
                        .await?;
                    } else {
                        sql.execute(
                            "UPDATE core_agent_connections SET enabled_session_id=$2,updated_at=now() WHERE id=$1",
                            &[&id, &updated_session],
                        )
                        .await?;
                    }
                    let was_enabled = previous.is_some();
                    let is_enabled = updated_session.is_some();
                    let cancelled = if previous != updated_session || tenant_changed {
                        confirmations::cancel_pending_in(sql, &[id]).await?
                    } else {
                        Vec::new()
                    };
                    Ok((
                        (previous, conn_tenant, conn_user, conn_identity, cancelled),
                        vec![change(
                            "agent_connection",
                            id,
                            json!({"enabled":was_enabled,"permission":old_permission}),
                            json!({"enabled":is_enabled,"session_bound":is_enabled,"permission":new_permission}),
                        )],
                    ))
                })
            })
            .await?;
        let recipients = self
            .connection_owner_recipients(tx.sql(), conn_tenant, conn_user, conn_identity)
            .await?;
        tx.commit().await?;
        self.notify_confirmations(cancelled);
        if let Some(previous_session) =
            previous_session.filter(|previous| session.as_deref() != Some(previous))
        {
            let _ = self
                .reviews
                .cancel_connection_session(
                    db,
                    id,
                    &previous_session,
                    None,
                    "The AI connection switch changed.",
                )
                .await;
        }
        self.notify_recipients(recipients);
        Ok(())
    }
}

impl TenantSessionSwitch for AgentAccess {
    fn rotate<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        rotated: RotatedTenantSession<'a>,
    ) -> TenantSwitchFuture<'a> {
        Box::pin(async move {
            self.ensure_session_bridge();
            let identity = rotated.identity;
            let old_session = rotated.old_session_id.to_owned();
            let new_session = rotated.new_session_id.to_owned();
            let from_tenant = rotated.from_tenant;
            let from_user = rotated.from_user;
            let target_tenant = rotated.target_tenant;
            let target_user = rotated.target_user;
            let held = tx
                .sql()
                .query(
                    "SELECT id FROM core_agent_connections WHERE ((identity_id IS NULL AND tenant_id=$1 AND user_id=$2) OR identity_id=$3) AND enabled_session_id=$4 AND revoked_at IS NULL ORDER BY id FOR UPDATE",
                    &[&from_tenant, &from_user, &identity, &old_session],
                )
                .await?;
            if held.is_empty() {
                return Ok(());
            }
            let cancelled = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let detached = sql
                            .query(
                                "UPDATE core_agent_connections SET enabled_session_id=NULL,updated_at=now() WHERE identity_id IS NULL AND tenant_id=$1 AND user_id=$2 AND enabled_session_id=$3 AND revoked_at IS NULL RETURNING id,permission_level",
                                &[&from_tenant, &from_user, &old_session],
                            )
                            .await?;
                        let mut affected_ids: Vec<i64> =
                            detached.iter().map(|row| row.get(0)).collect();
                        let mut changes: Vec<Change> = detached
                            .iter()
                            .map(|row| {
                                let perm: String = row.get(1);
                                change(
                                    "agent_connection",
                                    row.get(0),
                                    json!({"enabled": true, "permission": perm}),
                                    json!({"enabled": false, "session_bound": false, "permission": perm}),
                                )
                            })
                            .collect();
                        let portable_rows = sql
                            .query(
                                "SELECT id,tenant_id,acting_tenant_id,permission_level FROM core_agent_connections WHERE identity_id=$1 AND enabled_session_id=$2 AND revoked_at IS NULL ORDER BY id FOR UPDATE",
                                &[&identity, &old_session],
                            )
                            .await?;
                        for row in &portable_rows {
                            let id: i64 = row.get(0);
                            let conn_tenant: i64 = row.get(1);
                            let acting_tenant: Option<i64> = row.get(2);
                            let old_permission: String = row.get(3);
                            let old_working = acting_tenant.unwrap_or(conn_tenant);
                            let (next_acting_t, next_acting_u) = if conn_tenant == target_tenant {
                                (None, None)
                            } else {
                                (Some(target_tenant), Some(target_user))
                            };
                            let new_permission = if old_working == target_tenant {
                                old_permission.clone()
                            } else {
                                "review".to_owned()
                            };
                            if old_working != target_tenant {
                                sql.execute(
                                    "UPDATE core_agent_connections SET enabled_session_id=$2,previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$3,acting_user_id=$4,acting_company_id=NULL,permission_level='review',switched_at=clock_timestamp(),updated_at=now() WHERE id=$1",
                                    &[&id, &new_session, &next_acting_t, &next_acting_u],
                                )
                                .await?;
                            } else {
                                sql.execute(
                                    "UPDATE core_agent_connections SET enabled_session_id=$2,acting_tenant_id=$3,acting_user_id=$4,updated_at=now() WHERE id=$1",
                                    &[&id, &new_session, &next_acting_t, &next_acting_u],
                                )
                                .await?;
                            }
                            affected_ids.push(id);
                            let mut old = json!({"working_tenant_id": old_working});
                            let mut new = json!({"working_tenant_id": target_tenant, "session_rotated": true});
                            if old_permission != new_permission {
                                old["permission"] = json!(old_permission);
                                new["permission"] = json!(new_permission);
                            }
                            changes.push(change("agent_connection", id, old, new));
                        }
                        let cancelled =
                            confirmations::cancel_pending_in(sql, &affected_ids).await?;
                        Ok((cancelled, changes))
                    })
                })
                .await?;
            let mut recipients = self.users.identity_memberships(tx.sql(), identity).await?;
            for member in [(from_tenant, from_user), (target_tenant, target_user)] {
                if !recipients.contains(&member) {
                    recipients.push(member);
                }
            }
            let confirmations = self.confirmations.clone();
            let connections = self.connections.clone();
            tx.after_commit(move || {
                for id in cancelled {
                    let _ = confirmations.send(id);
                }
                for (tenant, user) in recipients {
                    let _ = connections.send(bilibi_ui::page::Change {
                        tenant,
                        user: Some(user),
                    });
                }
            });
            Ok(())
        })
    }
}

impl CredentialRevoker for AgentAccess {
    fn revoke<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        account: RevocationAccount,
    ) -> RevocationFuture<'a> {
        Box::pin(async move {
            let mut changes = Vec::new();
            if !account.sign_in_wide() {
                let portable = sql
                    .query(
                        "SELECT id,identity_id,acting_tenant_id,acting_user_id,previous_tenant_id,previous_user_id,previous_company_id FROM core_agent_connections WHERE tenant_id=$1 AND user_id=$2 AND identity_id IS NOT NULL AND revoked_at IS NULL ORDER BY id FOR UPDATE",
                        &[&account.tenant(), &account.user()],
                    )
                    .await?;
                for row in portable {
                    let id: i64 = row.get(0);
                    let identity: i64 = row.get(1);
                    let Some((next_tenant, next_user, next_person)) = self
                        .users
                        .fallback_portable_membership(
                            sql,
                            identity,
                            account.tenant(),
                            account.user(),
                        )
                        .await?
                    else {
                        continue;
                    };
                    let old_working_t = row
                        .get::<_, Option<i64>>(2)
                        .unwrap_or_else(|| account.tenant());
                    let old_working_u = row
                        .get::<_, Option<i64>>(3)
                        .unwrap_or_else(|| account.user());
                    let (acting_t, acting_u) = if old_working_t == next_tenant {
                        (None, None)
                    } else {
                        (Some(old_working_t), Some(old_working_u))
                    };
                    let prev_t: Option<i64> = row.get(4);
                    let (prev_t, prev_u, prev_c): (Option<i64>, Option<i64>, Option<i64>) =
                        if prev_t == Some(next_tenant) {
                            (None, None, None)
                        } else {
                            (prev_t, row.get(5), row.get(6))
                        };
                    sql.execute(
                        "UPDATE core_agent_connections SET tenant_id=$2,user_id=$3,person_id=$4,organisation_id=NULL,acting_tenant_id=$5,acting_user_id=$6,previous_tenant_id=$7,previous_user_id=$8,previous_company_id=$9,updated_at=now() WHERE id=$1",
                        &[
                            &id,
                            &next_tenant,
                            &next_user,
                            &next_person,
                            &acting_t,
                            &acting_u,
                            &prev_t,
                            &prev_u,
                            &prev_c,
                        ],
                    )
                    .await?;
                    changes.push(change(
                        "agent_connection",
                        id,
                        json!({"rehomed": false}),
                        json!({"rehomed": true}),
                    ));
                }
            }
            let (revoked, _) = revoke_rows(
                sql,
                account.tenant(),
                account.user(),
                None,
                match account.reason() {
                    bilibi_session::CredentialRevocationReason::PasswordChanged => {
                        "password_changed"
                    }
                    bilibi_session::CredentialRevocationReason::PasswordReset => "password_reset",
                    bilibi_session::CredentialRevocationReason::SignedOut => "signed_out",
                    bilibi_session::CredentialRevocationReason::AdminAction => "admin_action",
                    bilibi_session::CredentialRevocationReason::AccountChanged => "account_change",
                },
            )
            .await?;
            changes.extend(revoked);
            Ok(changes)
        })
    }
}
