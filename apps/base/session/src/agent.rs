//! Agent-operation and page-contract seam for `base/session`.
//!
//! `base/session` sits below `base/agent_api` in the module dependency graph,
//! so the UI lives in [`SessionPages`] and delegates mutating browser actions
//! through [`SessionWriter`] to `base/session_agent`, which owns the agent
//! operations and `PageWrites` contracts.
use crate::{OwnSummary, Sessions, Summary};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayPolicy;
use bilibi_locale::Locales;
use bilibi_principal_directory::PrincipalDirectory;
use bilibi_tenancy::{AccountKind, Scope};
use bilibi_ui::page::{MountFuture, Page, PageFuture, PageRequest};
use serde_json::Value;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio_postgres::GenericClient;

/// Agent operation key for terminating a listed session as an operator.
pub const TERMINATE: &str = "base.session_agent.session.terminate";
/// Agent operation key for signing out one of the signed-in user's other sessions.
pub const OWN_SIGN_OUT: &str = "base.session_agent.own.sign_out";
/// Agent operation key for signing out every other active session of the user.
pub const OWN_SIGN_OUT_OTHERS: &str = "base.session_agent.own.sign_out_others";

/// Errors returned by [`SessionWriter::submit`] so the browser UI maps domain
/// refusals back onto flashes and field feedback without depending on `agent_api`.
#[derive(Debug)]
pub enum SessionWriteError {
    Forbidden,
    NotFound,
    CurrentSession,
    Database(Error),
}

pub type SessionWrite<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<Value, SessionWriteError>> + Send + 'a>>;

/// Executes a browser session write through its registered operation contract.
pub trait SessionWriter: Send + Sync {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> SessionWrite<'a>;
}

/// Hosted session pages and dashboard widget service constructed by `base/session_agent`.
pub struct SessionPages(crate::web::Pages);

impl SessionPages {
    pub fn new(
        sessions: Arc<Sessions>,
        directory: Arc<PrincipalDirectory>,
        display: Arc<DisplayPolicy>,
        locales: Arc<Locales>,
        writer: Arc<dyn SessionWriter>,
    ) -> Self {
        Self(crate::web::Pages::new(
            sessions, directory, display, locales, writer,
        ))
    }
}

impl Page<Scope, Error> for SessionPages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        self.0.description(operation)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        self.0.title(operation)
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        self.0.render(request)
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        self.0.mount(request)
    }
}

/// Returns `true` when `key` is a 24-character lowercase hexadecimal session row key.
pub fn is_valid_session_key(key: &str) -> bool {
    key.len() == 24
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn own_access(scope: &Scope) -> Result<()> {
    if scope.impersonator().is_some()
        || scope.principal().is_some()
        || scope.setup_operator().is_some()
        || scope.actor().kind() != AccountKind::Staff
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

impl Sessions {
    /// Returns the stored digest ID of the caller's own live browser session
    /// when the scope carries browser session provenance (either a browser
    /// request or an AI agent scope carrying its holder session fingerprint),
    /// or `None` for principal or setup-operator scopes that have no current
    /// browser session.
    pub async fn current_id(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
    ) -> Result<Option<String>> {
        if let Some(fingerprint) = scope
            .agent()
            .and_then(|agent| agent.browser_session_fingerprint())
        {
            let row = client
                .query_opt(
                    "SELECT id FROM sessions WHERE ended_reason IS NULL AND sha256(id::bytea)=$1",
                    &[&fingerprint],
                )
                .await?
                .ok_or(Error::Unauthorized)?;
            return Ok(Some(row.get(0)));
        }
        if scope.agent().is_some()
            || scope.principal().is_some()
            || scope.setup_operator().is_some()
            || scope.csrf.is_empty()
        {
            return Ok(None);
        }
        self.identify(client, scope).await.map(Some)
    }

    /// Resolves a single active session by its 24-character public `Summary::key`.
    pub async fn find_by_key(
        &self,
        client: &(impl GenericClient + Sync),
        key: &str,
    ) -> Result<Option<Summary>> {
        if !is_valid_session_key(key) {
            return Err(Error::Invalid);
        }
        let idle = self.policy(client).await?.idle_seconds as f64;
        let rows = client
            .query(
                "SELECT id,tenant_id,user_id,ip_address,place,user_agent,floor(extract(epoch FROM now()-last_activity))::bigint FROM sessions WHERE ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $2::double precision) AND left(encode(sha256(id::bytea), 'hex'), 24)=$1 LIMIT 2",
                &[&key, &idle],
            )
            .await?;
        match rows.as_slice() {
            [] => Ok(None),
            [row] => Ok(Some(Summary {
                id: row.get(0),
                tenant: row.get(1),
                user_id: row.get(2),
                ip_address: row.get(3),
                place: row.get(4),
                user_agent: row.get(5),
                idle_seconds: row.get::<_, i64>(6).max(0),
            })),
            _ => Err(Error::Conflict),
        }
    }

    /// Resolves one active session belonging to the signed-in user by its
    /// 24-character public `OwnSummary::key`.
    pub async fn find_own_by_key(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Result<Option<OwnSummary>> {
        own_access(scope)?;
        if !is_valid_session_key(key) {
            return Err(Error::Invalid);
        }
        let policy = self.policy(client).await?;
        let rows = client
            .query(
                "SELECT id,ip_address,place,user_agent,signed_in_at,last_activity FROM sessions WHERE tenant_id=$1 AND user_id=$2 AND impersonator_id IS NULL AND ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $3::double precision) AND left(encode(sha256(id::bytea), 'hex'), 24)=$4 LIMIT 2",
                &[
                    &scope.tenant(),
                    &scope.user(),
                    &(policy.idle_seconds as f64),
                    &key,
                ],
            )
            .await?;
        match rows.as_slice() {
            [] => Ok(None),
            [row] => Ok(Some(OwnSummary {
                id: row.get(0),
                ip_address: row.get(1),
                place: row.get(2),
                user_agent: row.get(3),
                signed_in_at: row.get(4),
                last_activity: row.get(5),
            })),
            _ => Err(Error::Conflict),
        }
    }
}
