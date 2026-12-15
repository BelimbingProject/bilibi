//! Shared classification of the signed-in person's AI bot connections relative
//! to the current tenant, used by both the status-bar AI tag (`ai_status.rs`)
//! and AI Chat (`chat_web.rs`, `chat_panels.rs`) so both surfaces report the
//! exact same state.
use crate::{
    end_reason_info, self_service, tenant_switch, AgentAccess, ConnectionSummary,
    MembershipConnection, OAuthError,
};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use std::collections::HashSet;

/// Cap the disconnected list so an account with old revocations stays concise.
const MAX_DISCONNECTED: usize = 5;

/// A live AI bot that is switched on in another tenant (or connected only in
/// another active staff membership).
#[derive(Clone, Debug)]
pub(crate) struct OtherTenantBot {
    pub id: i64,
    pub row_key: String,
    pub label: String,
    /// Authorized human-readable tenant name when the viewer has an active
    /// membership there; `None` when the working tenant is no longer available.
    pub tenant: Option<String>,
    /// True for a portable connection that can be switched into the viewer's
    /// current tenant with `work_in_current_tenant`.
    pub can_switch: bool,
    /// Whether AI Connect is enabled in that other working tenant.
    pub working_tenant_ai_enabled: bool,
}

/// A live AI bot that is currently switched off (paused).
#[derive(Clone, Debug)]
pub(crate) struct PausedBot {
    pub id: i64,
    pub label: String,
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
    /// At least one bot is active in the current tenant.
    ActiveHere { any_unavailable: bool },
    /// No bot is active in this tenant, but at least one bot is active in
    /// another tenant.
    InOtherTenant {
        single_tenant: Option<String>,
        any_switchable: bool,
    },
    /// AI Connect is turned off in this tenant (with no active bot elsewhere),
    /// or all enabled bots are in a tenant where AI Connect is off.
    TenantOff { current_tenant: bool },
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
                        label: row.label.clone(),
                    });
                } else if row.working_in.is_some() {
                    // Only show the tenant name when the viewer currently has
                    // active access to that working tenant.
                    let tenant = row
                        .working_available
                        .then(|| row.working_in.clone())
                        .flatten();
                    other_tenant.push(OtherTenantBot {
                        id: row.id,
                        row_key: row.id.to_string(),
                        label: row.label.clone(),
                        tenant,
                        can_switch: true,
                        working_tenant_ai_enabled: row.working_tenant_ai_enabled,
                    });
                } else if tenant_ai_enabled {
                    active_here_count += 1;
                    active_here_any_unavailable |= !row.working_available;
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
            other_tenant.push(OtherTenantBot {
                id: row.id,
                row_key: format!("membership-{}", row.id),
                label: row.label.clone(),
                tenant: Some(row.tenant.clone()),
                can_switch: false,
                working_tenant_ai_enabled: true,
            });
        }

        Self {
            tenant_ai_enabled,
            active_here_count,
            active_here_any_unavailable,
            other_tenant,
            paused,
            disconnected,
        }
    }

    /// Whether the person has any existing connection (live, in another tenant,
    /// paused, or disconnected). Only `false` shows the expanded first-time setup.
    pub(crate) fn has_any_connection(&self) -> bool {
        self.active_here_count > 0
            || !self.other_tenant.is_empty()
            || !self.paused.is_empty()
            || !self.disconnected.is_empty()
    }

    /// High-level badge state shared by the status-bar AI tag and panel.
    pub(crate) fn badge_state(&self) -> AiBadgeState {
        if self.active_here_count > 0 {
            return AiBadgeState::ActiveHere {
                any_unavailable: self.active_here_any_unavailable,
            };
        }
        let active_elsewhere: Vec<&OtherTenantBot> = self
            .other_tenant
            .iter()
            .filter(|bot| bot.working_tenant_ai_enabled)
            .collect();
        if !active_elsewhere.is_empty() {
            let mut tenants: HashSet<Option<&str>> = HashSet::new();
            for bot in &active_elsewhere {
                tenants.insert(bot.tenant.as_deref());
            }
            let single_tenant = if tenants.len() == 1 {
                tenants.into_iter().next().flatten().map(str::to_owned)
            } else {
                None
            };
            let any_switchable = active_elsewhere.iter().any(|bot| bot.can_switch);
            return AiBadgeState::InOtherTenant {
                single_tenant,
                any_switchable,
            };
        }
        if !self.tenant_ai_enabled {
            return AiBadgeState::TenantOff {
                current_tenant: true,
            };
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
            AiBadgeState::InOtherTenant {
                single_tenant,
                any_switchable,
            } => {
                let can_switch_here = self.tenant_ai_enabled && any_switchable;
                let title = match (single_tenant, can_switch_here) {
                    (Some(name), true) => {
                        format!("Your AI is working in {name}. Open to switch it to this tenant.")
                    }
                    (Some(name), false) => format!("Your AI is working in {name}."),
                    (None, true) => {
                        "Your AI is working in another tenant. Open to switch it to this tenant."
                            .to_owned()
                    }
                    (None, false) => "Your AI is working in another tenant.".to_owned(),
                };
                ("AI", "other_tenant", false, title, "In another tenant")
            }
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
