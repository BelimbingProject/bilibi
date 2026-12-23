//! The step-up facade (`base/step_up.gate`): an owner calls
//! [`StepUp::require`] with its declared operation key and the target it is
//! about to change, and gets `Ok` or `Error::StepUpRequired`. Which proof
//! counts is decided here per channel; how a person is checked belongs to the
//! bound [`Provider`], so this contract knows nothing of codes or apps.
use crate::{
    declaration::{Operation, OPERATIONS},
    policy::{self, Mode},
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Change, Db, Error, Independent, MutationTransaction, Result};
use bilibi_module_registry::Catalog;
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Channel, ProofClient, ProofFuture, ReadClient, Scope};
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock, RwLock,
    },
};

/// What a presented code is being spent on; the provider may record it.
pub struct Purpose<'a> {
    pub operation: &'a str,
    pub target: &'a str,
    pub channel: Channel,
    /// An inline browser form. Accepting the code opens the session window.
    pub opens_window: bool,
}

/// What a provider says about a presented code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Spent {
    /// Valid, the account holder's own, and now used: it proves nothing else.
    Accepted,
    /// Wrong, expired or already used.
    Rejected,
    /// The holder's checks are locked after repeated failures.
    Locked,
    /// The holder has no confirmed second factor.
    NotEnrolled,
}

/// The browser session's own proof (the session row is the provider's to
/// read: Base Session sits above this module).
#[derive(Clone, Copy, Debug)]
pub enum SessionProof {
    /// A check within the cap whose last covered action is within the
    /// window; `extend` restarts the window from now.
    Window {
        window_seconds: i64,
        cap_seconds: i64,
        extend: bool,
    },
    /// A check within `seconds` that no "ask every time" action used yet;
    /// using it spends it.
    Fresh { seconds: i64, consume: bool },
}

/// What a window looked like when asked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowState {
    Holds,
    /// No check yet (or none left for an "ask every time" action).
    None,
    /// The sliding window ran out.
    Expired,
    /// The absolute cap from the check was reached.
    Capped,
}
impl WindowState {
    pub fn from_flags(checked: bool, within_cap: bool, within_window: bool) -> Self {
        match (checked, within_cap, within_window) {
            (false, _, _) => Self::None,
            (true, false, _) => Self::Capped,
            (true, true, false) => Self::Expired,
            (true, true, true) => Self::Holds,
        }
    }
}

/// A trusted account within the caller's tenant. Constructed by StepUp from
/// a sealed scope or the owning mutation's context, never from request tenant IDs.
#[derive(Clone, Copy)]
pub struct FactorAccount {
    tenant: i64,
    user: i64,
    company: Option<i64>,
}
impl FactorAccount {
    pub fn tenant(self) -> i64 {
        self.tenant
    }
    pub fn user(self) -> i64 {
        self.user
    }
    pub fn company(self) -> Option<i64> {
        self.company
    }
}

/// Account-wide factor cleanup. Revocation clears pending challenges/proofs,
/// while reset and deletion also remove enrollment (including pending setup).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Revoke,
    Reset,
    Delete,
}

/// A method's stable identity and human-facing label. IDs must be namespaced
/// (`core.user.authenticator`, for example); registration rejects duplicates.
#[derive(Clone, Copy)]
pub struct Method {
    pub id: &'static str,
    pub label: &'static str,
    pub code_length: usize,
    pub numeric: bool,
}
impl Method {
    pub const fn new(id: &'static str, label: &'static str) -> Self {
        Self {
            id,
            label,
            code_length: 6,
            numeric: true,
        }
    }
    pub const fn code(mut self, length: usize, numeric: bool) -> Self {
        self.code_length = length;
        self.numeric = numeric;
        self
    }
}

/// Live, read-only presentation of one method. Neither destination starts a
/// challenge: sending/delivering must require an explicit user action.
pub struct MethodChoice {
    pub method: Method,
    pub enrolled: bool,
    pub prompt: String,
    pub setup: String,
}

/// A challenge start result. A provider owns delivery, rate limits and durable
/// challenge state. Destinations must already be masked; never return a secret.
pub struct Challenge {
    pub availability: Availability,
    pub masked_destination: Option<String>,
    pub retry_after_seconds: Option<u64>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Availability {
    Ready,
    Unavailable,
    RetryLater,
}

/// Each second-factor owner registers independently.
/// Reads must have no side effects. All lifecycle writes use the supplied SQL
/// transaction and return every affected record, without committing or fan-out.
pub trait Provider: Send + Sync {
    /// Optional company methods may be absent from presentation until configured.
    /// Default keeps existing method providers source- and behavior-compatible.
    /// This read must never start delivery or grant enrollment.
    fn available<'a>(
        &'a self,
        _sql: &'a dyn ProofClient,
        _account: FactorAccount,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(true) })
    }

    fn portal_routes(&self) -> &'static [&'static str] {
        &[]
    }

    fn enrolled<'a>(
        &'a self,
        sql: &'a dyn ProofClient,
        account: FactorAccount,
    ) -> ProofFuture<'a, bool>;
    fn start<'a>(&'a self, scope: &'a Scope, purpose: Purpose<'a>) -> ProofFuture<'a, Challenge>;
    fn spend<'a>(
        &'a self,
        scope: &'a Scope,
        code: &'a str,
        purpose: Purpose<'a>,
    ) -> ProofFuture<'a, Spent>;
    fn prompt<'a>(&'a self, scope: &'a Scope, back: &'a str) -> ProofFuture<'a, String>;
    fn setup<'a>(&'a self, scope: &'a Scope, back: &'a str) -> ProofFuture<'a, String>;
    fn lifecycle<'a>(
        &'a self,
        sql: &'a tokio_postgres::Transaction<'_>,
        account: FactorAccount,
        event: Lifecycle,
    ) -> ProofFuture<'a, Vec<Change>>;
}

/// The identity/session owner binds shared browser proof separately from
/// factors. A method need not reimplement the installation's session storage.
pub trait SessionProvider: Send + Sync {
    /// Neutral method choice destination supplied by the browser identity owner.
    fn prompt<'a>(&'a self, scope: &'a Scope, back: &'a str) -> ProofFuture<'a, String>;
    fn session<'a>(&'a self, scope: &'a Scope, proof: SessionProof)
        -> ProofFuture<'a, WindowState>;
}

/// One declared operation with its owner module.
pub struct Declared {
    pub operation: &'static Operation,
    pub module: &'static str,
}

/// One operation as the policy page shows it.
pub struct Rule<'a> {
    pub declared: &'a Declared,
    /// What the tenant chose, if anything.
    pub choice: Option<Mode>,
    /// Installation floor: the tenant cannot turn it off.
    pub floor: bool,
    pub effective: Mode,
}

/// The web window as it applies to a tenant, and the installation limits.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub window_minutes: i64,
    pub cap_hours: i64,
    pub window_limit_minutes: i64,
    pub cap_limit_hours: i64,
    /// What the tenant stored (before the installation limits apply).
    pub tenant_window_minutes: i64,
    pub tenant_cap_hours: i64,
    limit_versions: [Option<i64>; 2],
}

impl Window {
    pub fn review_version(&self) -> String {
        let [minutes, hours] = self.limit_versions;
        format!(
            "{}:{}:{}:{}",
            self.tenant_window_minutes,
            self.tenant_cap_hours,
            minutes.unwrap_or_default(),
            hours.unwrap_or_default()
        )
    }
}

/// Stored policy window for a reviewed change.
pub async fn window_snapshot(
    client: &dyn ProofClient,
    scope: &Scope,
    window: Window,
) -> Result<Value> {
    let mut snapshot = json!({
        "tenant_window_minutes": window.tenant_window_minutes,
        "tenant_cap_hours": window.tenant_cap_hours,
        "version": window.review_version(),
    });
    match bilibi_tenancy::prove_owner(client, scope).await {
        Ok(_) => {
            snapshot["window_limit_minutes"] = json!(window.window_limit_minutes);
            snapshot["cap_limit_hours"] = json!(window.cap_limit_hours);
        }
        Err(Error::Forbidden) => {}
        Err(error) => return Err(error),
    }
    Ok(snapshot)
}

/// The installation owner supplies current enforcement policy. Missing binding fails closed.
pub trait Enforcement: Send + Sync {
    /// Read on Step-up's own connection (`client`), which it holds for the
    /// call: a hook never takes a connection of its own (ADR 38).
    fn enforced<'a>(&'a self, client: &'a tokio_postgres::Client) -> ProofFuture<'a, bool>;
}

type Registered = (Method, Arc<dyn Provider>);

pub struct StepUp {
    /// Step-up's own connections (ADR 38): what a check leaves behind must
    /// stay when the caller's write rolls back.
    independent: Arc<Independent>,
    settings: Arc<Settings>,
    operations: BTreeMap<&'static str, Declared>,
    providers: RwLock<BTreeMap<&'static str, Registered>>,
    session_provider: OnceLock<Arc<dyn SessionProvider>>,
    enforcement: OnceLock<Arc<dyn Enforcement>>,
    /// Turned off only by a fixture binary that has no authenticator.
    enforced: AtomicBool,
}

enum Outcome {
    Passed(&'static str),
    Refused(&'static str),
    Failed(&'static str),
}

impl StepUp {
    pub fn new(
        independent: Arc<Independent>,
        settings: Arc<Settings>,
        catalog: &Catalog,
    ) -> bilibi_module_registry::Result<Self> {
        let mut operations = BTreeMap::new();
        for entry in catalog.entries::<Operation>(OPERATIONS)? {
            let operation = entry.get::<Operation>()?;
            operations.insert(
                operation.key,
                Declared {
                    operation,
                    module: entry.provenance.module,
                },
            );
        }
        Ok(Self {
            independent,
            settings,
            operations,
            providers: RwLock::new(BTreeMap::new()),
            session_provider: OnceLock::new(),
            enforcement: OnceLock::new(),
            enforced: AtomicBool::new(true),
        })
    }
    /// Register during service installation. Ordering is by stable method ID;
    /// duplicate IDs refuse boot rather than silently choosing a winner.
    pub fn register(
        &self,
        method: Method,
        provider: Arc<dyn Provider>,
    ) -> bilibi_module_registry::Result<()> {
        let mut providers = self.providers.write().map_err(|_| {
            bilibi_module_registry::RegistryError::Service("step-up registry poisoned".into())
        })?;
        if !(1..=64).contains(&method.code_length)
            || method.id.is_empty()
            || method.id.len() > 120
            || !method.id.contains('.')
            || !method
                .id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
            || method.label.trim().is_empty()
            || method.label.len() > 120
            || method.label.chars().any(char::is_control)
            || providers.contains_key(method.id)
        {
            return Err(bilibi_module_registry::RegistryError::Service(format!(
                "invalid or duplicate step-up method: {}",
                method.id
            )));
        }
        providers.insert(method.id, (method, provider));
        Ok(())
    }
    pub fn portal_factor_routes(&self) -> Result<Vec<&'static str>> {
        Ok(self
            .providers
            .read()
            .map_err(|_| Error::Internal)?
            .values()
            .flat_map(|(_, provider)| provider.portal_routes().iter().copied())
            .collect())
    }

    pub fn bind_session(
        &self,
        provider: Arc<dyn SessionProvider>,
    ) -> bilibi_module_registry::Result<()> {
        self.session_provider.set(provider).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate step-up session provider".into(),
            )
        })
    }
    fn providers(&self) -> Result<Vec<Registered>> {
        Ok(self
            .providers
            .read()
            .map_err(|_| Error::Internal)?
            .values()
            .cloned()
            .collect())
    }
    /// Enrollment is read in the owner's transaction (including another
    /// account's reset). The tenant comes only from that transaction's context.
    pub async fn account_enrolled(&self, tx: &MutationTransaction<'_>, user: i64) -> Result<bool> {
        self.enrolled_in(
            tx.sql(),
            FactorAccount {
                tenant: tx.context().tenant,
                user,
                company: None,
            },
        )
        .await
    }
    async fn enrolled_in(&self, sql: &dyn ProofClient, account: FactorAccount) -> Result<bool> {
        if account.user <= 0 {
            return Err(Error::Invalid);
        }
        for (_, provider) in self.providers()? {
            if provider.enrolled(sql, account).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// Read another account in the scope's tenant, using the caller's read
    /// connection (including an operation preview's read-only transaction).
    pub async fn enrolled_for(
        &self,
        sql: &dyn ProofClient,
        scope: &Scope,
        user: i64,
    ) -> Result<bool> {
        self.enrolled_in(
            sql,
            FactorAccount {
                tenant: scope.tenant(),
                user,
                company: scope.current_company().map(|company| company.get()),
            },
        )
        .await
    }
    /// Fan out in deterministic order inside the owner's mutation boundary.
    /// A marker lets mutate poison failures/cancellation even for a no-op hook.
    pub async fn lifecycle(
        &self,
        tx: &mut MutationTransaction<'_>,
        user: i64,
        event: Lifecycle,
    ) -> Result<()> {
        if user <= 0 {
            return Err(Error::Invalid);
        }
        let account = FactorAccount {
            tenant: tx.context().tenant,
            user,
            company: None,
        };
        let providers = self.providers()?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                for (_, provider) in providers {
                    changes.extend(provider.lifecycle(sql, account, event).await?);
                }
                changes.push(Change {
                    kind: "step_up_lifecycle".into(),
                    id: user,
                    old: json!({}),
                    new: json!({"event": format!("{event:?}").to_lowercase()}),
                });
                Ok(((), changes))
            })
        })
        .await
    }
    /// Step-up's own connection. An owner asks `require` from inside its
    /// write, and what the check leaves behind (a spent code, an opened
    /// window, the audited outcome) must stay when that write rolls back, so
    /// none of it can ride the caller's transaction.
    fn connection(&self) -> Db {
        self.independent.open(
            "step-up is asked from inside the caller's write and keeps its evidence when \
             that write rolls back; each call returns the connection before the next",
        )
    }
    /// The same connection for a check that leaves nothing behind.
    fn reading(&self) -> Db {
        self.independent.open_to_read(
            "step-up is asked while the caller's write holds its connection; this check only reads",
        )
    }
    /// Whether one provider holds an enrollment for the scope's account holder.
    /// The connection is released on return, so a caller may then ask the
    /// provider for destinations that read through its owner's facade.
    async fn provider_enrolled(&self, provider: &dyn Provider, scope: &Scope) -> Result<bool> {
        let unit = self.reading();
        let client = unit.try_get().await?;
        provider
            .enrolled(
                &**client,
                FactorAccount {
                    tenant: scope.tenant(),
                    user: scope.user(),
                    company: scope.current_company().map(|company| company.get()),
                },
            )
            .await
    }
    /// Read-only destinations and enrollment, refreshed on every call.
    pub async fn methods(&self, scope: &Scope, back: &str) -> Result<Vec<MethodChoice>> {
        let scope = acting(scope);
        let mut choices = Vec::new();
        for (method, provider) in self.providers()? {
            let available = {
                let unit = self.reading();
                let client = unit.try_get().await?;
                provider
                    .available(
                        &**client,
                        FactorAccount {
                            tenant: scope.tenant(),
                            user: scope.user(),
                            company: scope.current_company().map(|company| company.get()),
                        },
                    )
                    .await?
            };
            if !available {
                continue;
            }
            let enrolled = self.provider_enrolled(&*provider, scope).await?;
            let prompt = provider.prompt(scope, back).await?;
            let setup = provider.setup(scope, back).await?;
            if !local_destination(&prompt) || !local_destination(&setup) {
                return Err(Error::Invalid);
            }
            choices.push(MethodChoice {
                method,
                enrolled,
                prompt,
                setup,
            });
        }
        Ok(choices)
    }
    /// Explicit delivery/start, never called by presentation checks. The
    /// provider must bind any delivered code to this exact purpose and holder.
    pub async fn start(
        &self,
        scope: &Scope,
        method: &str,
        purpose: Purpose<'_>,
    ) -> Result<Challenge> {
        let scope = acting(scope);
        if scope.impersonator().is_some()
            || purpose.channel != scope.channel()
            || self.declared(purpose.operation).is_none()
        {
            return Err(Error::Forbidden);
        }
        let provider = self
            .providers()?
            .into_iter()
            .find(|(m, _)| m.id == method)
            .ok_or(Error::Invalid)?
            .1;
        if !self.provider_enrolled(&*provider, scope).await? {
            return Ok(Challenge {
                availability: Availability::Unavailable,
                masked_destination: None,
                retry_after_seconds: None,
            });
        }
        provider.start(scope, purpose).await
    }
    /// Consume one method's proof without consulting a session window or
    /// skipping an explicitly pending authentication when policy changes.
    /// The identity owner keeps the pending credential sealed and supplies a
    /// fresh account scope internally; this does not admit a session.
    pub async fn verify(
        &self,
        scope: &Scope,
        method: &str,
        code: &str,
        purpose: Purpose<'_>,
    ) -> Result<Spent> {
        let scope = acting(scope);
        if scope.impersonator().is_some() || purpose.channel != scope.channel() || code.len() > 256
        {
            return Err(Error::Forbidden);
        }
        let declared = self.declared(purpose.operation).ok_or(Error::Invalid)?;
        let provider = self
            .providers()?
            .into_iter()
            .find(|(m, _)| m.id == method)
            .ok_or(Error::Invalid)?
            .1;
        let spent = if self.provider_enrolled(&*provider, scope).await? {
            provider
                .spend(
                    scope,
                    code,
                    Purpose {
                        operation: purpose.operation,
                        target: purpose.target,
                        channel: purpose.channel,
                        opens_window: false,
                    },
                )
                .await?
        } else {
            Spent::NotEnrolled
        };
        let outcome = match spent {
            Spent::Accepted => Outcome::Passed("fresh_code"),
            Spent::Rejected => Outcome::Failed("invalid_code"),
            Spent::Locked => Outcome::Failed("locked"),
            Spent::NotEnrolled => Outcome::Refused("not_enrolled"),
        };
        self.audit(scope, declared, purpose.target, Mode::EveryTime, &outcome)
            .await?;
        Ok(spent)
    }
    /// Bind once to the installation's live policy, never a process-local role cache.
    pub fn bind_enforcement(
        &self,
        policy: Arc<dyn Enforcement>,
    ) -> bilibi_module_registry::Result<()> {
        self.enforcement.set(policy).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate step-up enforcement policy".into(),
            )
        })
    }
    /// For a fixture binary that installs its own services and enrolls no
    /// authenticator; the host never calls it, the stored role decides there.
    pub fn set_enforced(&self, enforced: bool) {
        self.enforced.store(enforced, Ordering::SeqCst);
    }
    async fn enforced(&self) -> Result<bool> {
        if !self.enforced.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match self.enforcement.get() {
            Some(policy) => {
                let unit = self.reading();
                let client = unit.try_get().await?;
                policy.enforced(client).await
            }
            None => Ok(true),
        }
    }
    pub fn declared(&self, key: &str) -> Option<&Declared> {
        self.operations.get(key)
    }
    /// The bound provider's live enrollment state for this account holder.
    /// Presentation only: mutations still call `require` or `require_code`.
    pub async fn enrolled(&self, scope: &Scope) -> Result<bool> {
        let scope = acting(scope);
        Ok(!self.enrolled_registered(scope).await?.is_empty())
    }
    /// The methods the account holder is enrolled in, with no presentation
    /// reads: what a protected form needs to take a code, whatever a method's
    /// destinations do.
    pub async fn enrolled_methods(&self, scope: &Scope) -> Result<Vec<Method>> {
        let scope = acting(scope);
        Ok(self
            .enrolled_registered(scope)
            .await?
            .into_iter()
            .map(|(method, _)| method)
            .collect())
    }
    async fn enrolled_registered(&self, scope: &Scope) -> Result<Vec<Registered>> {
        let mut enrolled = Vec::new();
        for registered in self.providers()? {
            if self.provider_enrolled(&*registered.1, scope).await? {
                enrolled.push(registered);
            }
        }
        Ok(enrolled)
    }
    /// Whether policy currently protects an operation, without spending proof.
    /// Used to explain protected fields before a person changes them.
    pub async fn required(&self, scope: &Scope, key: &str) -> Result<bool> {
        let scope = acting(scope);
        let declared = self.operations.get(key).ok_or(Error::Invalid)?;
        Ok(declared.operation.always
            || (self.enforced().await? && self.mode(scope, declared).await? != Mode::Off))
    }
    /// Whether each action of `key` needs a check of its own: declared
    /// `always`, or the tenant chose "ask every time".
    pub(crate) async fn asks_every_time(&self, scope: &Scope, key: &str) -> Result<bool> {
        let scope = acting(scope);
        let declared = self.declared(key).ok_or(Error::Internal)?;
        Ok(declared.operation.always || self.mode(scope, declared).await? == Mode::EveryTime)
    }
    /// The operation declared to guard changes to setting `key`, if any.
    pub fn guarding_setting(&self, key: &str) -> Option<&Declared> {
        self.operations
            .values()
            .find(|declared| declared.operation.setting == Some(key))
    }
    /// Every declared operation, ordered by module then label.
    pub fn catalog(&self) -> Vec<&Declared> {
        let mut all: Vec<_> = self.operations.values().collect();
        all.sort_by(|a, b| (a.module, a.operation.label).cmp(&(b.module, b.operation.label)));
        all
    }

    /// The step-up check of one operation on one target. `Ok` when the
    /// tenant's policy leaves it off, enforcement is off (development), or a
    /// proof for this channel holds; otherwise `Error::StepUpRequired`. An
    /// operation declared `always` skips the first two: it needs a fresh
    /// check on every action, on every deployment. Every
    /// check that applies is audited (`step_up.passed`, `.refused`, `.failed`)
    /// with the operation, target, channel and actor, never a code.
    pub async fn require(&self, scope: &Scope, key: &str, target: &str) -> Result<()> {
        let scope = acting(scope);
        let declared = self.declared(key).ok_or(Error::Internal)?;
        let mode = if declared.operation.always {
            // Declared `always`: a fresh code on every action, even where
            // enforcement is off (development) and whatever the tenant chose.
            Mode::EveryTime
        } else {
            if !self.enforced().await? {
                return Ok(());
            }
            let mode = self.mode(scope, declared).await?;
            if mode == Mode::Off {
                return Ok(());
            }
            mode
        };
        // Each of those reads returned its connection. The window read does
        // the same, before proof consumption opens one of its own.
        let window = self.window(scope).await?;
        self.conclude(scope, declared, target, mode, window).await
    }

    /// [`Self::require`] reading the live mode and window on `client`. A plan
    /// step uses the caller's locked transaction, so it sees an earlier step's
    /// uncommitted policy. The caller must not already hold Step-up's own
    /// connection: proof consumption and the audited outcome each take that
    /// connection in turn and remain when the caller's write rolls back.
    pub async fn require_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        key: &str,
        target: &str,
    ) -> Result<()> {
        let scope = acting(scope);
        let declared = self.declared(key).ok_or(Error::Internal)?;
        let mode = if declared.operation.always {
            Mode::EveryTime
        } else {
            // Enforcement reads on its own connection and returns it before
            // the mode and window reads below, and before proof consumption.
            if !self.enforced().await? {
                return Ok(());
            }
            let (choices, floors) = self.stored_on(client, scope).await?;
            let mode = effective(declared, &choices, &floors).1;
            if mode == Mode::Off {
                return Ok(());
            }
            mode
        };
        let window = self.window_on(client, scope).await?;
        self.conclude(scope, declared, target, mode, window).await
    }

    async fn conclude(
        &self,
        scope: &Scope,
        declared: &Declared,
        target: &str,
        mode: Mode,
        window: Window,
    ) -> Result<()> {
        let outcome = self
            .check(scope, declared, target, mode, true, Some(window))
            .await?;
        self.audit(scope, declared, target, mode, &outcome).await?;
        match outcome {
            Outcome::Passed(_) => Ok(()),
            Outcome::Refused(reason) | Outcome::Failed(reason) => Err(Error::StepUpRequired {
                operation: declared.operation.key,
                reason,
            }),
        }
    }

    /// Human-readable label of a declared operation, for browser confirmation screens.
    pub fn operation_label(&self, key: &str) -> Option<&'static str> {
        self.declared(key).map(|declared| declared.operation.label)
    }

    pub fn confirmation_target(&self, key: &str) -> Option<(&'static str, &'static str)> {
        self.declared(key)?.operation.agent_target
    }

    /// For an `always` operation whose confirmation form takes a code itself.
    /// A recent browser check (including enrollment) cannot replace that code.
    /// Missing codes are audited refusals; presented codes use the normal gate.
    pub async fn require_code(&self, scope: &Scope, key: &str, target: &str) -> Result<()> {
        let scope = acting(scope);
        let declared = self.declared(key).ok_or(Error::Internal)?;
        if !declared.operation.always {
            return Err(Error::Invalid);
        }
        if scope.step_up_code().is_none() {
            let reason = if scope.impersonator().is_some() {
                "impersonating"
            } else if !self.providers()?.is_empty() {
                if self.enrolled(scope).await? {
                    "code_required"
                } else {
                    "not_enrolled"
                }
            } else {
                "unavailable"
            };
            self.audit(
                scope,
                declared,
                target,
                Mode::EveryTime,
                &Outcome::Refused(reason),
            )
            .await?;
            return Err(Error::StepUpRequired {
                operation: declared.operation.key,
                reason,
            });
        }
        self.require(scope, key, target).await
    }

    /// Confirms a step-up operation for an AI connection from a browser
    /// confirmation page (`/ai/confirm/{id}`): requires and spends a fresh 2FA
    /// code, records a single-use 5-minute fresh check for `key` (and `target`
    /// when `confirm_target` is declared), opens the connection's sliding
    /// step-up window when the operation is not `confirm_target`, and commits
    /// the step-up success audit row on `tx`.
    pub async fn confirm_for_connection(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        connection: i64,
        key: &str,
        target: &str,
    ) -> Result<()> {
        if connection <= 0 {
            return Err(Error::Invalid);
        }
        let declared = self.declared(key).ok_or(Error::Internal)?;
        let fresh_target = if declared.operation.agent_target.is_some() {
            if scope.agent().is_some()
                || scope.principal().is_some()
                || !target
                    .parse::<i64>()
                    .is_ok_and(|id| id > 0 && id.to_string() == target)
            {
                return Err(Error::Invalid);
            }
            Some(target)
        } else {
            None
        };
        let outcome = if scope.step_up_code().is_none() {
            let reason = if scope.impersonator().is_some() {
                "impersonating"
            } else if !self.providers()?.is_empty() {
                if self.enrolled(scope).await? {
                    "code_required"
                } else {
                    "not_enrolled"
                }
            } else {
                "unavailable"
            };
            Outcome::Refused(reason)
        } else {
            self.check(scope, declared, target, Mode::EveryTime, true, None)
                .await?
        };
        if matches!(outcome, Outcome::Passed(_)) {
            Self::write_agent_window(
                tx,
                scope,
                connection,
                Some((declared.operation.key, fresh_target)),
            )
            .await?;
            let target_passed = Outcome::Passed("target_code");
            let audit_outcome = if fresh_target.is_some() {
                &target_passed
            } else {
                &outcome
            };
            self.audit_on(
                tx,
                scope,
                Some(connection),
                declared,
                target,
                Mode::EveryTime,
                audit_outcome,
            )
            .await?;
        } else {
            self.audit_for_connection(
                scope,
                Some(connection),
                declared,
                target,
                Mode::EveryTime,
                &outcome,
            )
            .await?;
        }
        match outcome {
            Outcome::Passed(_) => Ok(()),
            Outcome::Refused(reason) | Outcome::Failed(reason) => Err(Error::StepUpRequired {
                operation: declared.operation.key,
                reason,
            }),
        }
    }

    /// Whether the web session's proof still covers `key`, without using it
    /// or recording anything: for a page that rechecks while open.
    pub async fn holds(&self, scope: &Scope, key: &str) -> Result<bool> {
        self.session_covers(scope, key, false).await
    }

    /// Whether the session's proof would pass the next action of `key`. Unlike
    /// [`Self::holds`], "ask every time" needs a fresh check no action used.
    pub(crate) async fn covers_action(&self, scope: &Scope, key: &str) -> Result<bool> {
        self.session_covers(scope, key, true).await
    }

    async fn session_covers(&self, scope: &Scope, key: &str, action: bool) -> Result<bool> {
        let scope = acting(scope);
        let declared = self.declared(key).ok_or(Error::Internal)?;
        let mode = if declared.operation.always {
            Mode::EveryTime
        } else {
            if !self.enforced().await? {
                return Ok(true);
            }
            match self.mode(scope, declared).await? {
                Mode::Off => return Ok(true),
                mode if action => mode,
                _ => Mode::On,
            }
        };
        Ok(matches!(
            self.check(scope, declared, "", mode, false, None).await?,
            Outcome::Passed(_)
        ))
    }

    /// Where a browser that owes a step-up goes, coming back to `back`.
    pub async fn prompt(&self, scope: &Scope, back: &str) -> Result<String> {
        let scope = acting(scope);
        // Core owns the neutral choice page. With one available method preserve
        // its existing destination; multiple methods never select by boot order.
        let mut methods = self.methods(scope, back).await?;
        if methods.len() == 1 {
            let choice = methods.remove(0);
            return Ok(if choice.enrolled {
                choice.prompt
            } else {
                choice.setup
            });
        }
        self.session_provider
            .get()
            .ok_or(Error::NotFound)?
            .prompt(scope, back)
            .await
    }

    async fn check(
        &self,
        scope: &Scope,
        declared: &Declared,
        target: &str,
        mode: Mode,
        extend: bool,
        window: Option<Window>,
    ) -> Result<Outcome> {
        if scope.impersonator().is_some() {
            return Ok(Outcome::Refused("impersonating"));
        }
        let providers = self.providers()?;
        if providers.is_empty() {
            return Ok(Outcome::Refused("unavailable"));
        }
        if let Some(agent) = scope
            .agent()
            .filter(|_| declared.operation.agent_target.is_some())
        {
            if self.enrolled_registered(scope).await?.is_empty() {
                return Ok(Outcome::Refused("not_enrolled"));
            }
            let state = self
                .consume_agent_fresh(
                    scope,
                    agent.connection(),
                    declared.operation.key,
                    Some(target),
                    extend,
                )
                .await?;
            return Ok(if state == WindowState::Holds {
                Outcome::Passed("fresh_check")
            } else {
                Outcome::Refused("every_time")
            });
        }
        if let Some(code) = scope.step_up_code().filter(|_| extend) {
            // One action may need several checks (a role change and a
            // full-access role): the holder's code covers this whole request.
            if code.accepted() {
                return Ok(Outcome::Passed("request_code"));
            }
            // A qualified proof routes to exactly one method; never try a
            // wrong code against every factor (which multiplies lockouts).
            let qualified = code.expose().split_once(':');
            let selected = if let Some((method, presented)) = qualified {
                providers
                    .iter()
                    .find(|(registered, _)| registered.id == method)
                    .map(|(_, provider)| (provider.clone(), presented))
            } else {
                let enrolled = self.enrolled_registered(scope).await?;
                if enrolled.is_empty() {
                    return Ok(Outcome::Refused("not_enrolled"));
                }
                if enrolled.len() != 1 {
                    return Ok(Outcome::Refused("method_required"));
                }
                Some((enrolled[0].1.clone(), code.expose()))
            };
            let Some((provider, presented)) = selected else {
                return Ok(Outcome::Refused("not_enrolled"));
            };
            let purpose = Purpose {
                operation: declared.operation.key,
                target,
                channel: scope.channel(),
                opens_window: scope.step_up_code().is_some_and(|code| code.opens_window()),
            };
            let spent = provider.spend(scope, presented, purpose).await?;
            if spent == Spent::Accepted {
                code.mark_accepted();
                if let Some(agent) = scope.agent() {
                    self.open_agent_window(scope, agent.connection()).await?;
                }
            }
            return Ok(match spent {
                Spent::Accepted => Outcome::Passed("code"),
                Spent::Rejected => Outcome::Failed("invalid_code"),
                Spent::Locked => Outcome::Failed("locked"),
                Spent::NotEnrolled => Outcome::Refused("not_enrolled"),
            });
        }
        if self.enrolled_registered(scope).await?.is_empty() {
            return Ok(Outcome::Refused("not_enrolled"));
        }
        let Some(provider) = self.session_provider.get() else {
            return Ok(Outcome::Refused("unavailable"));
        };
        let window = match window {
            Some(window) => window,
            None => self.window(scope).await?,
        };
        let (window_seconds, cap_seconds) = (window.window_minutes * 60, window.cap_hours * 3600);
        let state = match (scope.agent(), mode) {
            (Some(agent), mode) if agent.permission().skips_extra_two_factor() => {
                let proof = if mode == Mode::EveryTime {
                    SessionProof::Fresh {
                        seconds: policy::FRESH_SECONDS,
                        consume: extend,
                    }
                } else {
                    SessionProof::Window {
                        window_seconds,
                        cap_seconds,
                        extend,
                    }
                };
                let browser = provider.session(scope, proof).await?;
                if browser == WindowState::Holds {
                    browser
                } else {
                    let confirmed = if mode == Mode::EveryTime {
                        self.consume_agent_fresh(
                            scope,
                            agent.connection(),
                            declared.operation.key,
                            None,
                            extend,
                        )
                        .await?
                    } else {
                        self.agent_window(
                            scope,
                            agent.connection(),
                            window_seconds,
                            cap_seconds,
                            extend,
                        )
                        .await?
                    };
                    if confirmed == WindowState::Holds {
                        confirmed
                    } else {
                        browser
                    }
                }
            }
            // An agent's "ask every time" action needs a fresh code or a
            // single-use browser confirmation for that exact operation.
            (Some(agent), Mode::EveryTime) => {
                self.consume_agent_fresh(
                    scope,
                    agent.connection(),
                    declared.operation.key,
                    None,
                    extend,
                )
                .await?
            }
            (Some(agent), _) => {
                self.agent_window(
                    scope,
                    agent.connection(),
                    window_seconds,
                    cap_seconds,
                    extend,
                )
                .await?
            }
            (None, Mode::EveryTime) => {
                provider
                    .session(
                        scope,
                        SessionProof::Fresh {
                            seconds: policy::FRESH_SECONDS,
                            consume: extend,
                        },
                    )
                    .await?
            }
            (None, _) => {
                provider
                    .session(
                        scope,
                        SessionProof::Window {
                            window_seconds,
                            cap_seconds,
                            extend,
                        },
                    )
                    .await?
            }
        };
        Ok(match state {
            WindowState::Holds => Outcome::Passed(if mode == Mode::EveryTime {
                "fresh_check"
            } else {
                "window"
            }),
            WindowState::Capped => Outcome::Refused("window_capped"),
            WindowState::Expired => Outcome::Refused("window_expired"),
            WindowState::None if mode == Mode::EveryTime => Outcome::Refused("every_time"),
            WindowState::None => Outcome::Refused(
                if scope
                    .agent()
                    .is_some_and(|agent| !agent.permission().skips_extra_two_factor())
                {
                    "code_required"
                } else {
                    "required"
                },
            ),
        })
    }

    /// Opens (or restarts) the window of this agent connection for its
    /// holder, after the holder's code was accepted.
    async fn open_agent_window(&self, scope: &Scope, connection: i64) -> Result<()> {
        let unit = self.connection();
        let client = unit.try_get().await?;
        Self::write_agent_window(&**client, scope, connection, None).await
    }

    async fn write_agent_window(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        connection: i64,
        fresh: Option<(&str, Option<&str>)>,
    ) -> Result<()> {
        let (fresh_operation, fresh_target) = fresh.map_or((None, None), |(operation, target)| {
            (Some(operation), target)
        });
        client
            .execute(
                "DELETE FROM base_step_up_agent_windows WHERE tenant_id=$1 AND (checked_at IS NULL OR checked_at<now()-interval '1 day') AND (fresh_until IS NULL OR fresh_until<now())",
                &[&scope.tenant()],
            )
            .await?;
        if fresh_target.is_some() {
            client
                .execute(
                    "INSERT INTO base_step_up_agent_windows(tenant_id,user_id,connection_id,checked_at,used_at,fresh_operation,fresh_until,fresh_target) VALUES($1,$2,$3,NULL,NULL,$4,now()+make_interval(secs => $5::double precision),$6) ON CONFLICT ON CONSTRAINT base_step_up_agent_windows_pkey DO UPDATE SET fresh_operation=EXCLUDED.fresh_operation,fresh_until=EXCLUDED.fresh_until,fresh_target=EXCLUDED.fresh_target",
                    &[&scope.tenant(), &scope.user(), &connection, &fresh_operation, &(policy::FRESH_SECONDS as f64), &fresh_target],
                )
                .await?;
        } else {
            client
                .execute(
                    "INSERT INTO base_step_up_agent_windows(tenant_id,user_id,connection_id,checked_at,used_at,fresh_operation,fresh_until,fresh_target) VALUES($1,$2,$3,now(),now(),$4,CASE WHEN $4::text IS NOT NULL THEN now()+make_interval(secs => $5::double precision) END,NULL) ON CONFLICT ON CONSTRAINT base_step_up_agent_windows_pkey DO UPDATE SET checked_at=now(),used_at=now(),fresh_operation=EXCLUDED.fresh_operation,fresh_until=EXCLUDED.fresh_until,fresh_target=NULL",
                    &[&scope.tenant(), &scope.user(), &connection, &fresh_operation, &(policy::FRESH_SECONDS as f64)],
                )
                .await?;
        }
        Ok(())
    }

    async fn consume_agent_fresh(
        &self,
        scope: &Scope,
        connection: i64,
        operation: &str,
        target: Option<&str>,
        consume: bool,
    ) -> Result<WindowState> {
        let unit = self.connection();
        let client = unit.try_get().await?;
        let matched = if consume {
            client
                .execute(
                    "UPDATE base_step_up_agent_windows SET fresh_operation=NULL,fresh_until=NULL,fresh_target=NULL WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND fresh_operation=$4 AND fresh_target IS NOT DISTINCT FROM $5 AND fresh_until>now()",
                    &[&scope.tenant(), &scope.user(), &connection, &operation, &target],
                )
                .await?
                == 1
        } else {
            client
                .query_opt(
                    "SELECT 1 FROM base_step_up_agent_windows WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND fresh_operation=$4 AND fresh_target IS NOT DISTINCT FROM $5 AND fresh_until>now()",
                    &[&scope.tenant(), &scope.user(), &connection, &operation, &target],
                )
                .await?
                .is_some()
        };
        Ok(if matched {
            WindowState::Holds
        } else {
            WindowState::None
        })
    }

    async fn agent_window(
        &self,
        scope: &Scope,
        connection: i64,
        window_seconds: i64,
        cap_seconds: i64,
        extend: bool,
    ) -> Result<WindowState> {
        let unit = self.connection();
        let client = unit.try_get().await?;
        let row = client
            .query_opt(
                "SELECT checked_at>now()-make_interval(secs => $5::double precision), used_at>now()-make_interval(secs => $4::double precision) FROM base_step_up_agent_windows WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND checked_at IS NOT NULL",
                &[&scope.tenant(), &scope.user(), &connection, &(window_seconds as f64), &(cap_seconds as f64)],
            )
            .await?;
        let state = row.map_or(WindowState::None, |row| {
            WindowState::from_flags(true, row.get(0), row.get(1))
        });
        if extend && state == WindowState::Holds {
            client
                .execute(
                    "UPDATE base_step_up_agent_windows SET used_at=now() WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3",
                    &[&scope.tenant(), &scope.user(), &connection],
                )
                .await?;
        }
        Ok(state)
    }

    async fn audit(
        &self,
        scope: &Scope,
        declared: &Declared,
        target: &str,
        mode: Mode,
        outcome: &Outcome,
    ) -> Result<()> {
        self.audit_for_connection(scope, None, declared, target, mode, outcome)
            .await
    }

    async fn audit_for_connection(
        &self,
        scope: &Scope,
        connection: Option<i64>,
        declared: &Declared,
        target: &str,
        mode: Mode,
        outcome: &Outcome,
    ) -> Result<()> {
        let unit = self.connection();
        let client = unit.try_get().await?;
        self.audit_on(
            &**client, scope, connection, declared, target, mode, outcome,
        )
        .await
    }

    async fn audit_on(
        &self,
        client: &impl tokio_postgres::GenericClient,
        scope: &Scope,
        connection: Option<i64>,
        declared: &Declared,
        target: &str,
        mode: Mode,
        outcome: &Outcome,
    ) -> Result<()> {
        let (event, result, detail) = match outcome {
            // A code accepted opens (or restarts) the holder's window.
            Outcome::Passed("code") => (
                "step_up.window_opened",
                "succeeded",
                json!({"proof": "code"}),
            ),
            Outcome::Passed("target_code") => {
                ("step_up.passed", "succeeded", json!({"proof": "code"}))
            }
            Outcome::Passed(proof) => ("step_up.passed", "succeeded", json!({"proof": proof})),
            Outcome::Refused(reason) => ("step_up.refused", "refused", json!({"reason": reason})),
            Outcome::Failed(reason) => ("step_up.failed", "failed", json!({"reason": reason})),
        };
        let mut payload = json!({
            "semantic": true,
            "source": "StepUp",
            "summary": declared.operation.label,
            "operation": declared.operation.key,
            "module": declared.module,
            "target": bilibi_audit::bounded_text(target),
            "channel": scope.channel().as_str(),
            "mode": mode.as_str(),
            "result": result,
        });
        if let (Some(fields), Some(extra)) = (payload.as_object_mut(), detail.as_object()) {
            fields.extend(extra.clone());
            if let Some(conn) = scope.agent().map(|agent| agent.connection()).or(connection) {
                // The agent acts for the account holder, who is the actor.
                fields.insert("agent_connection".into(), json!(conn));
                fields.insert("on_behalf_of".into(), json!(scope.user()));
            }
        }
        record_action(
            client,
            &Attribution::from_scope(scope),
            None,
            event,
            payload,
            true,
        )
        .await?;
        Ok(())
    }

    async fn mode(&self, scope: &Scope, declared: &Declared) -> Result<Mode> {
        let (choices, floors) = self.stored(scope).await?;
        Ok(effective(declared, &choices, &floors).1)
    }

    async fn stored(&self, scope: &Scope) -> Result<(Map<String, Value>, Map<String, Value>)> {
        let unit = self.reading();
        let client = unit.try_get().await?;
        self.stored_on(&**client, scope).await
    }

    /// [`Self::stored`] on the caller's connection: a policy edit reads it in
    /// its own transaction, after [`lock_policy`], so two edits never merge
    /// into the same stale copy.
    async fn stored_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<(Map<String, Value>, Map<String, Value>)> {
        let choices = self
            .settings
            .get(client, scope, Target::Tenant, policy::POLICY_KEY)
            .await?
            .value;
        let floors = self.settings.get_global(client, policy::FLOOR_KEY).await?;
        let object = |value: Value| match value {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        Ok((object(choices), object(floors)))
    }

    /// Every declared operation under this tenant's policy.
    pub async fn rules(&self, scope: &Scope) -> Result<Vec<Rule<'_>>> {
        let (choices, floors) = self.stored(scope).await?;
        Ok(self.rules_from(&choices, &floors))
    }

    fn rules_from<'a>(
        &'a self,
        choices: &Map<String, Value>,
        floors: &Map<String, Value>,
    ) -> Vec<Rule<'a>> {
        self.catalog()
            .into_iter()
            .map(|declared| {
                let (floor, effective) = effective(declared, choices, floors);
                Rule {
                    declared,
                    choice: choices
                        .get(declared.operation.key)
                        .and_then(Value::as_str)
                        .and_then(Mode::parse),
                    floor,
                    effective,
                }
            })
            .collect()
    }

    fn snapshots_from(&self, choices: &Map<String, Value>, floors: &Map<String, Value>) -> Value {
        let mut snapshots = Map::new();
        for declared in self.catalog() {
            let key = declared.operation.key;
            snapshots.insert(
                key.to_owned(),
                json!({"choice": choices.get(key), "floor": floors.get(key)}),
            );
        }
        Value::Object(snapshots)
    }

    /// The tenant's web window after the installation limits.
    pub async fn window(&self, scope: &Scope) -> Result<Window> {
        let unit = self.reading();
        let client = unit.try_get().await?;
        self.window_on(&**client, scope).await
    }

    /// Read the current window on the caller's connection.
    pub async fn window_on(&self, client: &dyn ReadClient, scope: &Scope) -> Result<Window> {
        let int = |value: Value| value.as_i64().ok_or(Error::Internal);
        let mut tenant = self
            .settings
            .resolve_many(
                client,
                scope,
                Target::Tenant,
                &[policy::WINDOW_KEY, policy::CAP_KEY],
            )
            .await?;
        let tenant_window = int(tenant
            .remove(policy::WINDOW_KEY)
            .ok_or(Error::Internal)?
            .value)?;
        let tenant_cap = int(tenant.remove(policy::CAP_KEY).ok_or(Error::Internal)?.value)?;
        let mut limits = self
            .settings
            .get_versioned_globals(client, &[policy::WINDOW_LIMIT_KEY, policy::CAP_LIMIT_KEY])
            .await?;
        let (window_limit, window_limit_version) = limits
            .remove(policy::WINDOW_LIMIT_KEY)
            .ok_or(Error::Internal)?;
        let (cap_limit, cap_limit_version) = limits
            .remove(policy::CAP_LIMIT_KEY)
            .ok_or(Error::Internal)?;
        let window_limit = int(window_limit)?;
        let cap_limit = int(cap_limit)?;
        let cap_hours = tenant_cap.min(cap_limit);
        Ok(Window {
            window_minutes: tenant_window.min(window_limit).min(cap_hours * 60),
            cap_hours,
            window_limit_minutes: window_limit,
            cap_limit_hours: cap_limit,
            tenant_window_minutes: tenant_window,
            tenant_cap_hours: tenant_cap,
            limit_versions: [window_limit_version, cap_limit_version],
        })
    }

    /// The stored choices for an operation, used to fence a reviewed edit.
    pub async fn policy_snapshot_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        key: &str,
    ) -> Result<Value> {
        self.declared(key).ok_or(Error::NotFound)?;
        let (choices, floors) = self.stored_on(client, scope).await?;
        Ok(json!({"choice": choices.get(key), "floor": floors.get(key)}))
    }

    /// Stored snapshots for all declared operations, read in one policy query.
    pub async fn policy_snapshots_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Value> {
        let (choices, floors) = self.stored_on(client, scope).await?;
        Ok(self.snapshots_from(&choices, &floors))
    }

    /// Snapshots and effective rules from one stored-policy read.
    pub async fn policy_view_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<(Value, Vec<Rule<'_>>)> {
        let (choices, floors) = self.stored_on(client, scope).await?;
        Ok((
            self.snapshots_from(&choices, &floors),
            self.rules_from(&choices, &floors),
        ))
    }

    /// Validate an operation choice using the same floor rules as the setter.
    pub async fn validate_mode_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        key: &str,
        mode: Option<Mode>,
    ) -> Result<()> {
        let declared = self.declared(key).ok_or(Error::NotFound)?;
        let (choices, floors) = self.stored_on(client, scope).await?;
        validate_mode(declared, &choices, &floors, mode)
    }

    /// Validate a floor change before review.
    pub fn validate_floor(&self, key: &str) -> Result<()> {
        if self.declared(key).ok_or(Error::NotFound)?.operation.always {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    /// Validate window or installation-limit bounds before review.
    pub async fn validate_window_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        minutes: i64,
        hours: i64,
        limits: bool,
    ) -> Result<()> {
        let window = self.window_on(client, scope).await?;
        validate_window(window, minutes, hours, limits)
    }

    /// Hold the installation and tenant policy locks for this transaction.
    pub async fn lock_policy_in(&self, tx: &MutationTransaction<'_>, scope: &Scope) -> Result<()> {
        lock_policy(tx, GLOBAL_POLICY).await?;
        lock_policy(tx, scope.tenant()).await
    }

    /// Stores the tenant's choice for one operation (`None` follows the
    /// declared default) inside the caller's audited transaction. A floor
    /// operation cannot be turned off. The caller authorizes and steps up.
    pub async fn set_mode(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        mode: Option<Mode>,
    ) -> Result<()> {
        let declared = self.declared(key).ok_or(Error::NotFound)?;
        lock_policy(tx, scope.tenant()).await?;
        let (mut choices, floors) = self.stored_on(tx.sql(), scope).await?;
        validate_mode(declared, &choices, &floors, mode)?;
        match mode {
            Some(mode) => choices.insert(key.to_owned(), json!(mode.as_str())),
            None => choices.remove(key),
        };
        self.settings
            .put(
                tx,
                scope,
                Target::Tenant,
                policy::POLICY_KEY,
                Value::Object(choices),
            )
            .await
    }

    /// The installation floor for one operation (`None` follows the
    /// declaration). Global: Settings reproves the platform operator; the
    /// caller proves the installation owner and steps up.
    pub async fn set_floor(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        floor: Option<bool>,
    ) -> Result<()> {
        self.validate_floor(key)?;
        lock_policy(tx, GLOBAL_POLICY).await?;
        let (_, mut floors) = self.stored_on(tx.sql(), scope).await?;
        match floor {
            Some(floor) => floors.insert(key.to_owned(), json!(floor)),
            None => floors.remove(key),
        };
        self.settings
            .put(
                tx,
                scope,
                Target::Global,
                policy::FLOOR_KEY,
                Value::Object(floors),
            )
            .await
    }

    /// The tenant's window and cap: within the bounds, the cap at least the
    /// window, both within the installation limits (`Error::Invalid`).
    pub async fn set_window(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        window_minutes: i64,
        cap_hours: i64,
    ) -> Result<()> {
        let limits = self.window_on(tx.sql(), scope).await?;
        validate_window(limits, window_minutes, cap_hours, false)?;
        self.settings
            .put(
                tx,
                scope,
                Target::Tenant,
                policy::WINDOW_KEY,
                json!(window_minutes),
            )
            .await?;
        self.settings
            .put(tx, scope, Target::Tenant, policy::CAP_KEY, json!(cap_hours))
            .await
    }

    /// The installation-wide maxima (the installation owner's stricter limit).
    pub async fn set_limits(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        window_limit_minutes: i64,
        cap_limit_hours: i64,
    ) -> Result<()> {
        validate_window(
            self.window_on(tx.sql(), scope).await?,
            window_limit_minutes,
            cap_limit_hours,
            true,
        )?;
        self.settings
            .put(
                tx,
                scope,
                Target::Global,
                policy::WINDOW_LIMIT_KEY,
                json!(window_limit_minutes),
            )
            .await?;
        self.settings
            .put(
                tx,
                scope,
                Target::Global,
                policy::CAP_LIMIT_KEY,
                json!(cap_limit_hours),
            )
            .await
    }
}

/// Clears any unused single-use confirmation proofs for `connections`, inside
/// the caller's transaction when a connection is switched off, rebound or ended.
pub async fn clear_agent_fresh(
    sql: &impl tokio_postgres::GenericClient,
    connections: &[i64],
) -> Result<()> {
    if connections.is_empty() {
        return Ok(());
    }
    sql.execute(
        "UPDATE base_step_up_agent_windows SET fresh_operation=NULL,fresh_until=NULL,fresh_target=NULL WHERE connection_id=ANY($1) AND fresh_operation IS NOT NULL",
        &[&connections],
    )
    .await?;
    Ok(())
}

/// Ends every agent window of an account holder, inside the caller's write
/// (Base Session's sign-out of all the holder's sessions).
pub async fn end_agent_windows(
    sql: &impl tokio_postgres::GenericClient,
    tenant: i64,
    user: i64,
) -> Result<()> {
    sql.execute(
        "DELETE FROM base_step_up_agent_windows WHERE tenant_id=$1 AND user_id=$2",
        &[&tenant, &user],
    )
    .await?;
    Ok(())
}

fn in_range(value: i64, (low, high): (i64, i64)) -> bool {
    (low..=high).contains(&value)
}

fn validate_mode(
    declared: &Declared,
    choices: &Map<String, Value>,
    floors: &Map<String, Value>,
    mode: Option<Mode>,
) -> Result<()> {
    let (floor, _) = effective(declared, choices, floors);
    if declared.operation.always || (floor && mode == Some(Mode::Off)) {
        return Err(Error::Conflict);
    }
    Ok(())
}
fn validate_window(window: Window, minutes: i64, hours: i64, limits: bool) -> Result<()> {
    if !in_range(minutes, policy::WINDOW_RANGE)
        || !in_range(hours, policy::CAP_RANGE)
        || hours * 60 < minutes
        || (!limits && (minutes > window.window_limit_minutes || hours > window.cap_limit_hours))
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// (floor, effective mode) of one operation under stored choices and floors.
fn effective(
    declared: &Declared,
    choices: &Map<String, Value>,
    floors: &Map<String, Value>,
) -> (bool, Mode) {
    let key = declared.operation.key;
    if declared.operation.always {
        return (true, Mode::EveryTime);
    }
    let floor = floors
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(declared.operation.floor);
    let default = if declared.operation.default_on {
        Mode::On
    } else {
        Mode::Off
    };
    let chosen = choices
        .get(key)
        .and_then(Value::as_str)
        .and_then(Mode::parse)
        .unwrap_or(default);
    (
        floor,
        if floor && chosen == Mode::Off {
            Mode::On
        } else {
            chosen
        },
    )
}

// Owners return destinations, never a redirect supplied verbatim by a request.
fn local_destination(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= 4096
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
}

/// The lock [`lock_policy`] takes for the installation floor, which no
/// tenant id can be.
const GLOBAL_POLICY: i64 = 0;

/// Serializes the read-merge-write of one stored policy object (a tenant's
/// choices, or the installation floor with [`GLOBAL_POLICY`]) until the
/// caller's transaction ends. Without it two administrators changing two
/// operations at once each write their own copy, and one change is lost.
async fn lock_policy(tx: &MutationTransaction<'_>, tenant: i64) -> Result<()> {
    tx.sql()
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('base-step-up-policy-' || $1::bigint::text, 0))",
            &[&tenant],
        )
        .await?;
    Ok(())
}

/// The scope whose second factor, policy and windows a check uses: the
/// platform operator's own while it runs another tenant's setup from the
/// operator console (ADR 36), the scope itself otherwise. The operator's
/// declared operations are the same as in the tenant.
fn acting(scope: &Scope) -> &Scope {
    scope.setup_operator().unwrap_or(scope)
}
