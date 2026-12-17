//! AI Connect in the Platform's audit log (`base/audit`): one action per step.
//! Approval, token issue and renewal are business writes, so the mutation
//! boundary already records them. This records the rest (registration, the
//! app's metadata document, consent shown and refused, a device code issued)
//! and every refusal with its reason. Never a code, token or verifier.
//!
//! Callers record only what a signed-in person or an endpoint's request limit
//! bounds, so nobody can flood the log: a request over the limit is not
//! recorded, and neither is a device's poll while it waits.
use crate::{AgentAccess, OAuthError};
use bilibi_audit::{bounded_text, record_action, Attribution};
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::borrow::Cow;

pub(crate) const REGISTER: &str = "agent_access.client.register";
pub(crate) const FETCH: &str = "agent_access.client.fetch";
pub(crate) const CONSENT_SHOW: &str = "agent_access.consent.show";
pub(crate) const CONSENT_DENY: &str = "agent_access.consent.deny";
pub(crate) const APPROVE: &str = "agent_access.connection.authorize";
pub(crate) const DEVICE_START: &str = "agent_access.device.start";
pub(crate) const DEVICE_DECIDE: &str = "agent_access.device.decide";
pub(crate) const CODE_EXCHANGE: &str = "agent_access.code.exchange";
pub(crate) const DEVICE_EXCHANGE: &str = "agent_access.device.exchange";
pub(crate) const REFRESH: &str = "agent_access.token.refresh";
pub(crate) const CONNECTION_END: &str = "agent_access.connection.end";
const TOKEN_REQUEST: &str = "agent_access.token.request";

/// Who a step is recorded against.
#[derive(Clone, Copy)]
pub(crate) enum Who<'a> {
    /// Nobody proved: a guest in the platform operator's tenant, so whoever
    /// runs the installation can read it.
    Nobody,
    Person(&'a Scope),
    /// The account an app's code or token belongs to.
    Account {
        tenant: i64,
        user: i64,
    },
}

/// What a token step learns while it runs, for its refusal record.
#[derive(Default)]
pub(crate) struct Trail {
    account: Option<(i64, i64)>,
    connection: Option<i64>,
    why: Option<Cow<'static, str>>,
}
impl Trail {
    pub(crate) fn account(&mut self, tenant: i64, user: i64, connection: Option<i64>) {
        self.account = Some((tenant, user));
        self.connection = connection;
    }
    /// The error to return, keeping the exact reason for the record.
    pub(crate) fn refuse(
        &mut self,
        error: OAuthError,
        why: impl Into<Cow<'static, str>>,
    ) -> OAuthError {
        self.why = Some(why.into());
        error
    }
}

/// The reason in plain words, or `None` for what is not a refusal: a device
/// waiting for its person, a request limit, and a failure of Bilibi itself
/// (which includes the 2FA prompt, recorded by step-up).
fn reason(error: &OAuthError) -> Option<Cow<'static, str>> {
    Some(match error {
        OAuthError::AuthorizationPending | OAuthError::SlowDown | OAuthError::Other(_) => {
            return None
        }
        OAuthError::ClientDocument(why) => {
            format!("the app's client metadata document {why}").into()
        }
        OAuthError::InvalidRequest => "the request was incomplete or malformed".into(),
        OAuthError::InvalidClient => "the app is not registered for this request".into(),
        OAuthError::UnauthorizedClient => "the app did not register for this sign-in method".into(),
        OAuthError::InvalidClientMetadata => "the registration details were not accepted".into(),
        OAuthError::InvalidGrant => "the code or token cannot be used".into(),
        OAuthError::InvalidRedirectUri => {
            "the return address does not match the app's registration".into()
        }
        OAuthError::UnsupportedResponseType => "the app asked for an unsupported response".into(),
        OAuthError::InvalidTarget => "the request names another server".into(),
        OAuthError::InvalidScope => "the app asked for an unsupported scope".into(),
        OAuthError::ExpiredToken => "the code expired".into(),
        OAuthError::AccessDenied => "the connection was refused".into(),
        OAuthError::InvalidUserCode => "no app is waiting with this code".into(),
        OAuthError::PersonRequired => {
            "only a person on their own account can connect an app".into()
        }
        OAuthError::TenantUnavailable => "the tenant is not available to the person".into(),
        OAuthError::TenantOff => "AI Connect is off in this tenant".into(),
        _ => "the request was refused".into(),
    })
}

impl AgentAccess {
    async fn insert_step(&self, db: &Db, event: &str, who: Who<'_>, payload: Value) -> Result<()> {
        let client = db.get().await?;
        let guest = |tenant, actor_type, actor_id| Attribution {
            tenant,
            actor_type,
            actor_id,
            impersonator_id: None,
            actor_role: None,
            system_principal: None,
            trace_id: None,
            agent_self_report: None,
            client_identity: None,
            actor_tenant: None,
            agent_permission: None,
            agent_connection: None,
        };
        let who = match who {
            Who::Person(scope) => Attribution::from_scope(scope),
            Who::Account { tenant, user } => guest(Some(tenant), "agent", user),
            Who::Nobody => {
                let operator = bilibi_tenancy::platform_operator(&**client).await?;
                guest(operator.map(|tenant| tenant.id), "guest", 0)
            }
        };
        record_action(&**client, &who, None, event, payload, false).await?;
        Ok(())
    }

    /// Records a completed step. The step fails when its record does.
    pub(crate) async fn record_step(
        &self,
        db: &Db,
        event: &str,
        who: Who<'_>,
        client_id: &str,
        client_name: &str,
    ) -> Result<()> {
        let payload = json!({
            "result": "ok",
            "client_id": bounded_text(client_id),
            "client_name": bounded_text(client_name),
        });
        self.insert_step(db, event, who, payload).await
    }

    /// Records why a step was refused. The request is refused either way, so a
    /// record that cannot be written does not replace the refusal.
    pub(crate) async fn record_refused(
        &self,
        db: &Db,
        event: &str,
        who: Who<'_>,
        client_id: &str,
        trail: Trail,
        error: &OAuthError,
    ) {
        let Some(general) = reason(error) else {
            return;
        };
        let mut payload = json!({
            "result": "refused",
            "error": error.to_string(),
            "reason": trail.why.unwrap_or(general),
        });
        if !client_id.is_empty() {
            payload["client_id"] = json!(bounded_text(client_id));
        }
        if let Some(connection) = trail.connection {
            payload["agent_connection"] = json!(connection);
        }
        let who = match (who, trail.account) {
            (Who::Nobody, Some((tenant, user))) => Who::Account { tenant, user },
            (who, _) => who,
        };
        let _ = self.insert_step(db, event, who, payload).await;
    }

    /// Records a request the web edge refused before a step could read it.
    /// `endpoint` is `register`, `device` or `token`. Call it only behind that
    /// endpoint's request limit.
    pub async fn refused_request(&self, db: &Db, endpoint: &str, why: &'static str) {
        let (event, error) = match endpoint {
            "register" => (REGISTER, OAuthError::InvalidClientMetadata),
            "device" => (DEVICE_START, OAuthError::InvalidRequest),
            _ => (TOKEN_REQUEST, OAuthError::InvalidRequest),
        };
        let mut trail = Trail::default();
        let error = trail.refuse(error, why);
        self.record_refused(db, event, Who::Nobody, "", trail, &error)
            .await;
    }
}
