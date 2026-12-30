//! Portable-identity ownership, browser tenant-switch continuity, and holder
//! session verification for AI Connect (`migrations/017-portable-identity.sql`).
//!
//! A connection approved from a portable staff session carries `identity_id`
//! and follows that person across their live staff memberships while keeping
//! tenant-SSO sessions and `company-provider` grants strictly tenant-bound.
use crate::{
    change, confirmations, follow_person, own_connection_access, permission_from_code, revoke_rows,
    self_service, AgentAccess, AgentClaims, ConnectionSummary, OAuthError, Revoked,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_session::{
    AuthenticationAuthority, CredentialRevoker, RevocationAccount, RevocationFuture,
};
use bilibi_tenancy::{AccessQuestion, Scope};
use bilibi_user::{RotatedTenantSession, TenantSessionSwitch, TenantSwitchFuture};
use serde_json::json;
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row, Transaction};

const SUMMARY_SELECT: &str = "SELECT c.id,c.agent_id,COALESCE(c.display_label,c.agent_id),c.seen_agent_ids,c.revoked_at,c.end_reason,c.self_reported_agents,c.observed_clients,c.created_at,c.approved_client,c.enabled_session_id,wt.name,c.permission_level,c.acting_tenant_id,c.acting_user_id,c.acting_company_id,c.tenant_id,c.user_id,c.identity_id,COALESCE(c.handle,''),lr.reason,lr.occurred_at,lr.tenant_id,c.chat_push_url,c.chat_push_secret IS NOT NULL,c.chat_app_url,c.chat_push_last_status,c.chat_push_last_error,c.chat_push_last_at FROM core_agent_connections c LEFT JOIN tenants wt ON wt.id=COALESCE(c.acting_tenant_id,c.tenant_id) AND COALESCE(c.acting_tenant_id,c.tenant_id)<>$1 LEFT JOIN core_agent_connection_refusals lr ON lr.connection_id=c.id";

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

/// The portable identity behind the person's browser session, if it signed in
/// with one. The scope does not tell two sessions of one person apart by their
/// CSRF value, which is how the session is found.
#[derive(Eq, Hash, PartialEq)]
struct BrowserOwner {
    csrf: String,
}
impl AccessQuestion for BrowserOwner {
    type Answer = Option<i64>;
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
}

/// Authority resolved for an enabled AI connection. A tenant-bound grant
/// (`identity_id IS NULL` or approved under a tenant-SSO session) stays
/// restricted to its own tenant even after the approving browser session ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HolderAuthority {
    Portable,
    TenantBound(i64),
}

impl HolderAuthority {
    pub(crate) fn from_session(authority: AuthenticationAuthority) -> Self {
        match authority {
            AuthenticationAuthority::Portable => Self::Portable,
            AuthenticationAuthority::TenantSso { tenant, .. } => Self::TenantBound(tenant),
        }
    }

    pub(crate) fn is_portable(self) -> bool {
        matches!(self, Self::Portable)
    }

    pub(crate) fn admits_tenant(self, tenant: i64) -> bool {
        match self {
            Self::Portable => true,
            Self::TenantBound(bound) => bound == tenant,
        }
    }
}

/// Resolves the authority of an enabled connection independently of whether
/// the approving browser session is still alive (ADR 43). When the approving
/// browser session is still live, its authority is respected (preserving
/// tenant-SSO bounds); once the browser session expires or ends, a portable
/// connection keeps portable authority only while its owner still holds that
/// portable identity, and a tenant-bound connection stays strictly bound to
/// `conn_tenant` (never upgraded to portable).
pub(crate) async fn holder_authority(
    sessions: &bilibi_session::Sessions,
    users: &bilibi_user::UserService,
    client: &(impl GenericClient + Sync),
    conn_tenant: i64,
    conn_user: i64,
    conn_identity: Option<i64>,
    session: &str,
) -> Result<Option<HolderAuthority>> {
    if session.is_empty() {
        return Ok(None);
    }
    if let Some((holder, authority)) = sessions.live_session(client, session).await? {
        if (holder.tenant(), holder.user()) == (conn_tenant, conn_user) {
            if conn_identity.is_none() {
                return Ok(Some(HolderAuthority::TenantBound(conn_tenant)));
            }
            return Ok(Some(HolderAuthority::from_session(authority)));
        }
        if let Some(identity) = conn_identity {
            if authority.is_portable()
                && users
                    .holds_portable_identity(client, holder.tenant(), holder.user(), identity)
                    .await?
            {
                return Ok(Some(HolderAuthority::Portable));
            }
        }
    }
    if let Some(identity) = conn_identity {
        if users
            .holds_portable_identity(client, conn_tenant, conn_user, identity)
            .await?
        {
            return Ok(Some(HolderAuthority::Portable));
        }
        return Ok(None);
    }
    Ok(Some(HolderAuthority::TenantBound(conn_tenant)))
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
                if holder_authority(
                    &self.sessions,
                    &self.users,
                    client,
                    conn_tenant,
                    conn_user,
                    Some(identity),
                    session,
                )
                .await?
                .is_some_and(|authority| authority.is_portable())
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
        // The menu, the page and its panels each ask, so a page load asks once.
        let question = BrowserOwner {
            csrf: scope.csrf.clone(),
        };
        let portable = async {
            let authority = self.sessions.scope_authority(client, scope).await?;
            if !authority.is_some_and(|(_, authority)| authority.is_portable()) {
                return Ok(None);
            }
            self.users
                .portable_identity_of(client, scope.tenant(), scope.user())
                .await
        };
        let (tenant, user) = (scope.tenant(), scope.user());
        Ok(match scope.remembered(question, portable).await? {
            Some(identity) => ConnectionOwner::Portable {
                tenant,
                user,
                identity,
            },
            None => ConnectionOwner::TenantBound { tenant, user },
        })
    }

    pub(crate) async fn holder_live(
        &self,
        client: &(impl GenericClient + Sync),
        conn_tenant: i64,
        conn_user: i64,
        conn_identity: Option<i64>,
        session: &str,
    ) -> Result<bool> {
        Ok(holder_authority(
            &self.sessions,
            &self.users,
            client,
            conn_tenant,
            conn_user,
            conn_identity,
            session,
        )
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
            summaries.push(self.summarize_connection_row(client, row).await?);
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
        self.summarize_connection_row(client, &row).await
    }

    async fn summarize_connection_row(
        &self,
        client: &(impl GenericClient + Sync),
        row: &Row,
    ) -> std::result::Result<ConnectionSummary, OAuthError> {
        let revoked_at: Option<SystemTime> = row.get(4);
        let session: Option<String> = revoked_at.is_none().then(|| row.get(10)).flatten();
        let conn_tenant: i64 = row.get(16);
        let conn_user: i64 = row.get(17);
        let conn_identity: Option<i64> = row.get(18);
        let enabled = match session.as_deref() {
            Some(s) => holder_authority(
                &self.sessions,
                &self.users,
                client,
                conn_tenant,
                conn_user,
                conn_identity,
                s,
            )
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
        let working_tenant = working_scope.as_ref().map_or(
            working_target.acting.map_or(conn_tenant, |(t, _)| t),
            Scope::tenant,
        );
        let working_tenant_ai_enabled =
            crate::tenant_switch::is_enabled(client, &self.settings, working_tenant).await?;
        let permission_cap = match working_scope.as_ref() {
            Some(cap_scope) => {
                crate::role_caps::effective_cap(client, &self.settings, cap_scope).await?
            }
            None => bilibi_tenancy::AgentPermission::Full,
        };
        let permission = stored_permission.min(permission_cap);
        let label: String = row.get(2);
        let handle: String = row.get(19);
        let raw_push_url: Option<String> = row.get(23);
        let has_push_secret: bool = row.get(24);
        let chat_push_configured = raw_push_url.is_some() && has_push_secret;
        let chat_push_url = raw_push_url
            .as_deref()
            .map(crate::chat_push::sanitize_push_url_display);
        Ok(ConnectionSummary {
            id: row.get(0),
            agent_id: row.get(1),
            label,
            handle,
            seen_agent_ids: serde_json::from_value(row.get(3)).unwrap_or_default(),
            revoked_at,
            end_reason: row.get(5),
            last_refusal: row
                .get::<_, Option<String>>(20)
                .zip(row.get::<_, Option<SystemTime>>(21))
                .map(|(code, occurred_at)| crate::ConnectionRefusal {
                    code,
                    occurred_at,
                    tenant: row.get(22),
                }),
            self_reported_agents: serde_json::from_value(row.get(6)).unwrap_or_default(),
            observed_clients: serde_json::from_value(row.get(7)).unwrap_or_default(),
            created_at: row.get(8),
            approved_client: bilibi_session::client_name(Some(&row.get::<_, String>(9))),
            enabled,
            permission,
            stored_permission,
            permission_cap,
            working_available,
            working_tenant_ai_enabled,
            working_in: row.get(11),
            chat_push_configured,
            chat_push_url,
            chat_app_url: row.get(25),
            chat_push_last_status: row.get(26),
            chat_push_last_error: row.get(27),
            chat_push_last_at: row.get(28),
        })
    }

    /// Turn one owned connection on for this exact browser session, or off
    /// regardless of which session currently holds it. Enabling a portable
    /// connection in another tenant sets its working membership there and
    /// keeps the stored permission when the working tenant changes.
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
        let settings = self.settings.clone();
        let queue = self.queue.clone();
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
                    let permission: String = row.get(4);
                    let acting_tenant: Option<i64> = row.get(5);
                    let old_working = acting_tenant.unwrap_or(conn_tenant);
                    let move_working = enabled && conn_identity.is_some();
                    let tenant_changed = move_working && old_working != scope_tenant;
                    if tenant_changed {
                        let (next_acting_t, next_acting_u) = if conn_tenant == scope_tenant {
                            (None, None)
                        } else {
                            (Some(scope_tenant), Some(scope_user))
                        };
                        sql.execute(
                            "UPDATE core_agent_connections SET enabled_session_id=$2,previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$3,acting_user_id=$4,acting_company_id=NULL,switched_at=clock_timestamp(),updated_at=now() WHERE id=$1",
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
                    let mut changes = vec![change(
                        "agent_connection",
                        id,
                        json!({"enabled":was_enabled,"permission":permission}),
                        json!({"enabled":is_enabled,"session_bound":is_enabled,"permission":permission}),
                    )];
                    if !is_enabled {
                        let (_, chat_changes) = crate::chat_shutoff::fail_queued_for_connections_in(
                            sql,
                            &[id],
                            None,
                            crate::chat::REASON_SWITCHED_OFF,
                        )
                        .await?;
                        changes.extend(chat_changes);
                        let (_, job_changes) = queue
                            .hold_ai_for_connections_in(
                                sql,
                                &[id],
                                bilibi_queue::AiConnectionEnd::SwitchedOff,
                            )
                            .await?;
                        changes.extend(job_changes);
                    } else {
                        queue.clear_ai_hold_for_connections_in(sql, &[id]).await?;
                        if tenant_changed {
                            let (_, chat_changes) =
                                crate::chat_shutoff::fail_queued_for_connections_in(
                                    sql,
                                    &[id],
                                    Some(old_working),
                                    crate::chat::REASON_TENANT_MOVED,
                                )
                                .await?;
                            changes.extend(chat_changes);
                        }
                        let tenant_filter = conn_identity.is_none().then_some(conn_tenant);
                        changes.extend(
                            crate::standing::resume_for_connection_in(
                                sql,
                                &settings,
                                id,
                                tenant_filter,
                            )
                            .await?,
                        );
                    }
                    Ok((
                        (previous, conn_tenant, conn_user, conn_identity, cancelled),
                        changes,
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

    /// Brings one of the viewer's own switched-on portable connections into
    /// `scope.tenant()` inside the caller's chat send transaction, so a
    /// message sent from AI Chat reaches the bot in the tenant the person is
    /// working in, with no manual switch. The viewer's browser session in
    /// this tenant becomes the connection's holder, the stored permission is
    /// kept (the role cap here applies on the next request), pending
    /// confirmations are cancelled, and messages still waiting in the old
    /// tenant end as moved. Returns `None`, changing nothing, when it already
    /// works here, and `Error::NotFound` when it is no longer a live,
    /// switched-on connection of `identity` (only a portable connection of the
    /// same identity can move: every request re-proves that membership).
    pub(crate) async fn move_here_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        identity: i64,
        id: i64,
        session: &str,
    ) -> Result<Option<TenantMove>> {
        let (scope_tenant, scope_user) = (scope.tenant(), scope.user());
        // `mutate` refuses a write that reports no change, so the move is
        // decided on the locked row first.
        let row = tx
            .sql()
            .query_opt(
                "SELECT tenant_id,user_id,enabled_session_id,permission_level,acting_tenant_id,acting_user_id FROM core_agent_connections WHERE id=$1 AND identity_id=$2 AND revoked_at IS NULL AND enabled_session_id IS NOT NULL FOR UPDATE",
                &[&id, &identity],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let conn_tenant: i64 = row.get(0);
        let conn_user: i64 = row.get(1);
        let previous_session: String = row.get(2);
        let permission: String = row.get(3);
        let old_working = row.get::<_, Option<i64>>(4).unwrap_or(conn_tenant);
        let old_user = row.get::<_, Option<i64>>(5).unwrap_or(conn_user);
        if old_working == scope_tenant && old_user == scope_user {
            return Ok(None);
        }
        let (next_acting_t, next_acting_u) = if conn_tenant == scope_tenant {
            (None, None)
        } else {
            (Some(scope_tenant), Some(scope_user))
        };
        let holder = session.to_owned();
        let cancelled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_agent_connections SET enabled_session_id=$2,previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$3,acting_user_id=$4,acting_company_id=NULL,switched_at=clock_timestamp(),updated_at=now() WHERE id=$1",
                        &[&id, &holder, &next_acting_t, &next_acting_u],
                    )
                    .await?;
                    let cancelled = confirmations::cancel_pending_in(sql, &[id]).await?;
                    let mut changes = vec![change(
                        "agent_connection",
                        id,
                        json!({"working_tenant_id": old_working, "permission": permission}),
                        json!({"working_tenant_id": scope_tenant, "permission": permission, "moved_by": "chat_message"}),
                    )];
                    let (_, chat_changes) = crate::chat_shutoff::fail_queued_for_connections_in(
                        sql,
                        &[id],
                        Some(old_working),
                        crate::chat::REASON_TENANT_MOVED,
                    )
                    .await?;
                    changes.extend(chat_changes);
                    Ok((cancelled, changes))
                })
            })
            .await?;
        let recipients = self
            .connection_owner_recipients(tx.sql(), conn_tenant, conn_user, Some(identity))
            .await?;
        Ok(Some(TenantMove {
            id,
            previous_session: (previous_session != session).then_some(previous_session),
            cancelled,
            recipients,
        }))
    }

    /// Announces a committed [`TenantMove`]: cancelled confirmations, reviews
    /// held by the previous browser session, and the owner's open pages.
    pub(crate) async fn finish_move(&self, db: &Db, moved: TenantMove) {
        self.notify_confirmations(moved.cancelled);
        if let Some(previous_session) = moved.previous_session {
            let _ = self
                .reviews
                .cancel_connection_session(
                    db,
                    moved.id,
                    &previous_session,
                    None,
                    "The AI connection moved to another tenant.",
                )
                .await;
        }
        self.notify_recipients(moved.recipients);
    }
}

/// A connection [`AgentAccess::move_here_in`] moved; announced with
/// [`AgentAccess::finish_move`] once the send commits.
pub(crate) struct TenantMove {
    id: i64,
    /// The holder session it left, when that was another browser session.
    previous_session: Option<String>,
    cancelled: Vec<String>,
    recipients: Vec<(i64, i64)>,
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
                    "SELECT id FROM core_agent_connections WHERE identity_id=$1 AND enabled_session_id=$2 AND revoked_at IS NULL ORDER BY id FOR UPDATE",
                    &[&identity, &old_session],
                )
                .await?;
            if held.is_empty() {
                return Ok(());
            }
            let cancelled = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let mut affected_ids: Vec<i64> = Vec::new();
                        let mut changes: Vec<Change> = Vec::new();
                        let detached_ids: Vec<i64> = Vec::new();
                        let mut moved_ids = Vec::new();
                        let portable_rows = sql
                            .query(
                                "SELECT id,tenant_id,acting_tenant_id FROM core_agent_connections WHERE identity_id=$1 AND enabled_session_id=$2 AND revoked_at IS NULL ORDER BY id FOR UPDATE",
                                &[&identity, &old_session],
                            )
                            .await?;
                        for row in &portable_rows {
                            let id: i64 = row.get(0);
                            let conn_tenant: i64 = row.get(1);
                            let acting_tenant: Option<i64> = row.get(2);
                            let old_working = acting_tenant.unwrap_or(conn_tenant);
                            let (next_acting_t, next_acting_u) = if conn_tenant == target_tenant {
                                (None, None)
                            } else {
                                (Some(target_tenant), Some(target_user))
                            };
                            if old_working != target_tenant {
                                sql.execute(
                                    "UPDATE core_agent_connections SET enabled_session_id=$2,previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$3,acting_user_id=$4,acting_company_id=NULL,switched_at=clock_timestamp(),updated_at=now() WHERE id=$1",
                                    &[&id, &new_session, &next_acting_t, &next_acting_u],
                                )
                                .await?;
                                moved_ids.push(id);
                            } else {
                                sql.execute(
                                    "UPDATE core_agent_connections SET enabled_session_id=$2,acting_tenant_id=$3,acting_user_id=$4,updated_at=now() WHERE id=$1",
                                    &[&id, &new_session, &next_acting_t, &next_acting_u],
                                )
                                .await?;
                            }
                            affected_ids.push(id);
                            let old = json!({"working_tenant_id": old_working});
                            let new = json!({"working_tenant_id": target_tenant, "session_rotated": true});
                            changes.push(change("agent_connection", id, old, new));
                        }
                        let cancelled =
                            confirmations::cancel_pending_in(sql, &affected_ids).await?;
                        let (_, detached_chat_changes) =
                            crate::chat_shutoff::fail_queued_for_connections_in(
                                sql,
                                &detached_ids,
                                Some(from_tenant),
                                crate::chat::REASON_SWITCHED_OFF,
                            )
                            .await?;
                        changes.extend(detached_chat_changes);
                        let (_, moved_chat_changes) =
                            crate::chat_shutoff::fail_queued_for_connections_in(
                                sql,
                                &moved_ids,
                                Some(from_tenant),
                                crate::chat::REASON_TENANT_MOVED,
                            )
                            .await?;
                        changes.extend(moved_chat_changes);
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
    fn lock_before_accounts<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        accounts: &'a [(i64, i64)],
        hold: Option<(i64, i64, i64)>,
    ) -> bilibi_session::LockFuture<'a> {
        Box::pin(async move {
            if accounts.is_empty() {
                if let Some((id, tenant, user)) = hold {
                    sql.query_opt(
                        "SELECT id FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL FOR SHARE",
                        &[&id, &tenant, &user],
                    )
                    .await?
                    .ok_or(bilibi_database::Error::Unauthorized)?;
                }
                return Ok(());
            }
            let (tenants, users): (Vec<i64>, Vec<i64>) = accounts.iter().copied().unzip();
            // A pending redemption locks its code before it can create or
            // replace connections. Take the same order so an account reset
            // cannot deadlock with it or miss the connection it creates.
            sql.query(
                "SELECT a.id FROM core_agent_authorization_codes a
                 JOIN unnest($1::bigint[], $2::bigint[]) AS t(tenant_id, user_id)
                   ON a.tenant_id = t.tenant_id AND a.user_id = t.user_id
                 WHERE a.connection_id IS NULL AND a.used_at IS NULL AND a.expires_at>now()
                 ORDER BY a.id
                 FOR UPDATE OF a",
                &[&tenants, &users],
            )
            .await?;
            let Some((hold_id, hold_tenant, hold_user)) = hold else {
                sql.query(
                    "SELECT c.id FROM core_agent_connections c
                     JOIN unnest($1::bigint[], $2::bigint[]) AS t(tenant_id, user_id)
                       ON c.tenant_id = t.tenant_id AND c.user_id = t.user_id
                     WHERE c.revoked_at IS NULL
                     ORDER BY c.id
                     FOR UPDATE OF c",
                    &[&tenants, &users],
                )
                .await?;
                return Ok(());
            };
            let target_ids: Vec<i64> = sql
                .query(
                    "SELECT c.id FROM core_agent_connections c
                     JOIN unnest($1::bigint[], $2::bigint[]) AS t(tenant_id, user_id)
                       ON c.tenant_id = t.tenant_id AND c.user_id = t.user_id
                     WHERE c.revoked_at IS NULL
                     ORDER BY c.id",
                    &[&tenants, &users],
                )
                .await?
                .into_iter()
                .map(|row| row.get(0))
                .collect();
            let mut all_ids = target_ids.clone();
            if let Err(pos) = all_ids.binary_search(&hold_id) {
                all_ids.insert(pos, hold_id);
            }
            for id in &all_ids {
                if target_ids.binary_search(id).is_ok() {
                    let row = sql
                        .query_opt(
                            "SELECT id FROM core_agent_connections WHERE id=$1 AND revoked_at IS NULL FOR UPDATE",
                            &[id],
                        )
                        .await?;
                    if *id == hold_id && row.is_none() {
                        return Err(bilibi_database::Error::Unauthorized);
                    }
                } else {
                    sql.query_opt(
                        "SELECT id FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL FOR SHARE",
                        &[id, &hold_tenant, &hold_user],
                    )
                    .await?
                    .ok_or(bilibi_database::Error::Unauthorized)?;
                }
            }
            sql.query(
                "SELECT c.id FROM core_agent_connections c
                 JOIN unnest($1::bigint[], $2::bigint[]) AS t(tenant_id, user_id)
                   ON c.tenant_id = t.tenant_id AND c.user_id = t.user_id
                 WHERE c.revoked_at IS NULL AND NOT (c.id = ANY($3::bigint[]))
                 ORDER BY c.id
                 FOR UPDATE OF c",
                &[&tenants, &users, &all_ids],
            )
            .await?;
            Ok(())
        })
    }
    fn revoke<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        account: RevocationAccount,
    ) -> RevocationFuture<'a> {
        Box::pin(async move {
            let reason = match account.reason() {
                bilibi_session::CredentialRevocationReason::PasswordChanged => "password_changed",
                bilibi_session::CredentialRevocationReason::PasswordReset => "password_reset",
                bilibi_session::CredentialRevocationReason::SignedOut => "signed_out",
                bilibi_session::CredentialRevocationReason::AdminAction => "admin_action",
                bilibi_session::CredentialRevocationReason::AccountChanged => "account_change",
            };
            let (tenant, user) = (account.tenant(), account.user());
            let expired = sql
                .query(
                    "UPDATE core_agent_authorization_codes SET expires_at=now() WHERE tenant_id=$1 AND user_id=$2 AND connection_id IS NULL AND used_at IS NULL AND expires_at>now() RETURNING id",
                    &[&tenant, &user],
                )
                .await?;
            let mut changes = expired
                .into_iter()
                .map(|row| {
                    change(
                        "agent_authorization_code",
                        row.get(0),
                        json!({"live":true}),
                        json!({"live":false,"reason":reason}),
                    )
                })
                .collect::<Vec<_>>();
            let keep = account.keep();
            let (revoked, _) = revoke_rows(
                &self.queue,
                sql,
                tenant,
                user,
                Revoked::All { keep },
                reason,
            )
            .await?;
            changes.extend(revoked);
            Ok(changes)
        })
    }
    fn follow_account<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> RevocationFuture<'a> {
        Box::pin(follow_person(sql, tenant, user))
    }
}
