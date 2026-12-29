//! Durable sessions: validation where
//! background checks never renew activity, the operator list and its
//! termination commands, and the termination broadcast the host turns into a
//! prompt sign-out of every other live page of that session.
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_settings::Settings;
use bilibi_tenancy::{AccountKind, Authentication, BrowserSessionEvidence, Scope};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock, RwLock},
    time::SystemTime,
};
use tokio::sync::broadcast;
use tokio_postgres::GenericClient;

mod agent;
mod contributions;
mod dashboard;
mod ended;
mod expiry;
mod places;
mod proxies;
mod sign_ins;
mod web;
pub use agent::{
    is_valid_session_key, SessionPages, SessionWrite, SessionWriteError, SessionWriter,
    OWN_SIGN_OUT, OWN_SIGN_OUT_OTHERS, TERMINATE,
};
pub use contributions::{
    EMBED, LIFETIME_KEY, LIST, LIVE_CHUNKS_PER_MINUTE_KEY, LIVE_MESSAGES_PER_MINUTE_KEY,
    LIVE_SOCKETS_PER_CUSTOMER_KEY, LIVE_SOCKETS_PER_SESSION_KEY, LIVE_SOCKETS_TOTAL_KEY,
    LIVE_UPLOAD_BUFFER_BYTES_KEY, MANAGE, OWN_PATH, PATH, TOUCH_KEY,
};
pub use ended::{EndNotice, Ended, Ending, NoticeFuture, TenantProof};
pub use places::DATABASE_PATH_KEY as PLACE_DATABASE_PATH_KEY;
pub use proxies::{TrustedProxies, TRUSTED_PROXIES_KEY};
use sign_ins::SIGN_IN_HISTORY_DAYS;
pub use sign_ins::{
    client_name, NewDevice, PreviousSignIn, SignInAlertRecord, SignInExport, SignInRecord,
};

/// The registered service ID of [`Sessions`].
pub const SERVICE: &str = "base/session.sessions";
/// The operator list's page sizes.
pub const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];
pub const DEFAULT_PAGE_SIZE: u64 = 25;
const MAX_SEARCH: usize = 255;

/// Idle lifetime and the activity-renewal throttle, both from the operator
/// settings `session.lifetime_minutes` and `session.last_activity_touch_minutes`.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    idle_seconds: i64,
    touch_seconds: i64,
}
impl Policy {
    pub fn new(idle_seconds: i64, touch_seconds: i64) -> Result<Self> {
        if !(60..=31_536_000).contains(&idle_seconds)
            || touch_seconds < 1
            || touch_seconds > idle_seconds / 2
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            idle_seconds,
            touch_seconds,
        })
    }
    /// The throttle never exceeds half
    /// the lifetime, so continuous use renews a session before it can expire.
    pub fn from_minutes(lifetime: i64, touch: i64) -> Result<Self> {
        let idle = lifetime.saturating_mul(60);
        Self::new(idle, touch.saturating_mul(60).min(idle / 2).max(1))
    }
    pub fn idle_seconds(&self) -> i64 {
        self.idle_seconds
    }
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            idle_seconds: 7200,
            touch_seconds: 300,
        }
    }
}

/// A session ended: logout, an operator's termination, a user's other
/// sessions ending after a credential change, or the expiry sweep. Carries the stored id
/// ([`session_id`] of the cookie) so the host can match the sockets it holds
/// for it; never a display value.
#[derive(Clone, Debug)]
pub struct Terminated {
    pub id: String,
    /// Tenant that owned the session row. The row is often already gone when
    /// this is delivered, so listeners use this instead of reading `sessions`.
    pub tenant: i64,
    /// The session ended because the browser moved to another tenant: its
    /// pages reconnect once the replacement cookie is in place and resolve
    /// their active page against the new tenant.
    pub tenant_switch: bool,
    /// The holder signed this session out ([`Sessions::delete`]): its staff
    /// pages leave for `/`, so the address they held is not kept for the next
    /// sign-in. Every other ending returns through the page it held.
    pub signed_out: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialRevocationReason {
    PasswordChanged,
    PasswordReset,
    SignedOut,
    AdminAction,
    AccountChanged,
}
#[derive(Clone, Debug)]
pub struct SessionClient {
    pub id: String,
    pub name: String,
    pub authority: AuthenticationAuthority,
}

/// The proof that admitted a staff browser session. Portable proof belongs to
/// the installation-owned identity. Company SSO proof is valid only inside
/// the tenant and connection that issued it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthenticationAuthority {
    Portable,
    TenantSso {
        tenant: i64,
        provider: i64,
        company: i64,
    },
}
impl AuthenticationAuthority {
    pub fn portable() -> Self {
        Self::Portable
    }
    pub fn tenant_sso(tenant: i64, provider: i64, company: i64) -> Result<Self> {
        if tenant <= 0 || provider <= 0 || company <= 0 {
            return Err(Error::Invalid);
        }
        Ok(Self::TenantSso {
            tenant,
            provider,
            company,
        })
    }
    pub fn is_portable(self) -> bool {
        matches!(self, Self::Portable)
    }
    pub fn admits_tenant(self, tenant: i64) -> bool {
        self.is_portable()
            || matches!(self, Self::TenantSso { tenant: proof, .. } if proof == tenant)
    }
    pub fn stored(self) -> (&'static str, Option<i64>, Option<i64>, Option<i64>) {
        match self {
            Self::Portable => ("portable", None, None, None),
            Self::TenantSso {
                tenant,
                provider,
                company,
            } => ("tenant_sso", Some(tenant), Some(provider), Some(company)),
        }
    }
    pub(crate) fn from_stored(
        kind: &str,
        tenant: Option<i64>,
        provider: Option<i64>,
        company: Option<i64>,
    ) -> Result<Self> {
        match (kind, tenant, provider, company) {
            ("portable", None, None, None) => Ok(Self::Portable),
            ("tenant_sso", Some(tenant), Some(provider), Some(company)) => {
                Self::tenant_sso(tenant, provider, company)
            }
            _ => Err(Error::Unauthorized),
        }
    }
}

/// One active session owned by the signed-in account. Its stored id stays in
/// the mounted page state; [`OwnSummary::key`] is the only row identity rendered.
#[derive(Clone, Debug)]
pub struct OwnSummary {
    pub id: String,
    pub ip_address: Option<String>,
    pub place: Option<String>,
    pub user_agent: Option<String>,
    pub signed_in_at: SystemTime,
    pub last_activity: SystemTime,
}
impl OwnSummary {
    pub fn key(&self) -> String {
        session_key(&self.id)
    }
}

struct OwnTermination {
    id: String,
    ip_address: Option<String>,
    place: Option<String>,
    user_agent: Option<String>,
    signed_in_at: String,
    last_activity: String,
}

/// Payload-free metadata of one stored session for the operator list.
#[derive(Clone, Debug)]
pub struct Summary {
    pub id: String,
    pub tenant: i64,
    pub user_id: i64,
    pub ip_address: Option<String>,
    pub place: Option<String>,
    pub user_agent: Option<String>,
    /// Seconds since the last recorded activity.
    pub idle_seconds: i64,
}
impl Summary {
    /// A stable row key that is not the bearer token: the page keys rows and
    /// termination requests by it, so the cookie value never reaches the DOM.
    pub fn key(&self) -> String {
        session_key(&self.id)
    }
}

/// The stored id of the session a cookie token opens: the token's SHA-256,
/// in hex. Only this digest is kept, so whoever reads the `sessions` table (a
/// console, a backup, a replica) learns no bearer token. Every facade method
/// that takes a `token` hashes it here; methods that take an `id` take this
/// digest, as listed rows and [`Terminated`] carry it. A module that writes
/// a session row itself (sign-in) stores this, never the token.
pub fn session_id(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn session_key(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SortBy {
    UserId,
    IpAddress,
    UserAgent,
    #[default]
    LastActivity,
}
#[derive(Clone, Debug)]
pub struct ListQuery {
    pub search: Option<String>,
    pub page: u64,
    pub page_size: u64,
    pub sort_by: SortBy,
    pub descending: bool,
}
impl Default for ListQuery {
    fn default() -> Self {
        Self {
            search: None,
            page: 1,
            page_size: DEFAULT_PAGE_SIZE,
            sort_by: SortBy::LastActivity,
            descending: true,
        }
    }
}
pub struct ListPage {
    pub entries: Vec<Summary>,
    pub total_entries: u64,
}
/// A session's step-up window as [`Sessions::step_up_window`] read it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StepUpWindow {
    /// The session passed a check at some point.
    pub checked: bool,
    pub within_cap: bool,
    pub within_window: bool,
}
impl StepUpWindow {
    pub fn holds(self) -> bool {
        self.checked && self.within_cap && self.within_window
    }
}
/// Who a session acts as: the account, and the operator behind it while
/// impersonating. A switch names the identity it expects to replace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Holder {
    pub user: i64,
    pub impersonator: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Termination {
    Terminated,
    NotFound,
    /// The caller's own session is refused before any row is read.
    CurrentSession,
}

/// A trusted account whose delegated credentials must end with its sessions.
/// The tenant comes from the owning mutation, never from request input.
#[derive(Clone, Copy)]
pub struct RevocationAccount {
    tenant: i64,
    user: i64,
    reason: CredentialRevocationReason,
    keep: Option<i64>,
}
impl RevocationAccount {
    pub fn tenant(self) -> i64 {
        self.tenant
    }
    pub fn user(self) -> i64 {
        self.user
    }
    /// The delegated credential that asked for this and stays live.
    pub fn keep(self) -> Option<i64> {
        self.keep
    }
    pub fn reason(self) -> CredentialRevocationReason {
        self.reason
    }
}

pub type RevocationFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<Change>>> + Send + 'a>>;
pub type LockFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Caller credential or session hold ordered alongside target account locks
/// by [`Sessions::lock_plan_credentials`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialHold {
    /// Holds the caller's delegated credential (`id`, `tenant`, `user`) `FOR SHARE`.
    Delegated { id: i64, tenant: i64, user: i64 },
    /// Holds the caller's browser session (`id` digest, `tenant`, `user`) `FOR KEY SHARE`.
    Session { id: String, tenant: i64, user: i64 },
}

/// A delegated-credential owner joins account-wide credential revocation here.
/// Hooks use the supplied transaction and return every affected row for audit.
pub trait CredentialRevoker: Send + Sync {
    /// Lock delegated credentials for `accounts` (`FOR UPDATE`) and an optional
    /// caller credential `(id, tenant, user)` (`FOR SHARE`) in canonical ID
    /// order before any session or account lock.
    fn lock_before_accounts<'a>(
        &'a self,
        _sql: &'a tokio_postgres::Transaction<'_>,
        _accounts: &'a [(i64, i64)],
        _hold: Option<(i64, i64, i64)>,
    ) -> LockFuture<'a> {
        Box::pin(async move { Ok(()) })
    }
    fn revoke<'a>(
        &'a self,
        sql: &'a tokio_postgres::Transaction<'_>,
        account: RevocationAccount,
    ) -> RevocationFuture<'a>;
    /// The account's holder just gave it its first Person
    /// ([`Sessions::revoke_other_sessions`]). Every delegated credential stays
    /// live, so one that records the identity it was approved for takes the
    /// account's new one here.
    fn follow_account<'a>(
        &'a self,
        sql: &'a tokio_postgres::Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> RevocationFuture<'a>;
}

/// What a change to an account's standing does to its delegated credentials.
#[derive(Clone, Copy)]
enum Delegated {
    /// Every one, except the credential that asked.
    End {
        keep: Option<i64>,
    },
    Follow,
}

pub struct Sessions {
    authentication: Arc<Authentication>,
    settings: Arc<Settings>,
    places: places::PlaceLookup,
    terminations: broadcast::Sender<Terminated>,
    factors: Option<Arc<bilibi_step_up::StepUp>>,
    credential_revokers: RwLock<BTreeMap<&'static str, Arc<dyn CredentialRevoker>>>,
    end_notice: OnceLock<Arc<dyn EndNotice>>,
}
impl Sessions {
    pub fn new(authentication: Arc<Authentication>, settings: Arc<Settings>) -> Self {
        let (terminations, _) = broadcast::channel(256);
        Self {
            authentication,
            places: places::PlaceLookup::new(settings.clone()),
            settings,
            terminations,
            factors: None,
            credential_revokers: RwLock::new(BTreeMap::new()),
            end_notice: OnceLock::new(),
        }
    }
    /// Wire the factor registry for account-wide revocation. A standalone
    /// fixture that omits this cannot revoke account sessions.
    pub fn with_factors(mut self, factors: Arc<bilibi_step_up::StepUp>) -> Self {
        self.factors = Some(factors);
        self
    }
    /// Register during service installation. Stable IDs make fan-out order
    /// deterministic; duplicate owners refuse boot.
    pub fn register_credential_revoker(
        &self,
        id: &'static str,
        revoker: Arc<dyn CredentialRevoker>,
    ) -> bilibi_module_registry::Result<()> {
        let mut revokers = self.credential_revokers.write().map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "session credential revoker registry poisoned".into(),
            )
        })?;
        if id.is_empty() || !id.contains('.') || revokers.contains_key(id) {
            return Err(bilibi_module_registry::RegistryError::Service(format!(
                "invalid or duplicate session credential revoker: {id}"
            )));
        }
        revokers.insert(id, revoker);
        Ok(())
    }
    fn credential_revokers(&self) -> Result<Vec<Arc<dyn CredentialRevoker>>> {
        Ok(self
            .credential_revokers
            .read()
            .map_err(|_| Error::Internal)?
            .values()
            .cloned()
            .collect())
    }
    pub(crate) async fn lock_delegated_credentials(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        accounts: &[(i64, i64)],
        hold: Option<(i64, i64, i64)>,
    ) -> Result<()> {
        if accounts.is_empty() && hold.is_none() {
            return Ok(());
        }
        for revoker in self.credential_revokers()? {
            revoker.lock_before_accounts(sql, accounts, hold).await?;
        }
        Ok(())
    }
    /// Locks an account's delegated credentials before an owner locks sessions
    /// or the account row, matching `AgentAccess::prove` and `Sessions::hold`
    /// lock ordering (`credentials -> sessions -> user`).
    pub async fn lock_account_delegated_credentials(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> Result<()> {
        if tenant <= 0 || user <= 0 {
            return Err(Error::Invalid);
        }
        self.lock_delegated_credentials(sql, &[(tenant, user)], None)
            .await
    }
    /// Locks an account's live sessions (including sessions where it is the
    /// impersonating operator) in ID order. Callers must lock delegated
    /// credentials first via [`Self::lock_account_delegated_credentials`].
    pub async fn lock_account_sessions(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> Result<()> {
        if tenant <= 0 || user <= 0 {
            return Err(Error::Invalid);
        }
        sql.query(
            "SELECT id FROM sessions WHERE tenant_id=$1 AND (user_id=$2 OR impersonator_id=$2) ORDER BY id COLLATE \"C\" FOR UPDATE",
            &[&tenant, &user],
        )
        .await?;
        Ok(())
    }
    /// Locks an account's delegated credentials and live sessions in ID order
    /// before an owner locks the account row, matching `AgentAccess::prove`
    /// and `Sessions::hold` lock ordering (`credentials -> sessions -> user`).
    pub async fn lock_account_credentials(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> Result<()> {
        self.lock_account_delegated_credentials(sql, tenant, user)
            .await?;
        self.lock_account_sessions(sql, tenant, user).await
    }
    /// Locks target accounts' delegated credentials and sessions (`FOR UPDATE`),
    /// together with an optional caller credential or session hold (`FOR SHARE` /
    /// `FOR KEY SHARE`), in canonical `delegated credentials (by id) -> sessions
    /// (by id)` order so concurrent plans targeting each other cannot deadlock.
    pub async fn lock_plan_credentials(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        accounts: &[(i64, i64)],
        hold: Option<&CredentialHold>,
    ) -> Result<()> {
        if accounts
            .iter()
            .any(|&(tenant, user)| tenant <= 0 || user <= 0)
        {
            return Err(Error::Invalid);
        }
        let mut ordered: Vec<(i64, i64)> = accounts.to_vec();
        ordered.sort_unstable();
        ordered.dedup();
        let (delegated_hold, session_hold) = match hold {
            Some(CredentialHold::Delegated { id, tenant, user }) => {
                if *id <= 0 || *tenant <= 0 || *user <= 0 {
                    return Err(Error::Invalid);
                }
                (Some((*id, *tenant, *user)), None)
            }
            Some(CredentialHold::Session { id, tenant, user }) => {
                if id.is_empty() || *tenant <= 0 || *user <= 0 {
                    return Err(Error::Invalid);
                }
                (None, Some((id.as_str(), *tenant, *user)))
            }
            None => (None, None),
        };
        self.lock_delegated_credentials(sql, &ordered, delegated_hold)
            .await?;
        self.lock_plan_sessions(sql, &ordered, session_hold).await
    }
    /// Revoke pending challenges, delegated credentials and all holder
    /// sessions in the owner's audited transaction, except the session the
    /// cookie token `keep` opens. Tenant comes from its trusted context. A
    /// credential the sign-in's other tenant accounts share uses
    /// [`Self::revoke_sign_in`].
    pub async fn revoke(
        &self,
        tx: &mut MutationTransaction<'_>,
        user: i64,
        keep: Option<&str>,
    ) -> Result<Vec<(i64, String)>> {
        if keep.is_some_and(str::is_empty) {
            return Err(Error::Invalid);
        }
        self.revoke_except(
            tx,
            user,
            keep.map(session_id),
            Delegated::End { keep: None },
        )
        .await
    }
    /// [`Self::revoke`] for a holder giving their own account its first Person:
    /// every delegated credential stays and takes the new identity
    /// ([`CredentialRevoker::follow_account`]), and so does the browser session
    /// that proves `scope`, or the one that enabled the AI connection that
    /// proves it, if that session has not ended. The other sessions end.
    pub async fn revoke_other_sessions(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<Vec<(i64, String)>> {
        let session = self.own_session(tx, scope).await?;
        self.revoke_except(tx, scope.user(), session, Delegated::Follow)
            .await
    }
    /// [`Self::revoke`] for a holder narrowing their own access: the sign-in
    /// that proves `scope` stays, a browser session or an AI connection with
    /// the session that enabled it. Every other session and delegated
    /// credential of the account ends.
    pub async fn revoke_others(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<Vec<(i64, String)>> {
        let session = self.own_session(tx, scope).await?;
        let keep = scope.agent().map(bilibi_tenancy::AgentFacet::connection);
        self.revoke_except(tx, scope.user(), session, Delegated::End { keep })
            .await
    }
    /// The holder's own session that stays, `None` only for an AI connection
    /// whose enabling session has ended.
    async fn own_session(
        &self,
        tx: &MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<Option<String>> {
        if scope.tenant() != tx.context().tenant
            || scope.impersonator().is_some()
            || scope.principal().is_some()
            || scope.setup_operator().is_some()
        {
            return Err(Error::Forbidden);
        }
        let agent = scope.agent().is_some();
        let session = match self.current_id(tx.sql(), scope).await {
            Err(Error::Unauthorized) if agent => None,
            current => current?,
        };
        if session.is_none() && !agent {
            return Err(Error::Unauthorized);
        }
        Ok(session)
    }
    async fn revoke_except(
        &self,
        tx: &mut MutationTransaction<'_>,
        user: i64,
        except: Option<String>,
        delegated: Delegated,
    ) -> Result<Vec<(i64, String)>> {
        self.factors
            .as_ref()
            .ok_or(Error::Internal)?
            .lifecycle(tx, user, bilibi_step_up::Lifecycle::Revoke)
            .await?;
        let account = RevocationAccount {
            tenant: tx.context().tenant,
            user,
            reason: ended::revocation_reason(tx),
            keep: match delegated {
                Delegated::End { keep } => keep,
                Delegated::Follow => None,
            },
        };
        let revokers = self.credential_revokers()?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                for revoker in revokers {
                    changes.extend(match delegated {
                        Delegated::End { .. } => revoker.revoke(sql, account).await?,
                        Delegated::Follow => {
                            revoker
                                .follow_account(sql, account.tenant, account.user)
                                .await?
                        }
                    });
                }
                changes.push(Change {
                    kind: "credential_revocation".into(),
                    id: user,
                    old: json!({}),
                    new: json!({"event": "account_reset"}),
                });
                Ok(((), changes))
            })
        })
        .await?;
        let ending = match account.reason {
            CredentialRevocationReason::SignedOut => Ending::SignedOut,
            _ => Ending::Terminated,
        };
        self.end_user_sessions(tx, account.tenant, user, except.as_deref(), ending)
            .await
    }
    /// The current operator policy. Read on every check, so a changed lifetime
    /// applies to the next request without a restart.
    pub async fn policy(&self, client: &(impl GenericClient + Sync)) -> Result<Policy> {
        let values = self
            .settings
            .get_globals(client, &[LIFETIME_KEY, TOUCH_KEY])
            .await?;
        let lifetime = values
            .get(LIFETIME_KEY)
            .and_then(serde_json::Value::as_i64)
            .ok_or(Error::Internal)?;
        let touch = values
            .get(TOUCH_KEY)
            .and_then(serde_json::Value::as_i64)
            .ok_or(Error::Internal)?;
        Policy::from_minutes(lifetime, touch)
    }
    /// Opaque token lookup is the bootstrap exception to tenant scoping. One
    /// lookup checks session expiry, then Tenancy and the owner re-prove identity.
    /// A staff session. A customer's session (ADR 16) never resolves here,
    /// whichever cookie carried it: the host reads it only through
    /// [`Self::check_portal`] under `/portal`.
    pub async fn check(&self, client: &(impl GenericClient + Sync), token: &str) -> Result<Scope> {
        self.resolve(client, token, false, AccountKind::Staff).await
    }
    /// A customer's portal session; a staff session never resolves here.
    pub async fn check_portal(
        &self,
        client: &(impl GenericClient + Sync),
        token: &str,
    ) -> Result<Scope> {
        self.resolve(client, token, false, AccountKind::Customer)
            .await
    }
    /// `check`, then holds the row until `client`'s transaction ends, so a
    /// sign-out or termination waits for a write the session is making (Agent
    /// API's page caller). A key-share lock: the session's own step-up and
    /// activity updates still go ahead.
    pub async fn hold(&self, client: &(impl GenericClient + Sync), token: &str) -> Result<Scope> {
        if token.is_empty() || token.len() > 256 {
            return Err(Error::Unauthorized);
        }
        let id = session_id(token);
        if id.len() != 64 {
            return Err(Error::Unauthorized);
        }
        // Lock the session row before resolving the actor so every held proof
        // follows the canonical `sessions -> users/user_desks/companies` order.
        client
            .query_opt(
                "SELECT id FROM sessions WHERE id=$1 AND expires_at>clock_timestamp() FOR KEY SHARE",
                &[&id],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        self.resolve_id(client, &id, false, AccountKind::Staff)
            .await
    }
    /// Checks the live browser session sealed in the scope.
    pub async fn check_current(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<()> {
        self.current(client, scope, false).await
    }

    /// Holds the live browser session against revocation until the transaction ends.
    pub async fn hold_current(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
    ) -> Result<()> {
        self.current(tx, scope, true).await
    }

    async fn current(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        hold: bool,
    ) -> Result<()> {
        let fingerprint = scope
            .browser_session_fingerprint()
            .ok_or(Error::Unauthorized)?;
        if scope.impersonator().is_some()
            || scope.agent().is_some()
            || scope.channel() != bilibi_tenancy::Channel::Web
        {
            return Err(Error::Unauthorized);
        }
        let idle = self.policy(client).await?.idle_seconds as f64;
        let lock = if hold { " FOR SHARE" } else { "" };
        let sql = format!(
            "SELECT id FROM sessions WHERE id=encode($1,'hex') AND tenant_id=$2 AND user_id=$3
             AND csrf=$4 AND impersonator_id IS NULL AND ended_reason IS NULL
             AND expires_at>clock_timestamp() AND last_activity>clock_timestamp()-make_interval(secs => $5){lock}"
        );
        client
            .query_opt(
                &sql,
                &[
                    &fingerprint,
                    &scope.tenant(),
                    &scope.user(),
                    &scope.csrf,
                    &idle,
                ],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        Ok(())
    }
    /// Call only for authenticated HTTP navigation or accepted user activity.
    /// The conditional update cannot revive an idle or absolutely expired session.
    pub async fn activity(
        &self,
        client: &(impl GenericClient + Sync),
        token: &str,
    ) -> Result<Scope> {
        self.resolve(client, token, true, AccountKind::Staff).await
    }
    /// Renews activity for a session whose scope was already proven in the
    /// same unit of work, without re-verifying the account facets.
    /// Still enforces expiry, idle timeout, CSRF, impersonator match, and
    /// clears a stale chosen company if it no longer matches `scope`.
    pub async fn touch(
        &self,
        client: &(impl GenericClient + Sync),
        token: &str,
        scope: &Scope,
    ) -> Result<()> {
        if token.is_empty() || token.len() > 256 {
            return Err(Error::Unauthorized);
        }
        let id = session_id(token);
        if id.len() != 64 {
            return Err(Error::Unauthorized);
        }
        let policy = self.policy(client).await?;
        let row = client
            .query_opt(
                "WITH valid AS MATERIALIZED (SELECT id,last_activity,company_id FROM sessions WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND csrf=$4 AND impersonator_id IS NOT DISTINCT FROM $5 AND expires_at>now() AND last_activity>now()-make_interval(secs => $6::double precision) FOR UPDATE), touched AS (UPDATE sessions s SET last_activity=now() FROM valid v WHERE s.id=v.id AND v.last_activity<now()-make_interval(secs => $7::double precision) RETURNING s.id) SELECT company_id FROM valid",
                &[
                    &id,
                    &scope.tenant(),
                    &scope.user(),
                    &scope.csrf,
                    &scope.impersonator().map(|operator| operator.user()),
                    &(policy.idle_seconds as f64),
                    &(policy.touch_seconds as f64),
                ],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        let chosen: Option<i64> = row.get(0);
        if chosen.is_some() && scope.chosen_company().map(|id| id.get()) != chosen {
            let resolved = self
                .resolve_id(client, &id, true, scope.actor().kind())
                .await?;
            if resolved.current_company() != scope.current_company() {
                return Err(Error::Unauthorized);
            }
        }
        Ok(())
    }
    /// Re-proves a staff session and returns the immutable authority recorded
    /// at admission. Callers use this before portable identity changes or a
    /// cross-tenant entry; they never infer authority from the active tenant.
    pub async fn activity_with_authority(
        &self,
        client: &(impl GenericClient + Sync),
        token: &str,
    ) -> Result<(Scope, AuthenticationAuthority)> {
        let scope = self.activity(client, token).await?;
        let row = client
            .query_opt(
                "SELECT authentication_authority,authentication_tenant_id,authentication_provider_id,authentication_company_id FROM sessions WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND csrf=$4",
                &[&session_id(token), &scope.tenant(), &scope.user(), &scope.csrf],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        let authority =
            AuthenticationAuthority::from_stored(row.get(0), row.get(1), row.get(2), row.get(3))?;
        if !authority.admits_tenant(scope.tenant()) {
            return Err(Error::Unauthorized);
        }
        Ok((scope, authority))
    }
    /// Requires that this sealed browser scope came from portable identity
    /// proof. Tenant SSO may satisfy tenant policy but never authorizes a
    /// change to the shared password, email or factors.
    pub async fn require_portable_authority(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<()> {
        if scope.impersonator().is_some() || scope.agent().is_some() || scope.principal().is_some()
        {
            return Err(Error::Forbidden);
        }
        let fingerprint = scope
            .browser_session_fingerprint()
            .ok_or(Error::Forbidden)?;
        let idle = self.policy(client).await?.idle_seconds as f64;
        if client
            .query_opt(
                "SELECT id FROM sessions WHERE id=encode($1,'hex') AND tenant_id=$2 AND user_id=$3
                 AND csrf=$4 AND impersonator_id IS NULL AND ended_reason IS NULL
                 AND authentication_authority='portable' AND expires_at>clock_timestamp()
                 AND last_activity>clock_timestamp()-make_interval(secs => $5) FOR SHARE",
                &[
                    &fingerprint,
                    &scope.tenant(),
                    &scope.user(),
                    &scope.csrf,
                    &idle,
                ],
            )
            .await?
            .is_none()
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
    /// [`Self::activity`] for a customer's portal session.
    pub async fn activity_portal(
        &self,
        client: &(impl GenericClient + Sync),
        token: &str,
    ) -> Result<Scope> {
        self.resolve(client, token, true, AccountKind::Customer)
            .await
    }
    /// How many active sessions exist right now, platform-wide: the store is
    /// not tenant-owned, and the dashboard asks the operational question.
    pub async fn count(&self, client: &(impl GenericClient + Sync)) -> Result<i64> {
        Ok(self.active_summary(client).await?.0)
    }
    /// One bounded page of payload-free metadata for active sessions,
    /// platform-global like `count`. Search matches the address, place or
    /// user agent. SQL identifiers come from the list definition.
    pub async fn list(
        &self,
        client: &(impl GenericClient + Sync),
        query: &ListQuery,
    ) -> Result<ListPage> {
        if query.page == 0 || !PAGE_SIZES.contains(&query.page_size) {
            return Err(Error::Invalid);
        }
        let search = match query.search.as_deref().map(str::trim) {
            Some(text) if text.chars().count() > MAX_SEARCH => return Err(Error::Invalid),
            Some(text) if !text.is_empty() => Some(format!("%{}%", like_escape(text))),
            _ => None,
        };
        let idle = self.policy(client).await?.idle_seconds as f64;
        let filter = "ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $2::double precision) AND ($1::text IS NULL OR ip_address ILIKE $1 OR place ILIKE $1 OR user_agent ILIKE $1)";
        let total: i64 = client
            .query_one(
                &format!("SELECT count(*) FROM sessions WHERE {filter}"),
                &[&search, &idle],
            )
            .await?
            .get(0);
        let Some(offset) = (query.page - 1)
            .checked_mul(query.page_size)
            .and_then(|offset| i64::try_from(offset).ok())
            .filter(|&offset| offset < total)
        else {
            return Ok(ListPage {
                entries: Vec::new(),
                total_entries: total as u64,
            });
        };
        let order = match (query.sort_by, query.descending) {
            (SortBy::LastActivity, true) => "last_activity DESC, id ASC",
            (SortBy::LastActivity, false) => "last_activity ASC, id ASC",
            (SortBy::UserId, true) => "user_id DESC, id ASC",
            (SortBy::UserId, false) => "user_id ASC, id ASC",
            (SortBy::IpAddress, true) => "ip_address DESC NULLS LAST, id ASC",
            (SortBy::IpAddress, false) => "ip_address ASC NULLS LAST, id ASC",
            (SortBy::UserAgent, true) => "user_agent DESC NULLS LAST, id ASC",
            (SortBy::UserAgent, false) => "user_agent ASC NULLS LAST, id ASC",
        };
        let sql = format!(
            "SELECT id,tenant_id,user_id,ip_address,place,user_agent,floor(extract(epoch FROM now()-last_activity))::bigint FROM sessions WHERE {filter} ORDER BY {order} LIMIT $3 OFFSET $4"
        );
        let limit = query.page_size as i64;
        let rows = client
            .query(&sql, &[&search, &idle, &limit, &offset])
            .await?;
        Ok(ListPage {
            entries: rows
                .iter()
                .map(|row| Summary {
                    id: row.get(0),
                    tenant: row.get(1),
                    user_id: row.get(2),
                    ip_address: row.get(3),
                    place: row.get(4),
                    user_agent: row.get(5),
                    idle_seconds: row.get::<_, i64>(6).max(0),
                })
                .collect(),
            total_entries: total as u64,
        })
    }
    /// Moves a live session to another identity inside the caller's
    /// transaction: the impersonation switch, both ways. The row must still be
    /// valid and still hold `from`, so a stale or replayed switch (the
    /// session already moved, ended or expired) is `Conflict` and changes
    /// nothing. The CSRF secret is rotated, so every form, method link and
    /// live socket issued to the old identity is refused from now on.
    /// The company choice does not travel: entering an impersonation resolves
    /// the viewed account's remembered or first valid desk and parks the
    /// operator's choice beside the row. Leaving restores the operator's
    /// choice, so each identity keeps its own workplace.
    /// Returns the new CSRF secret. Nothing is announced: the host's live
    /// sockets bind the secret they were opened with and reload once it moves.
    pub async fn switch(
        &self,
        sql: &(impl GenericClient + Sync),
        token: &str,
        tenant: i64,
        from: Holder,
        to: Holder,
    ) -> Result<String> {
        if token.is_empty()
            || tenant <= 0
            || [from, to].iter().any(|holder| {
                holder.user <= 0
                    || holder
                        .impersonator
                        .is_some_and(|id| id <= 0 || id == holder.user)
            })
        {
            return Err(Error::Invalid);
        }
        let policy = self.policy(sql).await?;
        let csrf = uuid::Uuid::new_v4().simple().to_string();
        let company = match to.impersonator {
            Some(_) => self
                .authentication
                .authenticate_session(sql, tenant, to.user, to.impersonator, None, csrf.clone())
                .await?
                .current_company()
                .map(|company| company.get()),
            None => None,
        };
        let moved = sql
            .query_opt(
                "UPDATE sessions SET held_company_id=CASE WHEN $6::bigint IS NULL THEN NULL WHEN $4::bigint IS NULL THEN company_id ELSE held_company_id END,company_id=CASE WHEN $6::bigint IS NULL THEN held_company_id ELSE $9 END,user_id=$5,impersonator_id=$6,csrf=$7,last_activity=now(),stepped_up_at=NULL,step_up_used_at=NULL,step_up_spent_at=NULL WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND impersonator_id IS NOT DISTINCT FROM $4 AND expires_at>now() AND last_activity>now()-make_interval(secs => $8::double precision) RETURNING id",
                &[&session_id(token), &tenant, &from.user, &from.impersonator, &to.user, &to.impersonator, &csrf, &(policy.idle_seconds as f64), &company],
            )
            .await?;
        moved.map(|_| csrf).ok_or(Error::Conflict)
    }
    /// Resolves the effective desk after locking the session so overlapping
    /// submissions compare against the choice committed by the previous switch.
    pub async fn lock_company_choice(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
    ) -> Result<Scope> {
        let fingerprint = scope
            .browser_session_fingerprint()
            .ok_or(Error::Unauthorized)?;
        let row = tx
            .query_opt(
                "SELECT id FROM sessions WHERE id=encode($1,'hex') AND tenant_id=$2 AND user_id=$3
                 AND csrf=$4 AND ended_reason IS NULL FOR NO KEY UPDATE",
                &[&fingerprint, &scope.tenant(), &scope.user(), &scope.csrf],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        let id: String = row.get(0);
        self.resolve_id(tx, &id, false, AccountKind::Staff).await
    }
    /// Records the company the signed-in session works in from now on
    /// (`Scope::current_company`), or `None` when no desk is selected. The
    /// caller (Core User) proved the desk and audits the switch on the same
    /// transaction; the session is named by the proof Tenancy sealed, never a
    /// token. A session that no longer exists or already moved is `Conflict`.
    pub async fn choose_company(
        &self,
        sql: &impl GenericClient,
        scope: &Scope,
        company: Option<i64>,
    ) -> Result<()> {
        if company.is_some_and(|id| id <= 0) {
            return Err(Error::Invalid);
        }
        let updated = sql
            .execute(
                "UPDATE sessions SET company_id=$4 WHERE tenant_id=$1 AND user_id=$2 AND csrf=$3 AND expires_at>now()",
                &[&scope.tenant(), &scope.user(), &scope.csrf, &company],
            )
            .await?;
        if updated == 0 {
            return Err(Error::Conflict);
        }
        Ok(())
    }
    /// Pins an unset `sessions.company_id` to the company the session is
    /// already working in (`Scope::current_company`), so adding a higher-ranked
    /// desk (for example the primary company, or an active one while working in
    /// an archived one) does not silently switch the session's workplace or
    /// trip the reviewed write's identity binding.
    pub async fn pin_default_company(
        &self,
        sql: &impl GenericClient,
        scope: &Scope,
        company: i64,
    ) -> Result<()> {
        if company <= 0 {
            return Err(Error::Invalid);
        }
        sql.execute(
            "UPDATE sessions SET company_id=$4 WHERE tenant_id=$1 AND user_id=$2 AND csrf=$3 AND company_id IS NULL AND expires_at>now()",
            &[&scope.tenant(), &scope.user(), &scope.csrf, &company],
        )
        .await?;
        Ok(())
    }
    /// Records that the signed-in session just passed a step-up check,
    /// inside the caller's transaction (the verification that proved it).
    /// The session is named by the proof Tenancy sealed, never a token; an
    /// impersonated session is refused, since the check proves the person
    /// behind the account and an operator is not the account's holder.
    pub async fn step_up(&self, sql: &impl GenericClient, scope: &Scope) -> Result<()> {
        self.record_step_up(sql, scope, false).await
    }
    /// [`Self::step_up`] for a code that an action already used (an inline
    /// form): the window opens, and the check counts as spent, so it cannot
    /// also cover an "ask every time" action
    /// ([`Self::spend_fresh_step_up`]).
    pub async fn step_up_spent(&self, sql: &impl GenericClient, scope: &Scope) -> Result<()> {
        self.record_step_up(sql, scope, true).await
    }
    async fn record_step_up(
        &self,
        sql: &impl GenericClient,
        scope: &Scope,
        spent: bool,
    ) -> Result<()> {
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden);
        }
        let updated = sql
            .execute(
                "UPDATE sessions SET stepped_up_at=now(),step_up_used_at=now(),step_up_spent_at=CASE WHEN $4 THEN now() END WHERE tenant_id=$1 AND user_id=$2 AND csrf=$3 AND impersonator_id IS NULL AND expires_at>now()",
                &[&scope.tenant(), &scope.user(), &scope.csrf, &spent],
            )
            .await?;
        if updated != 1 {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }
    /// The signed-in session's step-up window: whether a check exists, is
    /// within `cap_seconds` (absolute, from the check) and its last covered
    /// action within `window_seconds` (sliding). With `extend`, a holding
    /// window restarts from now, so continued use keeps it open to the cap.
    pub async fn step_up_window(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        window_seconds: i64,
        cap_seconds: i64,
        extend: bool,
    ) -> Result<StepUpWindow> {
        if window_seconds <= 0 || cap_seconds <= 0 {
            return Err(Error::Invalid);
        }
        let agent = scope.agent();
        let fingerprint = agent.and_then(|agent| agent.browser_session_fingerprint());
        let is_agent = agent.is_some();
        let idle = self.policy(client).await?.idle_seconds as f64;
        let row = client
            .query_opt(
                "SELECT stepped_up_at IS NOT NULL, stepped_up_at>now()-make_interval(secs => $5::double precision), step_up_used_at>now()-make_interval(secs => $4::double precision) FROM sessions WHERE tenant_id=$1 AND user_id=$2 AND ((NOT $7 AND csrf=$3) OR ($7 AND sha256(convert_to(id,'UTF8'))=$6)) AND impersonator_id IS NULL AND ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $8::double precision)",
                &[&scope.tenant(), &scope.user(), &scope.csrf, &(window_seconds as f64), &(cap_seconds as f64), &fingerprint, &is_agent, &idle],
            )
            .await?;
        let window = row.map_or(StepUpWindow::default(), |row| StepUpWindow {
            checked: row.get(0),
            within_cap: row.get::<_, Option<bool>>(1).unwrap_or(false),
            within_window: row.get::<_, Option<bool>>(2).unwrap_or(false),
        });
        if extend && window.holds() {
            client
                .execute(
                    "UPDATE sessions SET step_up_used_at=now() WHERE tenant_id=$1 AND user_id=$2 AND ((NOT $5 AND csrf=$3) OR ($5 AND sha256(convert_to(id,'UTF8'))=$4)) AND impersonator_id IS NULL AND ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $6::double precision)",
                    &[&scope.tenant(), &scope.user(), &scope.csrf, &fingerprint, &is_agent, &idle],
                )
                .await?;
        }
        Ok(window)
    }
    /// For an "ask every time" action: spends a check made within the last
    /// `fresh_seconds` that no such action used yet. One check, one action.
    pub async fn spend_fresh_step_up(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        fresh_seconds: i64,
        consume: bool,
    ) -> Result<bool> {
        if fresh_seconds <= 0 {
            return Err(Error::Invalid);
        }
        let agent = scope.agent();
        let fingerprint = agent.and_then(|agent| agent.browser_session_fingerprint());
        let is_agent = agent.is_some();
        let idle = self.policy(client).await?.idle_seconds as f64;
        let statement = if consume {
            "UPDATE sessions SET step_up_spent_at=now(),step_up_used_at=now() WHERE tenant_id=$1 AND user_id=$2 AND ((NOT $6 AND csrf=$3) OR ($6 AND sha256(convert_to(id,'UTF8'))=$5)) AND impersonator_id IS NULL AND ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $7::double precision) AND stepped_up_at>now()-make_interval(secs => $4::double precision) AND (step_up_spent_at IS NULL OR step_up_spent_at<stepped_up_at) RETURNING 1"
        } else {
            "SELECT 1 FROM sessions WHERE tenant_id=$1 AND user_id=$2 AND ((NOT $6 AND csrf=$3) OR ($6 AND sha256(convert_to(id,'UTF8'))=$5)) AND impersonator_id IS NULL AND ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $7::double precision) AND stepped_up_at>now()-make_interval(secs => $4::double precision) AND (step_up_spent_at IS NULL OR step_up_spent_at<stepped_up_at)"
        };
        Ok(client
            .query_opt(
                statement,
                &[
                    &scope.tenant(),
                    &scope.user(),
                    &scope.csrf,
                    &(fresh_seconds as f64),
                    &fingerprint,
                    &is_agent,
                    &idle,
                ],
            )
            .await?
            .is_some())
    }
    /// Publishes terminations the caller already committed. Each pair is
    /// `(tenant_id, session_id)` for the session row that ended.
    pub fn announce(&self, ended: Vec<(i64, String)>) {
        for (tenant, id) in ended {
            let _ = self.terminations.send(Terminated {
                id,
                tenant,
                tenant_switch: false,
                signed_out: false,
            });
        }
    }
    /// Closes live pages of the session `token` opened, whose bearer was
    /// rotated while moving tenants. Each page reconnects with the
    /// replacement cookie, and the host resolves its active page against the
    /// new tenant, falling back to `/dashboard` when it is unavailable there.
    /// `tenant` is the tenant that owned the session being replaced.
    pub fn announce_tenant_switch(&self, tenant: i64, token: &str) {
        let _ = self.terminations.send(Terminated {
            id: session_id(token),
            tenant,
            tenant_switch: true,
            signed_out: false,
        });
    }
    /// The host subscribes once per live socket and closes the socket whose
    /// session is announced. A lagged receiver missed announcements; the next
    /// guarded action or refresh still refuses an ended session.
    pub fn subscribe_terminations(&self) -> broadcast::Receiver<Terminated> {
        self.terminations.subscribe()
    }
    async fn resolve(
        &self,
        client: &(impl GenericClient + Sync),
        token: &str,
        activity: bool,
        kind: AccountKind,
    ) -> Result<Scope> {
        if token.is_empty() || token.len() > 256 {
            return Err(Error::Unauthorized);
        }
        self.resolve_id(client, &session_id(token), activity, kind)
            .await
    }
    /// [`Self::resolve`] for a stored id. The session hash Tenancy seals is
    /// the token's SHA-256, which is the id's bytes.
    pub(crate) async fn resolve_id(
        &self,
        client: &(impl GenericClient + Sync),
        id: &str,
        activity: bool,
        kind: AccountKind,
    ) -> Result<Scope> {
        if id.len() != 64 {
            return Err(Error::Unauthorized);
        }
        let policy = self.policy(client).await?;
        let row = client.query_opt("SELECT tenant_id,user_id,csrf,impersonator_id,company_id,decode(id,'hex') FROM sessions WHERE id=$1 AND expires_at>now() AND last_activity>now()-make_interval(secs => $2::double precision)", &[&id, &(policy.idle_seconds as f64)]).await?.ok_or(Error::Unauthorized)?;
        let chosen: Option<i64> = row.get(4);
        let session_hash: Vec<u8> = row.get(5);
        let scope = self
            .authentication
            .authenticate_browser_session(
                client,
                row.get(0),
                row.get(1),
                row.get(3),
                chosen,
                BrowserSessionEvidence::new(row.get(2), &session_hash[..]),
            )
            .await?;
        // The host's kind check (ADR 16): a token is honoured only for the
        // audience its cookie serves.
        if scope.actor().kind() != kind {
            return Err(Error::Unauthorized);
        }
        if activity {
            // A chosen company the account no longer reaches (desk removed,
            // company archived or company sign-in no longer satisfied) is
            // forgotten, so it cannot return unasked. This request already
            // uses the remembered or first valid desk, or no desk.
            if chosen.is_some() && scope.chosen_company().map(|id| id.get()) != chosen {
                client
                    .execute(
                        "UPDATE sessions SET company_id=NULL WHERE id=$1 AND company_id=$2",
                        &[&id, &chosen],
                    )
                    .await?;
            }
            // Lock the valid row, even when renewal is throttled. The UPDATE
            // executes only when due; a revoked/expired row cannot be revived.
            let touched = client.query_opt("WITH valid AS MATERIALIZED (SELECT id,last_activity FROM sessions WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND expires_at>now() AND last_activity>now()-make_interval(secs => $4::double precision) FOR UPDATE), touched AS (UPDATE sessions s SET last_activity=now() FROM valid v WHERE s.id=v.id AND v.last_activity<now()-make_interval(secs => $5::double precision) RETURNING s.id) SELECT id FROM valid", &[&id,&scope.tenant(),&scope.user(),&(policy.idle_seconds as f64),&(policy.touch_seconds as f64)]).await?;
            if touched.is_none() {
                return Err(Error::Unauthorized);
            }
        }
        Ok(scope)
    }
}
fn like_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}
inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/session", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/table_columns", "base/module_registry", "base/database", "base/tenancy", "base/settings", "base/authz", "base/step_up", "base/queue", "base/schedule", "base/datetime", "base/locale", "base/ui", "base/menu", "base/dashboard", "base/principal_directory", "base/personal_data"],
        migrations: &[
            ("base-session-001-client", include_str!("../migrations/001-client.sql")),
            ("base-session-002-impersonation", include_str!("../migrations/002-impersonation.sql")),
            ("base-session-003-step-up", include_str!("../migrations/003-step-up.sql")),
            ("base-session-004-company", include_str!("../migrations/004-company.sql")),
            ("base-session-005-signed-in-at", include_str!("../migrations/005-signed-in-at.sql")),
            ("base-session-006-sign-in-history", include_str!("../migrations/006-sign-in-history.sql")),
            ("base-session-007-sign-in-devices", include_str!("../migrations/007-sign-in-devices.sql")),
            ("base-session-008-ended-reason", include_str!("../migrations/008-ended-reason.sql")),
            ("base-session-009-token-digest", include_str!("../migrations/009-token-digest.sql")),
            ("base-session-010-sign-in-place", include_str!("../migrations/010-sign-in-place.sql")),
            ("base-session-011-authentication-authority", include_str!("../migrations/011-authentication-authority.sql")),
            ("base-session-012-session-lookup", include_str!("../migrations/012-session-lookup.sql")),
        ],
        services: &[
            bilibi_module_registry::Service { id: "base/session.sessions", factory: |services| Ok(Arc::new(Sessions::new(services.get("base/tenancy.authentication")?, services.get("base/settings.store")?).with_factors(services.get(bilibi_step_up::SERVICE)?))) },
            bilibi_module_registry::Service { id: "base/session.expiry", factory: |services| Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(expiry::Expiry {
                schedule: services.get("base/schedule.store")?,
                sessions: services.get("base/session.sessions")?,

                boundary: services.get("base/database.mutations")?,
            })))) },
        ],
    }
}

// Core User binds the session-ended notice; no session may end without one.
inventory::submit! { bilibi_module_registry::Ready { module: "base/session", check: |services| services.get::<Sessions>("base/session.sessions")?.notice_ready() } }
