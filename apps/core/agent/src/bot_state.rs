//! Shared classification of the signed-in person's AI bot connections relative
//! to the current tenant, used by both the status-bar AI tag (`ai_status.rs`)
//! and AI Chat (`chat_web.rs`, `chat_panels.rs`) so both surfaces report the
//! exact same state.
use crate::{
    end_reason_info,
    portable::{holder_authority, ConnectionOwner},
    self_service, tenant_switch, AgentAccess, ConnectionSummary, MembershipConnection, OAuthError,
};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use std::collections::HashSet;

/// Cap the disconnected list so an account with old revocations stays concise.
const MAX_DISCONNECTED: usize = 5;

/// A live, switched-on AI bot approved under a company sign-in of another
/// active staff membership. It stays bound to that tenant; a portable bot
/// working in another tenant counts as active here, because sending it a chat
/// message brings it here.
#[derive(Clone, Debug)]
pub(crate) struct OtherTenantBot {
    pub row_key: String,
    pub label: String,
    /// The tenant it is bound to, by name.
    pub tenant: String,
    /// Whether AI Connect is enabled in that tenant.
    pub working_tenant_ai_enabled: bool,
}

/// A live AI bot that is currently switched off (paused), either here or in
/// another active staff membership.
#[derive(Clone, Debug)]
pub(crate) struct PausedBot {
    pub id: i64,
    pub row_key: String,
    pub label: String,
    /// Authorized tenant name when this is a tenant-bound bot paused in
    /// another membership; `None` for connections manageable from this tenant.
    pub tenant: Option<String>,
    /// True when the viewer can turn this bot on from the current tenant.
    pub can_turn_on: bool,
}

/// A recently ended/revoked AI bot with no live replacement.
#[derive(Clone, Debug)]
pub(crate) struct DisconnectedBot {
    pub id: i64,
    pub label: String,
    /// Plain-English end reason when recorded (e.g. "you reset your password").
    pub reason: Option<&'static str>,
}

/// High-level state of the viewer's AI bots relative to the current tenant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AiBadgeState {
    /// AI Connect is turned off in the current tenant, or all enabled bots are
    /// in another tenant where AI Connect is off.
    TenantOff { current_tenant: bool },
    /// At least one bot is active in the current tenant, or works in another
    /// of the person's tenants and comes here with the next chat message.
    ActiveHere { any_unavailable: bool },
    /// No bot is active in this tenant, and at least one bot bound to another
    /// tenant is switched on there with AI Connect enabled.
    InOtherTenant { single_tenant: Option<String> },
    /// At least one live bot exists and all of them are paused.
    Paused,
    /// No live bots exist, and at least one ended connection is recorded.
    Disconnected,
    /// Truly zero connections (neither live nor ended).
    None,
}

/// Complete, consistent view of a viewer's AI bots for the current tenant.
#[derive(Clone, Debug)]
pub(crate) struct BotStates {
    pub tenant_ai_enabled: bool,
    pub active_here_count: usize,
    pub active_here_any_unavailable: bool,
    /// Enabled live bots in the current tenant while `tenant_ai_enabled` is false.
    pub blocked_here_count: usize,
    pub other_tenant: Vec<OtherTenantBot>,
    pub paused: Vec<PausedBot>,
    pub disconnected: Vec<DisconnectedBot>,
}

impl BotStates {
    /// Classifies connections returned by `list_connections` and
    /// `connections_in_other_memberships` for the current tenant.
    pub(crate) fn from_inventory(
        connections: &[ConnectionSummary],
        other_memberships: &[MembershipConnection],
        tenant_ai_enabled: bool,
    ) -> Self {
        let mut active_here_count = 0usize;
        let mut active_here_any_unavailable = false;
        let mut blocked_here_count = 0usize;
        let mut other_tenant = Vec::new();
        let mut paused = Vec::new();
        let mut disconnected = Vec::new();

        // Track live apps so ended rows for replaced/reconnected apps do not
        // appear as disconnected. `connections` is ordered live-first, newest-first.
        let mut seen_pairs: HashSet<(&str, &str)> = HashSet::new();
        let mut live_agents: HashSet<&str> = HashSet::new();

        for row in connections {
            if row.revoked_at.is_none() {
                seen_pairs.insert((row.agent_id.as_str(), row.approved_client.as_str()));
                live_agents.insert(row.agent_id.as_str());
                if !row.enabled {
                    paused.push(PausedBot {
                        id: row.id,
                        row_key: row.id.to_string(),
                        label: row.label.clone(),
                        tenant: None,
                        can_turn_on: true,
                    });
                } else if tenant_ai_enabled {
                    // A portable bot working in another of the person's
                    // tenants is usable here too: a chat message sent here
                    // brings it here (`AgentAccess::move_here_in`).
                    active_here_count += 1;
                    active_here_any_unavailable |=
                        row.working_in.is_none() && !row.working_available;
                } else {
                    blocked_here_count += 1;
                }
            } else {
                let first_for_pair =
                    seen_pairs.insert((row.agent_id.as_str(), row.approved_client.as_str()));
                let replaced_by_live = row.end_reason.as_deref() == Some("replaced")
                    && live_agents.contains(row.agent_id.as_str());
                if first_for_pair && !replaced_by_live && disconnected.len() < MAX_DISCONNECTED {
                    disconnected.push(DisconnectedBot {
                        id: row.id,
                        label: row.label.clone(),
                        reason: row
                            .end_reason
                            .as_deref()
                            .map(|raw| end_reason_info(Some(raw)).1),
                    });
                }
            }
        }

        for row in other_memberships {
            if !row.enabled {
                paused.push(PausedBot {
                    id: row.id,
                    row_key: format!("membership-{}", row.id),
                    label: row.label.clone(),
                    tenant: Some(row.tenant.clone()),
                    can_turn_on: false,
                });
            } else {
                other_tenant.push(OtherTenantBot {
                    row_key: format!("membership-{}", row.id),
                    label: row.label.clone(),
                    tenant: row.tenant.clone(),
                    working_tenant_ai_enabled: row.tenant_ai_enabled,
                });
            }
        }

        Self {
            tenant_ai_enabled,
            active_here_count,
            active_here_any_unavailable,
            blocked_here_count,
            other_tenant,
            paused,
            disconnected,
        }
    }

    /// Whether the person has any existing connection (live here including while
    /// tenant AI is off, in another tenant, paused, or disconnected). Only
    /// `false` shows the expanded first-time setup.
    pub(crate) fn has_any_connection(&self) -> bool {
        self.active_here_count > 0
            || self.blocked_here_count > 0
            || !self.other_tenant.is_empty()
            || !self.paused.is_empty()
            || !self.disconnected.is_empty()
    }

    /// Whether at least one bot bound to another tenant is switched on there
    /// with AI Connect enabled.
    pub(crate) fn has_active_other_tenant(&self) -> bool {
        self.other_tenant
            .iter()
            .any(|bot| bot.working_tenant_ai_enabled)
    }

    /// High-level badge state shared by the status-bar AI tag and panel.
    ///
    /// Per `DESIGN.md`, when an administrator turns AI Connect off in the
    /// current tenant, `TenantOff` ("AI · Off / Off in this tenant") takes
    /// precedence over every other state.
    pub(crate) fn badge_state(&self) -> AiBadgeState {
        if !self.tenant_ai_enabled {
            return AiBadgeState::TenantOff {
                current_tenant: true,
            };
        }
        if self.active_here_count > 0 {
            return AiBadgeState::ActiveHere {
                any_unavailable: self.active_here_any_unavailable,
            };
        }
        let tenants: HashSet<&str> = self
            .other_tenant
            .iter()
            .filter(|bot| bot.working_tenant_ai_enabled)
            .map(|bot| bot.tenant.as_str())
            .collect();
        if !tenants.is_empty() {
            let single_tenant = if tenants.len() == 1 {
                tenants.into_iter().next().map(str::to_owned)
            } else {
                None
            };
            return AiBadgeState::InOtherTenant { single_tenant };
        }
        if self
            .other_tenant
            .iter()
            .any(|bot| !bot.working_tenant_ai_enabled)
        {
            return AiBadgeState::TenantOff {
                current_tenant: false,
            };
        }
        if !self.paused.is_empty() {
            return AiBadgeState::Paused;
        }
        if !self.disconnected.is_empty() {
            return AiBadgeState::Disconnected;
        }
        AiBadgeState::None
    }

    /// Status-bar tag `(label, state, quiet, title)` and panel `state_text`.
    pub(crate) fn badge_display(
        &self,
        own_account: bool,
    ) -> (&'static str, &'static str, bool, String, &'static str) {
        if !own_account {
            return (
                "AI",
                "off",
                true,
                "AI bots are connected from your own account".to_owned(),
                "Off",
            );
        }
        match self.badge_state() {
            AiBadgeState::TenantOff { current_tenant } => (
                "AI · Off",
                "off",
                true,
                if current_tenant {
                    "An administrator turned AI Connect off in this tenant.".to_owned()
                } else {
                    "An administrator turned AI Connect off where your AI bot is working."
                        .to_owned()
                },
                if current_tenant {
                    "Off in this tenant"
                } else {
                    "Off in working tenant"
                },
            ),
            AiBadgeState::ActiveHere { any_unavailable } => (
                "AI",
                "on",
                false,
                if any_unavailable {
                    crate::save_without_asking_ui::UNAVAILABLE.to_owned()
                } else {
                    "One or more AI bots are active in this tenant. Open to chat or manage them."
                        .to_owned()
                },
                "On",
            ),
            AiBadgeState::InOtherTenant { single_tenant } => {
                let title = match single_tenant {
                    Some(name) => format!("Your AI is connected in {name} only."),
                    None => "Your AI is connected in another tenant only.".to_owned(),
                };
                ("AI", "other_tenant", false, title, "In another tenant")
            }
            AiBadgeState::Paused => (
                "AI",
                "off",
                true,
                "Your AI bots are paused. Open to turn one on.".to_owned(),
                "Paused",
            ),
            AiBadgeState::Disconnected => (
                "AI",
                "off",
                true,
                "Your AI connection ended. Open to reconnect.".to_owned(),
                "Disconnected",
            ),
            AiBadgeState::None => (
                "AI",
                "off",
                true,
                "No AI bots connected. Open to connect one.".to_owned(),
                "Off",
            ),
        }
    }
}

impl AgentAccess {
    /// Browser-only personal inventory of tenant-bound apps that still belong
    /// to another active staff membership, carrying each app's real switched-on
    /// state and its source tenant's AI Connect switch state. The labels carry
    /// no authority to use or manage the grants.
    pub async fn connections_in_other_memberships(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> std::result::Result<Vec<MembershipConnection>, OAuthError> {
        self_service(scope)?;
        let client = db.get().await?;
        let sql = &**client;
        let ConnectionOwner::Portable { identity, .. } =
            self.viewer_connections_owner(sql, scope).await?
        else {
            return Ok(Vec::new());
        };
        let mut connections = Vec::new();
        for (tenant, user) in self.users.identity_memberships(sql, identity).await? {
            if tenant == scope.tenant()
                || !self
                    .users
                    .portable_settings_membership(sql, identity, tenant, user)
                    .await?
            {
                continue;
            }
            let tenant_ai_enabled = tenant_switch::is_enabled(sql, &self.settings, tenant).await?;
            for row in sql
                .query(
                    "SELECT c.id,COALESCE(c.display_label,c.agent_id),t.name,c.enabled_session_id \
                     FROM core_agent_connections c \
                     JOIN users u ON u.tenant_id=c.tenant_id AND u.id=c.user_id \
                     JOIN tenants t ON t.id=c.tenant_id \
                     WHERE c.tenant_id=$1 AND c.user_id=$2 AND u.identity_id=$3 \
                       AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL \
                       AND t.status='active' AND t.deleted_at IS NULL \
                       AND c.identity_id IS NULL AND c.provider_token_hash IS NULL \
                       AND c.revoked_at IS NULL \
                     ORDER BY c.id DESC",
                    &[&tenant, &user, &identity],
                )
                .await?
            {
                let session: Option<String> = row.get(3);
                let enabled = match session.as_deref() {
                    Some(s) => {
                        holder_authority(&self.sessions, &self.users, sql, tenant, user, None, s)
                            .await?
                            .is_some()
                    }
                    None => false,
                };
                connections.push(MembershipConnection {
                    id: row.get(0),
                    label: row.get(1),
                    tenant: row.get(2),
                    enabled,
                    tenant_ai_enabled,
                });
            }
        }
        Ok(connections)
    }

    /// Loads and classifies the signed-in person's AI bots relative to
    /// `scope.tenant()`.
    pub(crate) async fn bot_states(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> std::result::Result<BotStates, OAuthError> {
        self_service(scope)?;
        let (connections, tenant_ai_enabled) = {
            let client = db.get().await?;
            let connections = self.list_connections_on(&**client, scope).await?;
            let tenant_ai_enabled =
                tenant_switch::is_enabled(&**client, &self.settings, scope.tenant()).await?;
            (connections, tenant_ai_enabled)
        };
        let other_memberships = self.connections_in_other_memberships(db, scope).await?;
        Ok(BotStates::from_inventory(
            &connections,
            &other_memberships,
            tenant_ai_enabled,
        ))
    }
}
