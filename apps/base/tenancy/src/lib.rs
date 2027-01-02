//! Sealed identities for a single unit of work. No Base query of Core tables.
//! Core Tenant composes its pages.
mod admin;
mod answers;
mod deletion_phrase;
mod held_row;
mod oversight;
mod parties;
mod party_identity;
mod setup;
pub use admin::{
    platform_operator, provision_platform_operator, provision_tenant, tenant_name_lock,
    CreateOutcome, CreatedTenant, Move, MovePlan, MoveRefusal, NewTenant, Suspension, TenantErrors,
    TenantIdentity, TenantPage, TenantStatus, Tenants, CREATE, LIST, NAME_MAX, PRINCIPAL_PAGE_MAX,
    REACTIVATE, REASON_MAX, RENAME, SETUP, SUSPEND, VIEW,
};
pub use answers::{remembering, AccessQuestion};
use answers::{Identity, OperatorTenant, OwnerReceipt, Reproof, SignInPolicy, Workplace};
use bilibi_database::{page_load::answers::remember, Context, Error, Result};
use bilibi_party_ids::{AffiliationId, OrganisationId, PersonId};
pub use deletion_phrase::{deletion_phrase, DeletionRefusal, ONLY_A_PERSON};
pub use held_row::{held_row, held_rows, resume_row_locks, suspend_row_locks, without_row_locks};
pub use oversight::{
    ChildGrant, Oversight, OversightScope, MAX_OVERSIGHT_CHILDREN, OVERSIGHT, OVERSIGHT_GRANT,
    OVERSIGHT_MANAGE, OVERSIGHT_READ, OVERSIGHT_VIEW,
};
pub use parties::{
    prove_organisation, prove_person, NamedOrganisation, OrganisationDirectory, OrganisationProof,
    OrganisationProvider, OrganisationSearch, PartyProofs, PersonProof, PersonProvider,
};
pub use party_identity::{PartyIdentity, PartyIdentityProvider, PARTY_CODE_LOOKUP_LIMIT};
pub use setup::SUSPENDED_SETUP;
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};
use tokio_postgres::{types::ToSql, GenericClient, Row};

pub type ProofFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
/// Object-safe read adapter preserves the caller's transaction for owner proofs.
pub trait ProofClient: Sync {
    fn query_opt<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> ProofFuture<'a, Option<Row>>;
}
impl<T: GenericClient + Sync> ProofClient for T {
    fn query_opt<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> ProofFuture<'a, Option<Row>> {
        Box::pin(async move { Ok(GenericClient::query_opt(self, sql, params).await?) })
    }
}

/// Object-safe reads for owners that need lists as well as party proofs.
/// A borrowed transaction stays the transaction used for every query.
pub trait ReadClient: ProofClient {
    fn query<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> ProofFuture<'a, Vec<Row>>;

    /// The same connection, when directly available, for an existing read
    /// API that needs a concrete client. SQL still joins an active transaction.
    fn connection(&self) -> Option<&tokio_postgres::Client> {
        None
    }
}
impl<T: GenericClient + Sync> ReadClient for T {
    fn query<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> ProofFuture<'a, Vec<Row>> {
        Box::pin(async move { Ok(GenericClient::query(self, sql, params).await?) })
    }

    fn connection(&self) -> Option<&tokio_postgres::Client> {
        Some(GenericClient::client(self))
    }
}

/// Read from the caller's unit of work. The first query acquires the
/// connection, so input checks can still return without a checkout.
pub struct UnitRead<'a>(pub &'a bilibi_database::Db);
impl ProofClient for UnitRead<'_> {
    fn query_opt<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> ProofFuture<'a, Option<Row>> {
        Box::pin(async move { Ok(self.0.get().await?.query_opt(sql, params).await?) })
    }
}
impl ReadClient for UnitRead<'_> {
    fn query<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> ProofFuture<'a, Vec<Row>> {
        Box::pin(async move { Ok(self.0.get().await?.query(sql, params).await?) })
    }
}

/// Owner output, never deserialize from a browser/job. Core User proves account
/// eligibility and each party facet through the owners' live reads
/// (`bilibi_user::standing`), on every authentication.
pub struct AccountIdentity {
    pub name: String,
    pub email: String,
    pub person: Option<PersonId>,
    pub organisation: Option<OrganisationId>,
    pub affiliation: Option<AffiliationId>,
    /// Staff or a customer of the tenant (`users.kind`, ADR 16).
    pub kind: AccountKind,
}
pub trait ActorVerifier: Send + Sync {
    fn verify<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: i64,
        user: i64,
    ) -> ProofFuture<'a, AccountIdentity>;
    fn hold_customer<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
        _tenant: i64,
        _user: i64,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async { Err(Error::Unauthorized) })
    }
    fn lock_owner<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _tenant: i64,
        _user: i64,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async { Err(Error::Forbidden) })
    }
    /// Whether `user` in `tenant` should see the installation ownership tab:
    /// true for the current installation owner or the recipient of a pending,
    /// unexpired ownership offer. The default returns `Ok(false)`.
    fn ownership_visible<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _tenant: i64,
        _user: i64,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// The account's remembered desk, else its first live desk, an unarchived
    /// desk before an archived one. Accounts belong to tenants; no affiliation
    /// grants a staff workplace.
    fn default_company<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
    ) -> ProofFuture<'a, Option<OrganisationId>> {
        Box::pin(async { Ok(None) })
    }
    fn hold_staff_assignment<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
        _tenant: i64,
        _account: i64,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Which of `accounts` of `tenant` are live staff now, by the standing
    /// [`ActorVerifier::verify`] applies, in id order. The default asks
    /// `verify` once per account; Core User answers in one read.
    fn live_staff<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: i64,
        accounts: &'a [i64],
    ) -> ProofFuture<'a, Vec<i64>> {
        Box::pin(async move {
            let mut staff = Vec::new();
            for &account in accounts {
                if self
                    .verify(client, tenant, account)
                    .await
                    .is_ok_and(|identity| identity.kind == AccountKind::Staff)
                {
                    staff.push(account);
                }
            }
            staff.sort_unstable();
            staff.dedup();
            Ok(staff)
        })
    }
    /// Re-proves the holder of an authenticated session before a sensitive
    /// read (stored-secret reveal). A verifier that cannot check credentials
    /// keeps this default, which never confirms.
    fn confirm_password<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _tenant: i64,
        _user: i64,
        _password: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Whether the staff account just sealed into `scope` may work in
    /// `company` right now: a live company of its tenant assigned through an
    /// explicit desk. An archived company qualifies: it stays readable, and
    /// its owners refuse every write into it. Asked on every authentication for the company
    /// the session chose (`Scope::current_company`), so a choice outlives
    /// neither its desk nor the company. A verifier that cannot tell keeps this
    /// default, which never confirms, and the scope uses its default desk.
    fn reaches_company<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        _company: OrganisationId,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Whether `evidence` satisfies `company`'s sign-in policy
    /// (`enforce_sso`), from the scope's tenant and account, the company and the
    /// evidence alone. A desk is not required. A verifier with no policy
    /// keeps this default, which admits.
    fn satisfies_sign_in<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        _company: OrganisationId,
        _evidence: SignInEvidence<'a>,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async { Ok(true) })
    }
    /// The name a refusal gives `company`.
    fn company_name<'a>(
        &'a self,
        _client: &'a dyn ProofClient,
        _scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, String> {
        Box::pin(async move { Ok(format!("Company {}", company.get())) })
    }
}

/// What follows the company's name, or the field naming it, when an AI
/// connection is held to a company's required sign-in.
pub const REQUIRES_OWN_SIGN_IN: &str = "requires its own sign-in. Ask the person to sign in to Bilibi through that company, then connect this app again.";

/// The company an AI connection chose, or would default to, and does not work
/// in because that company requires its own sign-in. No other company takes
/// its place: a write that names none is refused.
#[derive(Clone, Debug)]
pub struct WithheldCompany {
    pub id: OrganisationId,
    pub name: String,
}
impl WithheldCompany {
    pub fn refusal(&self) -> String {
        format!("{} {REQUIRES_OWN_SIGN_IN}", self.name)
    }
}

/// How the person behind a request signed in, for a company that requires its
/// own sign-in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignInEvidence<'a> {
    /// The hash of the browser session.
    Session(&'a [u8]),
    /// The external account link the person was signed in with when they
    /// approved this AI connection; `None` when it was not a company sign-in.
    Connection(Option<i64>),
}
/// [`SignInEvidence`] as a sealed scope keeps it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum SignIn {
    Session(Vec<u8>),
    Connection(Option<i64>),
}

/// Which audience an account belongs to (ADR 16). A customer signs in only to
/// its tenant's portal (`/portal/...`) and holds only portal capabilities; a
/// staff account never reaches the portal. Sealed from the account at every
/// authentication, never read from a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccountKind {
    Staff,
    Customer,
}
impl AccountKind {
    /// The stored value (`users.kind`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staff => "staff",
            Self::Customer => "customer",
        }
    }
    /// `None` for a value the schema does not allow.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "staff" => Some(Self::Staff),
            "customer" => Some(Self::Customer),
            _ => None,
        }
    }
}

/// Who a sealed scope acts as: an account with its live party facets, or a
/// named system principal (SP1) with none of them.
#[derive(Clone, Debug)]
pub struct Actor {
    user: i64,
    kind: AccountKind,
    person: Option<PersonId>,
    organisation: Option<OrganisationId>,
    affiliation: Option<AffiliationId>,
    principal: Option<String>,
}
impl Actor {
    /// The account acted as. `0` for a named system principal: no account has
    /// that id, so every user-shaped grant or ownership read matches nothing
    /// and the principal holds only what `Authz` grants it by name.
    pub fn user(&self) -> i64 {
        self.user
    }
    /// The named system principal this scope runs as (`acme.ledger_import`,
    /// `scheduler`), sealed by `Authentication::for_principal`; `None` for an
    /// account. Audit shows it as `System · <principal>`.
    pub fn principal(&self) -> Option<&str> {
        self.principal.as_deref()
    }
    pub fn person(&self) -> Option<PersonId> {
        self.person
    }
    pub fn organisation(&self) -> Option<OrganisationId> {
        self.organisation
    }
    pub fn affiliation(&self) -> Option<AffiliationId> {
        self.affiliation
    }
    /// Staff or customer. A named system principal is staff: it is the
    /// tenant's own unattended work, never a customer.
    pub fn kind(&self) -> AccountKind {
        self.kind
    }
}
/// The surface a request arrived through. Step-up (`base/step_up`) picks
/// its proof by it and audit records it; it grants nothing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Channel {
    /// A browser session.
    #[default]
    Web,
    /// The agent edge `/api/v1`.
    Api,
    /// The agent edge `/mcp`.
    Mcp,
    /// A queued job calling a write contract for the person who started it
    /// (`bilibi_agent_api::job`, ADR 10).
    Job,
}
impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Api => "api",
            Self::Mcp => "mcp",
            Self::Job => "job",
        }
    }
}

/// A step-up code the human account holder gave for this one request (an
/// agent's commit carries it). A claim, not a proof: only the step-up
/// provider can verify and spend it. Its `Debug` never shows the value.
///
/// The code covers the one request it came with: once the provider accepted
/// it, every further step-up check of this request (clones of the scope share
/// the mark) passes on that acceptance instead of spending it again.
#[derive(Clone)]
pub struct PresentedCode {
    value: String,
    accepted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set only by an inline browser form. A code an agent presents does not
    /// open the session window.
    window: bool,
}
impl PresentedCode {
    pub fn expose(&self) -> &str {
        &self.value
    }
    /// Whether the provider already accepted this code for this request.
    pub fn accepted(&self) -> bool {
        self.accepted.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Recorded by Base Step-up after the provider accepted the code.
    pub fn mark_accepted(&self) {
        self.accepted
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Whether accepting this code should open the browser session's window.
    pub fn opens_window(&self) -> bool {
        self.window
    }
}
impl std::fmt::Debug for PresentedCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PresentedCode([redacted])")
    }
}

/// The OAuth grant a request authenticated with, sealed by the host's bearer
/// edge after live actor proof. It narrows the account; it never widens it.
#[derive(Clone, Debug)]
pub struct AgentFacet {
    connection: i64,
    handle: Option<String>,
    trace: String,
    channel: Channel,
    self_report: Option<SelfReport>,
    client_identity: Option<ClientIdentity>,
    browser_session_hash: Option<Vec<u8>>,
    permission: AgentPermission,
    permission_cap: AgentPermission,
    saved_permission: Option<AgentPermission>,
}

/// The person's permission for one AI connection, ordered from least to most permissive.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum AgentPermission {
    #[default]
    Review,
    SkipReview,
    Full,
}
impl AgentPermission {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::SkipReview => "skip_review",
            Self::Full => "full",
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Review => "Ask before saving",
            Self::SkipReview => "Save without asking",
            Self::Full => "Full access",
        }
    }
    /// How Audit words the level on a save the person did not approve.
    pub const fn saved_label(self) -> &'static str {
        match self {
            Self::Review => "Ask before saving, no approval needed",
            Self::SkipReview | Self::Full => self.label(),
        }
    }
    pub const fn skips_review(self) -> bool {
        matches!(self, Self::SkipReview | Self::Full)
    }
    pub const fn skips_extra_two_factor(self) -> bool {
        matches!(self, Self::Full)
    }
}
impl AgentFacet {
    pub fn connection(&self) -> i64 {
        self.connection
    }
    /// The connection's chat `@handle` without the `@`, when it has one.
    /// A display name only; never used for authorization.
    pub fn handle(&self) -> Option<&str> {
        self.handle.as_deref()
    }
    /// One request's correlation ID: audit trace and exchange log share it.
    pub fn trace(&self) -> &str {
        &self.trace
    }
    /// Client transport identity, distinct from the model's self-report.
    pub fn client_identity(&self) -> Option<&ClientIdentity> {
        self.client_identity.as_ref()
    }
    /// What the agent said about itself on this request. Evidence only.
    pub fn self_report(&self) -> Option<&SelfReport> {
        self.self_report.as_ref()
    }
    /// One-way evidence of the exact browser session that enabled this
    /// connection. It may be persisted for equality checks, never shown or
    /// used as a browser credential.
    pub fn browser_session_fingerprint(&self) -> Option<&[u8]> {
        self.browser_session_hash.as_deref()
    }
    /// The live effective permission sealed from the connection row and role cap.
    pub fn permission(&self) -> AgentPermission {
        self.permission
    }
    /// The highest permission allowed by the account's live roles in the working tenant and company.
    pub fn permission_cap(&self) -> AgentPermission {
        self.permission_cap
    }
    /// The permission used for an AI save the person did not approve. This is
    /// audit evidence and never widens authorization.
    pub fn saved_permission(&self) -> Option<AgentPermission> {
        self.saved_permission
    }
}
/// An agent's self-reported `harness/model-version-effort` (ADR 01, "Agent
/// identity at runtime"). It is what the agent says about itself: recorded
/// and shown labelled "Model (as reported)", never used for authorization.
/// Only the shape is checked: one `/` between the harness and the
/// `model-version-effort` part, either side may be empty but not both, and
/// each side holds only ASCII letters, digits, `.`, `_` and `-`, so the
/// value is safe to show anywhere. Hyphens inside a model name make the
/// parts after the `/` ambiguous; they are kept as the agent sent them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelfReport(String);
impl SelfReport {
    pub const MAX_LEN: usize = 120;
    /// The one label every surface shows the value under.
    pub const LABEL: &'static str = "Model (as reported)";
    /// The request header the agent edge (`/api/v1`, `/mcp`) reads it from.
    pub const HEADER: &'static str = "x-bilibi-agent-self-report";
    /// Model-accessible argument on the generic MCP tools.
    pub const MCP_ARGUMENT: &'static str = "agent_self_report";
    /// The MCP `params._meta` key, for clients that cannot set headers.
    pub const MCP_META: &'static str = "bilibi/agent-self-report";
    /// `None` for a malformed value; the caller drops it and says so.
    pub fn parse(value: &str) -> Option<Self> {
        let (harness, rest) = value.split_once('/')?;
        let part = |part: &str| {
            part.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        };
        (value.len() <= Self::MAX_LEN
            && !(harness.is_empty() && rest.is_empty())
            && part(harness)
            && part(rest))
        .then(|| Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
/// Transport-observed client label for the MCP edge. This says
/// what the client sent, not which model ran; never authentication or authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientIdentity(String);
impl ClientIdentity {
    pub const LABEL: &'static str = "Client identity";
    pub const MAX_LEN: usize = 255;
    pub fn parse(value: &str) -> Option<Self> {
        (!value.is_empty()
            && value.len() <= Self::MAX_LEN
            && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)))
        .then(|| Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
/// The operator behind an impersonated session,
/// sealed from the durable session row and re-proved live with the actor on
/// every authentication. The actor is the account acted as; this is who acts.
#[derive(Clone, Debug)]
pub struct Impersonator {
    user: i64,
    name: String,
}
impl Impersonator {
    pub fn user(&self) -> i64 {
        self.user
    }
    /// Display only, from the operator's own live account.
    pub fn name(&self) -> &str {
        &self.name
    }
}
/// Private tenant + actor cannot be spliced, constructed, or deserialized by callers.
/// Display fields are compatibility data and never authority.
#[derive(Clone, Debug)]
pub struct Scope {
    tenant: i64,
    actor: Actor,
    agent: Option<AgentFacet>,
    impersonator: Option<Impersonator>,
    /// Re-read identity and grant standing on the caller's connection.
    authentication: Authentication,
    /// Set by `in_job`: the request is a queued job, not the browser.
    job: bool,
    /// A step-up code presented with this request, if any.
    step_up: Option<Box<PresentedCode>>,
    /// What the person typed to confirm a permanent deletion, if anything.
    deletion_phrase: Option<Box<deletion_phrase::TypedPhrase>>,
    /// The durable browser session (one-way) or AI connection behind this
    /// request, for company sign-in.
    sign_in: Option<SignIn>,
    /// The staff workplace selected or resolved at authentication, kept only
    /// while the verifier confirms the account has a live desk there.
    company: Option<OrganisationId>,
    /// A company-provider AI connection's sole bound workplace, sealed at the
    /// auth edge so neither `all_desks` nor another explicit desk crosses it.
    pinned_company: Option<OrganisationId>,
    withheld: Option<WithheldCompany>,
    pub tenant_name: String,
    pub user_name: String,
    pub email: String,
    pub csrf: String,
    /// The platform operator's own sealed scope while this scope runs another
    /// tenant's setup from the operator console (ADR 36).
    setup: Option<Box<Scope>>,
}
impl Scope {
    pub fn tenant(&self) -> i64 {
        self.tenant
    }
    /// The account acted as. In a tenant-setup scope ([`Scope::setup_operator`])
    /// this is the platform operator's account, which has no membership in
    /// this tenant: never store it as a reference to one of this tenant's
    /// accounts.
    pub fn user(&self) -> i64 {
        self.actor.user
    }
    /// The platform operator's own scope, in the operator tenant, when this
    /// scope runs this tenant's setup from the operator console
    /// (`Authentication::for_tenant_setup`, ADR 36); `None` otherwise. Authz
    /// admits only the tenant's setup capabilities to such a scope, decided on
    /// the operator's own grants; its writes are attributed to the operator
    /// with the operator tenant as `Context::actor_tenant`.
    pub fn setup_operator(&self) -> Option<&Scope> {
        self.setup.as_deref()
    }
    pub fn actor(&self) -> &Actor {
        &self.actor
    }
    /// The company this request works in. A staff browser scope carries its
    /// chosen, remembered or first live desk; a provider-authenticated agent
    /// may carry the exact provider workplace. A customer scope instead uses
    /// its business affiliation. The choice grants nothing: operational work
    /// still proves the desk and capability, while company-record
    /// administration uses its separate target rule. A system principal has
    /// no workplace.
    pub fn current_company(&self) -> Option<OrganisationId> {
        self.company.or_else(|| {
            (self.actor.kind == AccountKind::Customer)
                .then_some(self.actor.organisation)
                .flatten()
        })
    }
    /// The staff workplace sealed onto this scope after live desk proof.
    /// Customer affiliation companies are returned only by `current_company`.
    pub fn chosen_company(&self) -> Option<OrganisationId> {
        self.company
    }
    /// The sole company a provider-pinned AI connection may work in, if pinned.
    pub fn pinned_company(&self) -> Option<OrganisationId> {
        self.pinned_company
    }
    /// The company left out of an AI connection for its required sign-in.
    /// [`Scope::current_company`] never names another in its place.
    pub fn withheld_company(&self) -> Option<&WithheldCompany> {
        self.withheld.as_ref()
    }
    /// The company a write that names none goes to. A withheld company is
    /// refused and never replaced, also by a company an owner re-proved this
    /// scope to work in. Only [`Scope::for_step`] lifts that, for a plan step
    /// that names its company.
    pub fn default_company(&self) -> std::result::Result<Option<OrganisationId>, &WithheldCompany> {
        match &self.withheld {
            Some(withheld) => Err(withheld),
            None => Ok(self.current_company()),
        }
    }
    /// The scope one step of a plan runs on, `named` being the company its
    /// input names. Where a company is withheld, a step that names the company
    /// the plan works in chose it, and any other step works in none, so it
    /// never lands in a company another step named.
    pub fn for_step(&self, named: Option<OrganisationId>) -> Scope {
        let mut step = self.clone();
        if step.withheld.is_some() {
            if named.is_some() && named == step.company {
                step.withheld = None;
            } else {
                step.company = None;
            }
        }
        step
    }
    /// Whether an AI connection's edge sealed this scope.
    pub fn is_ai_connection(&self) -> bool {
        matches!(self.sign_in, Some(SignIn::Connection(_)))
    }
    /// The named system principal this scope runs as, `None` for an account
    /// (`Actor::principal`). A principal scope has no user, person,
    /// organisation, affiliation, agent facet, impersonator or step-up code.
    pub fn principal(&self) -> Option<&str> {
        self.actor.principal()
    }
    /// Present only on a bearer request; self-service account and grant
    /// management refuse a scope that carries it.
    pub fn agent(&self) -> Option<&AgentFacet> {
        self.agent.as_ref()
    }
    /// Present only on a browser session an operator entered through
    /// impersonation. Self-service writes of the account's own preferences,
    /// credentials and grants refuse a scope that carries it.
    pub fn impersonator(&self) -> Option<&Impersonator> {
        self.impersonator.as_ref()
    }
    /// Seals the grant onto a scope its owner just proved live for that grant's
    /// tenant and account. Only adds a restriction, so no new authority follows;
    /// the browser CSRF value is replaced so no form check can match.
    pub fn for_agent(
        self,
        connection: i64,
        browser_session: Option<&str>,
        trace: String,
        self_report: Option<SelfReport>,
    ) -> Self {
        Self {
            agent: Some(AgentFacet {
                connection,
                handle: None,
                trace,
                channel: Channel::Api,
                self_report,
                client_identity: None,
                browser_session_hash: browser_session
                    .map(|session| Sha256::digest(session.as_bytes()).to_vec()),
                permission: AgentPermission::Review,
                permission_cap: AgentPermission::Full,
                saved_permission: None,
            }),
            csrf: uuid::Uuid::new_v4().simple().to_string(),
            deletion_phrase: None,
            ..self
        }
    }
    /// Seals the connection's `@handle` (without the `@`) onto an agent scope.
    pub fn with_agent_handle(mut self, handle: Option<String>) -> Self {
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.with_agent_handle(handle.clone())));
        }
        if let Some(agent) = &mut self.agent {
            agent.handle = handle.filter(|handle| !handle.is_empty());
        }
        self
    }
    /// Seals the connection's live permission onto an agent scope.
    pub fn with_agent_permission(mut self, permission: AgentPermission) -> Self {
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.with_agent_permission(permission)));
        }
        if let Some(agent) = &mut self.agent {
            agent.permission = permission;
            if !permission.skips_review() {
                agent.saved_permission = agent.saved_permission.filter(|s| !s.skips_review());
            }
        }
        self
    }
    /// Seals the account's live role-derived permission cap onto an agent scope.
    pub fn with_agent_permission_cap(mut self, cap: AgentPermission) -> Self {
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.with_agent_permission_cap(cap)));
        }
        if let Some(agent) = &mut self.agent {
            agent.permission_cap = cap;
            if agent.permission > cap {
                agent.permission = cap;
                if !cap.skips_review() {
                    agent.saved_permission = agent.saved_permission.filter(|s| !s.skips_review());
                }
            }
        }
        self
    }
    /// Marks this agent commit scope as a save the person did not approve, at
    /// the connection's live permission. At Review the caller marks only a
    /// write whose owner needs no approval.
    pub fn saving_without_review(mut self) -> Self {
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.saving_without_review()));
        }
        if let Some(agent) = &mut self.agent {
            agent.saved_permission = Some(agent.permission);
        }
        self
    }
    /// Adds transport evidence without changing the sealed actor or grant.
    pub fn with_client_identity(mut self, client: Option<ClientIdentity>) -> Self {
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.with_client_identity(client.clone())));
        }
        if let Some(agent) = &mut self.agent {
            agent.client_identity = client;
        }
        self
    }
    /// Web for a browser session; the agent edge it came through otherwise,
    /// and `Job` for a queued job's call (`in_job`).
    pub fn channel(&self) -> Channel {
        if self.job {
            return Channel::Job;
        }
        self.agent
            .as_ref()
            .map_or(Channel::Web, |agent| agent.channel)
    }
    /// Marks the scope a queued job re-sealed for its person as the job
    /// door, so a contract that names its channels sees the job, not a
    /// browser. Descriptive only; it adds and removes no authority.
    pub fn in_job(mut self) -> Self {
        self.job = true;
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.in_job()));
        }
        self
    }
    /// Marks an agent scope as arriving over `/mcp` rather than `/api/v1`.
    /// Descriptive only; a browser scope is left as it is.
    pub fn over_mcp(mut self) -> Self {
        if let Some(agent) = &mut self.agent {
            agent.channel = Channel::Mcp;
        }
        if let Some(operator) = self.setup.take() {
            self.setup = Some(Box::new(operator.over_mcp()));
        }
        self
    }
    /// Attaches a step-up code the request carried. Bounded and trimmed; an
    /// empty or oversized value attaches nothing.
    pub fn presenting_step_up(mut self, code: &str) -> Self {
        let code = code.trim();
        self.step_up = (!code.is_empty() && code.len() <= 256).then(|| {
            Box::new(PresentedCode {
                value: code.to_owned(),
                accepted: std::sync::Arc::default(),
                window: false,
            })
        });
        // A tenant-setup scope's code is the operator's, checked on the
        // operator's own scope (Base Step-up); both carry the same proof.
        if let Some(operator) = &mut self.setup {
            operator.step_up.clone_from(&self.step_up);
        }
        self
    }
    /// The presented code, when accepted, also opens this browser session's
    /// step-up window. An empty presentation does nothing.
    pub fn opening_step_up_window(mut self) -> Self {
        if let Some(code) = &mut self.step_up {
            code.window = true;
        }
        if let Some(operator) = &mut self.setup {
            if let Some(code) = &mut operator.step_up {
                code.window = true;
            }
        }
        self
    }
    /// The code this request presented for step-up.
    pub fn step_up_code(&self) -> Option<&PresentedCode> {
        self.step_up.as_deref()
    }
    /// One-way evidence of the browser session that authenticated this page.
    /// A module may compare it with a stored binding, but must never expose it.
    pub fn browser_session_fingerprint(&self) -> Option<&[u8]> {
        match &self.sign_in {
            Some(SignIn::Session(hash)) => Some(hash),
            _ => None,
        }
    }
    /// What a company that requires its own sign-in checks, or `None` for a
    /// request the policy does not cover: a job, a system principal and an
    /// operator viewing as someone. An agent scope always has evidence, so one
    /// sealed without a recorded sign-in is held to the policy.
    fn sign_in_evidence(&self) -> Option<SignInEvidence<'_>> {
        if self.job || self.impersonator.is_some() || self.principal().is_some() {
            return None;
        }
        match &self.sign_in {
            Some(SignIn::Connection(link)) => Some(SignInEvidence::Connection(*link)),
            _ if self.agent.is_some() => Some(SignInEvidence::Connection(None)),
            Some(SignIn::Session(hash)) => Some(SignInEvidence::Session(hash)),
            None => None,
        }
    }
    pub fn mutation_context(&self, action: impl Into<String>) -> Context {
        // The operator console acting on this tenant's setup: the operator is
        // the actor, named with its own tenant, and the write lands in this
        // tenant's audit trail (ADR 36).
        if let Some(operator) = &self.setup {
            let mut context = operator.mutation_context(action);
            context.actor_tenant = Some(operator.tenant);
            context.tenant = self.tenant;
            return context;
        }
        // A principal's writes are system-attributed by name (`System ·
        // <principal>`); it never carries an impersonator or agent facet.
        if let Some(principal) = self.principal() {
            return Context::system(self.tenant, principal, action);
        }
        let mut context = Context::user(self.tenant, self.user(), action);
        if self.actor.kind == AccountKind::Customer {
            context.actor_role = Some("customer".into());
        }
        context.impersonator = self
            .impersonator
            .as_ref()
            .map(|impersonator| bilibi_database::Principal::user(impersonator.user));
        if let Some(agent) = &self.agent {
            context.trace_id.clone_from(&agent.trace);
            context.client_identity = agent
                .client_identity
                .as_ref()
                .map(|client| client.0.clone());
            context.agent_connection = Some(agent.connection);
            context.agent_self_report = agent.self_report.as_ref().map(|report| report.0.clone());
            context.agent_permission = agent
                .saved_permission
                .map(|permission| permission.code().into());
        }
        context
    }
}

/// A customer's proof on a portal request (ADR 16): the sealed `Scope` of a
/// customer account, with the Person it signs in as and, for a business
/// customer, the affiliation and company. Portal facades take this and filter
/// "my records" by `person()`, or by `organisation()` when it is present, so
/// the ids come from the proof, never from the request. A private individual
/// has no company: `organisation()` and `affiliation()` are `None`, and code
/// must then show only the Person's own records. It cannot be built from a
/// staff scope, a system principal, an agent or an impersonated session.
#[derive(Clone, Debug)]
pub struct PortalScope {
    scope: Scope,
    person: PersonId,
}
impl PortalScope {
    /// Seals a portal scope from a scope the host authenticated from a portal
    /// session. Refuses anything that is not a customer acting in person.
    pub fn seal(scope: Scope) -> Result<Self> {
        if scope.actor.kind != AccountKind::Customer
            || scope.principal().is_some()
            || scope.agent().is_some()
            || scope.impersonator().is_some()
        {
            return Err(Error::Unauthorized);
        }
        let person = scope.actor.person.ok_or(Error::Unauthorized)?;
        Ok(Self { scope, person })
    }
    /// The Person the customer signs in as; always present.
    pub fn person(&self) -> PersonId {
        self.person
    }
    /// The customer's company, through its affiliation; `None` for a private
    /// individual.
    pub fn organisation(&self) -> Option<OrganisationId> {
        self.scope.actor.organisation
    }
    /// The affiliation the customer signs in through; `None` for a private
    /// individual.
    pub fn affiliation(&self) -> Option<AffiliationId> {
        self.scope.actor.affiliation
    }
    /// The audit attribution of a write the customer makes: the customer
    /// itself, never an impersonator, agent or system principal (`seal`
    /// refuses those). A Domain's portal facade opens its
    /// `MutationTransaction` with this.
    pub fn mutation_context(&self, action: impl Into<String>) -> Context {
        self.scope.mutation_context(action)
    }
    /// The underlying scope, for the host and Core (sessions, step-up, the
    /// portal layout). A Domain's portal facade asks for its capability with
    /// `bilibi_authz::authorize_portal` and opens writes with
    /// [`PortalScope::mutation_context`] instead. A staff facade given this
    /// scope refuses: Authz never grants a staff capability to a customer.
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}

/// Live permission standing re-proved by the agent credential owner for the
/// scope's current tenant and workplace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentStanding {
    pub permission: AgentPermission,
    pub permission_cap: AgentPermission,
}

/// The credential owner rechecks an agent's live grant, bound by Core Agent
/// Access. Missing bindings refuse agent reproofs, never confer standing.
pub trait AgentVerifier: Send + Sync {
    fn verify<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, AgentStanding>;
}
/// The longest principal name a sealed scope carries: Audit's
/// `system_principal` column width.
const PRINCIPAL_MAX: usize = 100;
pub struct BrowserSessionEvidence<'a> {
    csrf: String,
    session_hash: &'a [u8],
}
impl<'a> BrowserSessionEvidence<'a> {
    pub fn new(csrf: String, session_hash: &'a [u8]) -> Self {
        Self { csrf, session_hash }
    }
}
#[derive(Clone, Default)]
pub struct Authentication {
    verifier: Arc<OnceLock<Arc<dyn ActorVerifier>>>,
    agents: Arc<OnceLock<Arc<dyn AgentVerifier>>>,
}
impl std::fmt::Debug for Authentication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authentication").finish_non_exhaustive()
    }
}
impl Authentication {
    pub fn bind_agents(
        &self,
        verifier: Arc<dyn AgentVerifier>,
    ) -> bilibi_module_registry::Result<()> {
        self.agents.set(verifier).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("duplicate agent verifier".into())
        })
    }
    /// Trusted boot seam. Duplicate and missing providers fail closed.
    pub fn bind(&self, verifier: Arc<dyn ActorVerifier>) -> bilibi_module_registry::Result<()> {
        self.verifier.set(verifier).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("duplicate actor verifier".into())
        })
    }
    pub fn ready(&self) -> bilibi_module_registry::Result<()> {
        self.verifier.get().map(|_| ()).ok_or_else(|| {
            bilibi_module_registry::RegistryError::Service("missing actor verifier".into())
        })
    }
    /// Whether `password` is the scope's own current password. Callers throttle
    /// and audit attempts; this grants nothing and a missing verifier refuses.
    pub async fn confirm_password(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        password: &str,
    ) -> Result<bool> {
        // The operator behind an impersonated session does not hold the
        // account's credential, and a re-proof must never be lent to them.
        // A system principal has no credential to confirm.
        if scope.impersonator().is_some() || scope.principal().is_some() {
            return Err(Error::Forbidden);
        }
        self.verifier
            .get()
            .ok_or(Error::Unauthorized)?
            .confirm_password(client, scope.tenant(), scope.user(), password)
            .await
    }
    /// Scoped live account evidence for routing and independent controls. This
    /// proves identity only; it seals no credential and grants no authority.
    pub async fn account_identity(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        account: i64,
    ) -> Result<AccountIdentity> {
        if account <= 0 {
            return Err(Error::Invalid);
        }
        self.verifier
            .get()
            .ok_or(Error::Unauthorized)?
            .verify(client, scope.tenant(), account)
            .await
    }
    pub async fn hold_staff_assignment(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        account: i64,
    ) -> Result<bool> {
        self.verifier
            .get()
            .ok_or(Error::Unauthorized)?
            .hold_staff_assignment(tx, scope.tenant(), account)
            .await
    }
    /// Which of `accounts` are live staff of the scope's tenant, in id order:
    /// the same standing as [`Authentication::account_identity`], for a list
    /// in one read. Evidence only, like `account_identity`.
    pub async fn live_staff(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        accounts: &[i64],
    ) -> Result<Vec<i64>> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        self.verifier
            .get()
            .ok_or(Error::Unauthorized)?
            .live_staff(client, scope.tenant(), accounts)
            .await
    }
    /// The live staff accounts among `accounts` of `scope`'s tenant as sealed
    /// scopes, in id order, for owner checks that name their company explicitly.
    /// Each scope carries the tenant and a staff actor, this authentication and
    /// no chosen company, CSRF value or display fields; it is never for display
    /// or for acting as the account. Non-staff, unknown and frozen accounts are
    /// left out, as [`Authentication::live_staff`] leaves them out.
    pub async fn live_staff_scopes(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        accounts: &[i64],
    ) -> Result<Vec<(i64, Scope)>> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let Some(row) = client
            .query_opt(
                "SELECT name FROM tenants WHERE id=$1 AND deleted_at IS NULL AND status='active'",
                &[&scope.tenant()],
            )
            .await?
        else {
            return Ok(Vec::new());
        };
        let tenant_name: String = row.get(0);
        let live = self.live_staff(client, scope, accounts).await?;
        Ok(live
            .into_iter()
            .map(|account| {
                let scope = Scope {
                    tenant: scope.tenant(),
                    actor: Actor {
                        user: account,
                        kind: AccountKind::Staff,
                        person: None,
                        organisation: None,
                        affiliation: None,
                        principal: None,
                    },
                    agent: None,
                    impersonator: None,
                    authentication: self.clone(),
                    job: false,
                    step_up: None,
                    deletion_phrase: None,
                    sign_in: None,
                    company: None,
                    pinned_company: None,
                    withheld: None,
                    tenant_name: tenant_name.clone(),
                    user_name: String::new(),
                    email: String::new(),
                    csrf: String::new(),
                    setup: None,
                };
                (account, scope)
            })
            .collect())
    }
    /// Authentication edge only: IDs must come from a durable credential/session.
    /// This method establishes identity; it grants no capabilities.
    pub async fn authenticate(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        csrf: String,
    ) -> Result<Scope> {
        self.authenticate_session(client, tenant, user, None, None, csrf)
            .await
    }
    /// Rehydrate a user job with the desk captured at enqueue. Unlike browser
    /// navigation, lost access refuses the work instead of selecting another desk.
    pub async fn authenticate_job(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        company: Option<i64>,
    ) -> Result<Scope> {
        let mut scope = self
            .authenticate_session(client, tenant, user, None, company, String::new())
            .await?;
        if company.is_some() && scope.current_company().map(OrganisationId::get) != company {
            return Err(Error::Unauthorized);
        }
        if company.is_none() {
            scope.company = None;
        }
        Ok(scope.in_job())
    }
    /// The AI connection edge. `link` is the external account link recorded
    /// when the person approved the connection, so a company that requires its
    /// own sign-in holds the connection to it as it holds a browser session.
    pub async fn authenticate_connection(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        company: Option<i64>,
        link: Option<i64>,
    ) -> Result<Scope> {
        self.authenticate_session_inner(
            client,
            tenant,
            user,
            None,
            company,
            (String::new(), Some(SignIn::Connection(link))),
        )
        .await
    }
    /// Re-prove an explicit workplace on the owner's connection, independently
    /// of which desk is currently selected. System owners retain their own policy.
    pub async fn require_work_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: OrganisationId,
    ) -> Result<()> {
        self.reprove_work_company(client, scope, company).await?;
        Ok(())
    }
    /// The scope of an AI connection that chose `company`: it works there
    /// while the account does, else in its default desk. A company that
    /// requires another sign-in is withheld, not replaced.
    pub async fn choose_work_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: OrganisationId,
    ) -> Result<Scope> {
        let mut chosen = scope.clone();
        chosen.company = Some(company);
        chosen.withheld = None;
        self.reprove(client, &chosen).await
    }
    /// Seals a provider-pinned AI connection to its single approved workplace.
    pub async fn pin_work_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: OrganisationId,
    ) -> Result<Scope> {
        let mut pinned = scope.clone();
        pinned.pinned_company = Some(company);
        pinned.company = Some(company);
        pinned.withheld = None;
        self.reprove(client, &pinned).await
    }
    pub async fn reprove_work_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        company: OrganisationId,
    ) -> Result<Scope> {
        self.reprove_inner(client, scope, Some(company)).await
    }
    pub async fn reprove_without_work_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Scope> {
        self.reprove_now(client, scope, None, true).await
    }
    /// The durable session edge: `impersonator` is the operator the session
    /// row names, never a value from the browser. Both accounts are re-proved
    /// live in the same tenant, so a removed or frozen operator ends the
    /// impersonated session as surely as a removed target does. `company` is
    /// the company the session row says the person chose to work in; it is
    /// kept on the scope only when the verifier confirms the account reaches
    /// it now (`ActorVerifier::reaches_company`), and otherwise dropped, so
    /// the scope selects the remembered or first valid desk.
    pub async fn authenticate_session(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        impersonator: Option<i64>,
        company: Option<i64>,
        csrf: String,
    ) -> Result<Scope> {
        self.authenticate_session_inner(client, tenant, user, impersonator, company, (csrf, None))
            .await
    }
    pub async fn authenticate_browser_session(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        impersonator: Option<i64>,
        company: Option<i64>,
        evidence: BrowserSessionEvidence<'_>,
    ) -> Result<Scope> {
        self.authenticate_session_inner(
            client,
            tenant,
            user,
            impersonator,
            company,
            (
                evidence.csrf,
                Some(SignIn::Session(evidence.session_hash.to_vec())),
            ),
        )
        .await
    }
    async fn authenticate_session_inner(
        &self,
        client: &dyn ProofClient,
        tenant: i64,
        user: i64,
        impersonator: Option<i64>,
        company: Option<i64>,
        evidence: (String, Option<SignIn>),
    ) -> Result<Scope> {
        let (csrf, sign_in) = evidence;
        let identity = |company| Identity {
            tenant,
            user,
            impersonator,
            company,
            sign_in: sign_in.clone(),
        };
        let work = self.identify(client, identity(company));
        let mut scope = remember(identity(company), Box::pin(work)).await?;
        // The desk this chose is the one the page's own checks name.
        let desk = scope.chosen_company().map(OrganisationId::get);
        if desk.is_some() && desk != company {
            scope = remember(identity(desk), async { Ok(scope) }).await?;
        }
        scope.csrf = csrf;
        Ok(scope)
    }
    /// The live scope of one account, without the request's CSRF value.
    async fn identify(&self, client: &dyn ProofClient, asked: Identity) -> Result<Scope> {
        let Identity {
            tenant,
            user,
            impersonator,
            company,
            sign_in,
        } = asked;
        if tenant <= 0 || user <= 0 || impersonator.is_some_and(|id| id <= 0 || id == user) {
            return Err(Error::Unauthorized);
        }
        let row = client
            .query_opt(
                "SELECT name FROM tenants WHERE id=$1 AND deleted_at IS NULL AND status='active'",
                &[&tenant],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        let verifier = self.verifier.get().ok_or(Error::Unauthorized)?;
        let identity = verifier.verify(client, tenant, user).await?;
        if identity.affiliation.is_some()
            && (identity.person.is_none() || identity.organisation.is_none())
        {
            return Err(Error::Unauthorized);
        }
        // A customer always stands on a Person (`users_customer_needs_person`).
        if identity.kind == AccountKind::Customer && identity.person.is_none() {
            return Err(Error::Unauthorized);
        }
        let impersonator = match impersonator {
            Some(operator) => {
                // Only staff impersonate, and nobody impersonates a customer.
                let operator_identity = verifier.verify(client, tenant, operator).await?;
                if operator_identity.kind != AccountKind::Staff
                    || identity.kind != AccountKind::Staff
                {
                    return Err(Error::Unauthorized);
                }
                Some(Impersonator {
                    user: operator,
                    name: operator_identity.name,
                })
            }
            None => None,
        };
        let mut scope = Scope {
            tenant,
            actor: Actor {
                user,
                kind: identity.kind,
                person: identity.person,
                organisation: identity.organisation,
                affiliation: identity.affiliation,
                principal: None,
            },
            agent: None,
            impersonator,
            authentication: self.clone(),
            job: false,
            step_up: None,
            deletion_phrase: None,
            sign_in,
            company: None,
            pinned_company: None,
            withheld: None,
            tenant_name: row.get(0),
            user_name: identity.name,
            email: identity.email,
            csrf: String::new(),
            setup: None,
        };
        // The chosen company is a request until its owner confirms the reach
        // on this connection; an id that is not even a company id is nothing.
        // A customer has no company switcher: its company is its affiliation's.
        let company = company.filter(|_| identity.kind == AccountKind::Staff);
        if let Some(company) = company.and_then(|id| OrganisationId::new(id).ok()) {
            select_company(verifier.as_ref(), client, &mut scope, company).await?;
        }
        if scope.company.is_none()
            && scope.withheld.is_none()
            && identity.kind == AccountKind::Staff
        {
            if let Some(company) = verifier.default_company(client, &scope).await? {
                select_company(verifier.as_ref(), client, &mut scope, company).await?;
            }
        }
        Ok(scope)
    }
    /// The trusted worker and verified-webhook edge for a named system principal (SP1): a sealed
    /// scope whose actor is the principal, with no account, party facet,
    /// agent, impersonator or step-up code, in a live tenant. Its CSRF value
    /// is fresh so no form check can match. Never a browser constructor: the
    /// principal comes from a worker's rehydrated job row, a schedule
    /// definition or a webhook registration, and `Authz` (`SystemAuthentication::for_system`) proves
    /// the declaration first. Identity only: the principal holds exactly its
    /// declared capabilities, less those denied in this tenant, which every
    /// decision re-reads.
    pub async fn for_principal(
        &self,
        client: &dyn ProofClient,
        tenant: i64,
        principal: &str,
    ) -> Result<Scope> {
        if tenant <= 0 || principal.is_empty() || principal.chars().count() > PRINCIPAL_MAX {
            return Err(Error::Unauthorized);
        }
        let row = client
            .query_opt(
                "SELECT name FROM tenants WHERE id=$1 AND deleted_at IS NULL AND status='active'",
                &[&tenant],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        Ok(Scope {
            tenant,
            actor: Actor {
                user: 0,
                kind: AccountKind::Staff,
                person: None,
                organisation: None,
                affiliation: None,
                principal: Some(principal.to_owned()),
            },
            agent: None,
            impersonator: None,
            authentication: self.clone(),
            job: false,
            step_up: None,
            deletion_phrase: None,
            sign_in: None,
            company: None,
            pinned_company: None,
            withheld: None,
            tenant_name: row.get(0),
            user_name: format!("System · {principal}"),
            email: String::new(),
            csrf: uuid::Uuid::new_v4().simple().to_string(),
            setup: None,
        })
    }
    /// Holds the portal account against suspension and revocation of its
    /// identity until the transaction ends. Re-prove the scope and hold its
    /// browser session separately.
    pub async fn hold_customer(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        portal: &PortalScope,
    ) -> Result<()> {
        let scope = portal.scope();
        let verifier = self.verifier.get().ok_or(Error::Unauthorized)?;
        tx.query_opt(
            "SELECT id FROM tenants WHERE id=$1 AND deleted_at IS NULL AND status='active' FOR SHARE",
            &[&scope.tenant()],
        )
        .await?
        .ok_or(Error::Unauthorized)?;
        verifier
            .hold_customer(tx, scope.tenant(), scope.user())
            .await
    }

    /// Re-proves a scope an edge already sealed, keeping its impersonator,
    /// agent facet, presented step-up code and typed deletion phrase: owners refresh eligibility with this rather than
    /// `authenticate`, which would drop the operator from the audit pair.
    pub async fn reprove(&self, client: &dyn ProofClient, scope: &Scope) -> Result<Scope> {
        self.reprove_inner(client, scope, None).await
    }

    /// One page load proves the same standing once; the request's own facts,
    /// which are no part of it, come from `scope` each time.
    async fn reprove_inner(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        target_company: Option<OrganisationId>,
    ) -> Result<Scope> {
        // These carry an operator's, an agent's or a principal's own facts,
        // which a kept scope would bring along.
        if scope.setup.is_some() || scope.agent.is_some() || scope.principal().is_some() {
            return self.reprove_now(client, scope, target_company, false).await;
        }
        let mut proved = scope
            .remembered(
                Reproof {
                    company: target_company.map(OrganisationId::get),
                },
                self.reprove_now(client, scope, target_company, false),
            )
            .await?;
        proved.csrf.clone_from(&scope.csrf);
        proved.step_up.clone_from(&scope.step_up);
        proved.deletion_phrase.clone_from(&scope.deletion_phrase);
        Ok(proved)
    }
    async fn reprove_now(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        target_company: Option<OrganisationId>,
        deskless: bool,
    ) -> Result<Scope> {
        // A tenant-setup scope is the operator's: prove the operator and the
        // target tenant again, keeping the operator's facts.
        if let Some(operator) = &scope.setup {
            let mut live = Box::pin(self.for_tenant_setup(client, operator, scope.tenant)).await?;
            if let Some(company) = target_company {
                if !reaches_work_company(client, &live, company).await? {
                    return Err(Error::Forbidden);
                }
                live.company = Some(company);
            }
            return Ok(live);
        }
        // A principal scope is re-sealed against the live tenant; it carries
        // no agent facet or step-up code to keep.
        if let Some(principal) = scope.principal() {
            if target_company.is_some() {
                return Err(Error::Forbidden);
            }
            return self.for_principal(client, scope.tenant(), principal).await;
        }
        let sign_in = if scope.job {
            None
        } else {
            scope.sign_in.clone()
        };
        let chosen = scope
            .chosen_company()
            .or_else(|| scope.withheld.as_ref().map(|withheld| withheld.id));
        let mut fresh = self
            .authenticate_session_inner(
                client,
                scope.tenant(),
                scope.user(),
                scope.impersonator().map(Impersonator::user),
                chosen.map(OrganisationId::get),
                (scope.csrf.clone(), sign_in),
            )
            .await?;
        if deskless || (scope.job && scope.chosen_company().is_none()) {
            fresh.company = None;
        }
        if scope.job && fresh.current_company() != scope.current_company() {
            return Err(Error::Unauthorized);
        }
        fresh.step_up.clone_from(&scope.step_up);
        fresh.deletion_phrase.clone_from(&scope.deletion_phrase);
        fresh.job = scope.job;
        fresh.pinned_company = scope.pinned_company;
        if let Some(bound) = fresh.pinned_company {
            if fresh.company != Some(bound) {
                fresh.company = None;
            }
        }
        if let Some(company) = target_company {
            if !reaches_work_company(client, &fresh, company).await? {
                return Err(Error::Forbidden);
            }
            fresh.company = Some(company);
        }
        if scope.company.is_some() && scope.withheld.is_some() {
            fresh.withheld.clone_from(&scope.withheld);
        }
        if deskless && (fresh.current_company().is_some() || fresh.pinned_company.is_some()) {
            return Err(Error::Forbidden);
        }
        // The request's own facts stay: its agent grant and channel, and a
        // step-up code it presented. The CSRF value is the scope's already;
        // the chosen or target company is proved before verifying the agent's
        // live grant and company-scoped role cap.
        fresh.agent.clone_from(&scope.agent);
        if fresh.agent().is_some() {
            let standing = self
                .agents
                .get()
                .ok_or(Error::Unauthorized)?
                .verify(client, &fresh)
                .await?;
            fresh = fresh
                .with_agent_permission(standing.permission)
                .with_agent_permission_cap(standing.permission_cap);
        }
        Ok(fresh)
    }
}

/// Works in `company` when the account's desk there stands and its sign-in
/// does, and withholds it from an AI connection when only the sign-in fails.
async fn select_company(
    verifier: &dyn ActorVerifier,
    client: &dyn ProofClient,
    scope: &mut Scope,
    company: OrganisationId,
) -> Result<()> {
    if reaches_work_company(client, scope, company).await? {
        scope.company = Some(company);
    } else if scope.is_ai_connection() && verifier.reaches_company(client, scope, company).await? {
        scope.withheld = Some(WithheldCompany {
            id: company,
            name: verifier.company_name(client, scope, company).await?,
        });
    }
    Ok(())
}

/// The refusal for `company` when it requires a sign-in this AI connection
/// does not satisfy; `None` otherwise.
pub async fn connection_sign_in_refusal(
    client: &dyn ProofClient,
    scope: &Scope,
    company: OrganisationId,
) -> Result<Option<String>> {
    if !scope.is_ai_connection() || satisfies_sign_in(client, scope, company).await? {
        return Ok(None);
    }
    let name = scope
        .authentication
        .verifier
        .get()
        .ok_or(Error::Unauthorized)?
        .company_name(client, scope, company)
        .await?;
    Ok(Some(WithheldCompany { id: company, name }.refusal()))
}

/// Whether the way this request's person signed in satisfies `company`'s
/// sign-in policy: the browser session, or the sign-in recorded on the AI
/// connection. A job, a system principal and an operator viewing as someone
/// are not held to it. A company that does not enforce company sign-in admits.
/// A desk is not required.
pub async fn satisfies_sign_in(
    client: &dyn ProofClient,
    scope: &Scope,
    company: OrganisationId,
) -> Result<bool> {
    let Some(evidence) = scope.sign_in_evidence() else {
        return Ok(true);
    };
    let verifier = scope
        .authentication
        .verifier
        .get()
        .ok_or(Error::Unauthorized)?;
    let question = SignInPolicy {
        tenant: scope.tenant,
        user: scope.actor.user,
        company: company.get(),
        sign_in: match &evidence {
            SignInEvidence::Session(hash) => SignIn::Session(hash.to_vec()),
            SignInEvidence::Connection(link) => SignIn::Connection(*link),
        },
    };
    remember(
        question,
        verifier.satisfies_sign_in(client, scope, company, evidence),
    )
    .await
}

/// Whether the account works in `company` now, by desk, and signed in the way
/// that company requires ([`satisfies_sign_in`]). A provider-pinned AI
/// connection works only in its pinned company.
pub async fn reaches_work_company(
    client: &dyn ProofClient,
    scope: &Scope,
    company: OrganisationId,
) -> Result<bool> {
    if scope.pinned_company.is_some_and(|bound| bound != company) {
        return Ok(false);
    }
    let verifier = scope
        .authentication
        .verifier
        .get()
        .ok_or(Error::Unauthorized)?;
    let reaches = async {
        Ok(verifier.reaches_company(client, scope, company).await?
            && satisfies_sign_in(client, scope, company).await?)
    };
    let question = Workplace {
        company: company.get(),
    };
    scope.remembered(question, reaches).await
}

/// Explicit persistent operator identity; tenant IDs and grant_all do not imply it.
#[derive(Clone, Debug)]
pub struct OperatorProof {
    scope: Scope,
}
impl OperatorProof {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}

/// A capability decision for Tenancy's own screens, on top of operator
/// identity. Authz sits above Tenancy, so it binds the implementation at boot
/// (`authorize_operator`: both requirements, each independently logged) and
/// Tenancy never imports it. `Err(Forbidden)` is a refusal to show, not a fault.
pub trait OperatorAuthorizer: Send + Sync {
    /// Bound policy for the child granting parent access. Missing policy denies.
    fn require_oversight_grant<'a>(&'a self, _scope: &'a Scope) -> ProofFuture<'a, ()> {
        Box::pin(async { Err(Error::Forbidden) })
    }
    fn authorize_operator_in<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        key: &'a str,
    ) -> ProofFuture<'a, OperatorProof>;

    /// [`OperatorAuthorizer::authorize_operator_in`] on the caller's
    /// connection, outside a transaction.
    fn authorize_operator<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
        scope: &'a Scope,
        key: &'a str,
    ) -> ProofFuture<'a, OperatorProof>;

    /// One capability decision for `scope` on the caller's connection (Authz
    /// `authorize_proof`): the way a module below Authz (Settings) enforces a
    /// capability on a sealed scope, including a system principal's named
    /// grant. `Err(Forbidden)` is a refusal, logged by the implementation.
    fn authorize_scope_in<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        key: &'a str,
    ) -> ProofFuture<'a, ()>;
}
/// `base/tenancy.authorization`: once-bound; without a binding every decision
/// refuses and boot is refused by the readiness check.
#[derive(Default)]
pub struct Authorization {
    authorizer: OnceLock<Arc<dyn OperatorAuthorizer>>,
}
impl Authorization {
    pub fn bind(
        &self,
        authorizer: Arc<dyn OperatorAuthorizer>,
    ) -> bilibi_module_registry::Result<()> {
        self.authorizer.set(authorizer).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("duplicate operator authorizer".into())
        })
    }
    pub fn ready(&self) -> bilibi_module_registry::Result<()> {
        self.authorizer.get().map(|_| ()).ok_or_else(|| {
            bilibi_module_registry::RegistryError::Service("missing operator authorizer".into())
        })
    }
    pub async fn authorize_operator_in(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        key: &str,
    ) -> Result<OperatorProof> {
        self.authorizer
            .get()
            .ok_or(Error::Forbidden)?
            .authorize_operator_in(tx, scope, key)
            .await
    }
    pub async fn authorize_operator(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        key: &str,
    ) -> Result<OperatorProof> {
        self.authorizer
            .get()
            .ok_or(Error::Forbidden)?
            .authorize_operator(client, scope, key)
            .await
    }
    /// Enforces `key` for `scope` on the caller's connection through the
    /// bound Authz decision; without a binding every decision refuses.
    pub async fn authorize_scope(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        key: &str,
    ) -> Result<()> {
        self.authorizer
            .get()
            .ok_or(Error::Forbidden)?
            .authorize_scope_in(client, scope, key)
            .await
    }
}
/// Whether the scope's tenant is the live, marked platform operator's, asked
/// once in a page load.
pub async fn in_operator_tenant(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    let marked = async {
        Ok(client
            .query_opt("SELECT t.id FROM tenants t JOIN platform_operator o ON o.tenant_id=t.id WHERE o.singleton=true AND t.id=$1 AND t.status='active' AND t.deleted_at IS NULL", &[&scope.tenant()])
            .await?
            .is_some())
    };
    scope.remembered(OperatorTenant, marked).await
}
async fn require_operator_marker(client: &dyn ProofClient, scope: &Scope) -> Result<()> {
    in_operator_tenant(client, scope)
        .await?
        .then_some(())
        .ok_or(Error::Forbidden)
}
pub async fn prove_operator(client: &dyn ProofClient, scope: &Scope) -> Result<OperatorProof> {
    // Operator standing is an account's: a principal decides a platform
    // capability through Authz's own operator gate and never holds a proof
    // that administers tenants or writes global settings. A customer is
    // never the operator (ADR 16).
    if scope.principal().is_some() || scope.actor.kind != AccountKind::Staff {
        return Err(Error::Forbidden);
    }
    require_operator_marker(client, scope).await?;
    let fresh = scope.authentication.reprove(client, scope).await?;
    Ok(OperatorProof { scope: fresh })
}

/// The installation owner, proved for one unit of work: see [`prove_owner`].
#[derive(Clone, Debug)]
pub struct OwnerProof {
    scope: Scope,
}
impl OwnerProof {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}
/// Owner standing belongs to the person named by the live bootstrap receipt,
/// including an agent acting for that person. Impersonation never holds it.
/// Reproof checks account eligibility and agent revocation on this connection;
/// no stored flag, role or capability confers ownership.
pub async fn prove_owner(client: &dyn ProofClient, scope: &Scope) -> Result<OwnerProof> {
    // Owner standing belongs to a person; neither an operator behind an
    // impersonated session nor a system principal holds it, and a customer
    // is never the owner (ADR 16).
    if scope.impersonator().is_some()
        || scope.principal().is_some()
        || scope.actor.kind != AccountKind::Staff
    {
        return Err(Error::Forbidden);
    }
    require_operator_marker(client, scope).await?;
    let verifier = scope
        .authentication
        .verifier
        .get()
        .ok_or(Error::Unauthorized)?;
    let named = async {
        match verifier
            .lock_owner(client, scope.tenant(), scope.user())
            .await
        {
            Ok(()) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        }
    };
    if !scope.remembered(OwnerReceipt, named).await? {
        return Err(Error::Forbidden);
    }
    let fresh = scope.authentication.reprove(client, scope).await?;
    if fresh.actor().kind() != AccountKind::Staff {
        return Err(Error::Forbidden);
    }
    Ok(OwnerProof { scope: fresh })
}

/// Whether the signed-in account should see the Ownership tab in My settings:
/// the current installation owner or the named recipient of an active offer.
/// Impersonated sessions, system principals and customer accounts never see it.
pub async fn ownership_visible(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    if scope.impersonator().is_some()
        || scope.principal().is_some()
        || scope.actor.kind != AccountKind::Staff
    {
        return Ok(false);
    }
    match require_operator_marker(client, scope).await {
        Ok(()) => {}
        Err(Error::Forbidden) => return Ok(false),
        Err(error) => return Err(error),
    }
    let Some(verifier) = scope.authentication.verifier.get() else {
        return Ok(false);
    };
    verifier
        .ownership_visible(client, scope.tenant(), scope.user())
        .await
}

inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/tenancy", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/database", "base/party_ids", "base/module_registry"],
        migrations: &[
            ("005-tenancy-operator", include_str!("../migrations/005-operator.sql")),
            ("009-tenancy-hierarchy", include_str!("../migrations/009-hierarchy.sql")),
            ("base-tenancy-010-oversight", include_str!("../migrations/010-oversight.sql")),
            ("base-tenancy-013-stage-suspended-tenants", include_str!("../migrations/013-stage-suspended-tenants.sql")),
            ("base-tenancy-011-status", include_str!("../migrations/011-status.sql")),
            ("base-tenancy-014-restore-suspended-tenants", include_str!("../migrations/014-restore-suspended-tenants.sql")),
            ("base-tenancy-012-name-version", include_str!("../migrations/012-name-version.sql")),
        ],
        services: &[
            bilibi_module_registry::Service { id: "base/tenancy.authentication", factory: |_| Ok(Arc::new(Authentication::default())) },
            bilibi_module_registry::Service { id: "base/tenancy.parties", factory: |_| Ok(Arc::new(PartyProofs::default())) },
            bilibi_module_registry::Service { id: "base/tenancy.authorization", factory: |_| Ok(Arc::new(Authorization::default())) },
            bilibi_module_registry::Service { id: OVERSIGHT, factory: |services| Ok(Arc::new(Oversight::new(services.get("base/tenancy.authorization")?))) },
            bilibi_module_registry::Service { id: "base/tenancy.tenants", factory: |services| Ok(Arc::new(admin::Tenants::new(
                services.get("base/tenancy.authorization")?,
            ))) },
        ],
    }
}
inventory::submit! {
    bilibi_module_registry::Ready { module: "base/tenancy", check: |services| {
        services.get::<Authentication>("base/tenancy.authentication")?.ready()?;
        services.get::<Authorization>("base/tenancy.authorization")?.ready()
    } }
}
