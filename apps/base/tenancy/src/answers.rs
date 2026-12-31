//! Access answers kept for one page load. The rule is in Base Authz's README,
//! "One page load asks once"; Database says when an answer may be reused
//! (`bilibi_database::page_load`).
use crate::{AccountKind, AgentFacet, AgentPermission, Channel, Scope, SignIn};
use bilibi_database::{page_load::answers, Result};
use std::{future::Future, hash::Hash};

/// A question about what a scope may do or reach, naming everything beside
/// the scope that its answer depends on: the capability, the company, the
/// record. The type belongs to the module that asks, so two modules can never
/// read each other's answers.
pub trait AccessQuestion: Eq + Hash + Send + 'static {
    type Answer: Clone + Send + 'static;
}

/// Who a session or a connection signs in, and the desk it asks for. A page
/// proves this when the request arrives and again before it shows anything.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Identity {
    pub(crate) tenant: i64,
    pub(crate) user: i64,
    pub(crate) impersonator: Option<i64>,
    pub(crate) company: Option<i64>,
    pub(crate) sign_in: Option<SignIn>,
}
/// The account's standing, in `company` or at the scope's own desk.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Reproof {
    pub(crate) company: Option<i64>,
}
impl AccessQuestion for Reproof {
    type Answer = Scope;
}
/// Whether the way the person signed in satisfies the company's sign-in
/// policy. It names all it depends on, so the check that seals a scope and the
/// page's own share one answer.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct SignInPolicy {
    pub(crate) tenant: i64,
    pub(crate) user: i64,
    pub(crate) company: i64,
    pub(crate) sign_in: SignIn,
}
/// Whether the account may work in the company.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Workplace {
    pub(crate) company: i64,
}
impl AccessQuestion for Workplace {
    type Answer = bool;
}
/// Whether the scope's tenant is the platform operator's.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct OperatorTenant;
impl AccessQuestion for OperatorTenant {
    type Answer = bool;
}
/// Whether the bootstrap receipt names the account.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct OwnerReceipt;
impl AccessQuestion for OwnerReceipt {
    type Answer = bool;
}

/// Everything of a scope an answer may depend on.
#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Standing {
    tenant: i64,
    user: i64,
    customer: bool,
    person: Option<i64>,
    organisation: Option<i64>,
    affiliation: Option<i64>,
    principal: Option<String>,
    impersonator: Option<i64>,
    agent: Option<AgentStanding>,
    company: Option<i64>,
    pinned_company: Option<i64>,
    withheld: Option<i64>,
    sign_in: Option<SignIn>,
    job: bool,
    setup: Option<Box<Standing>>,
}
#[derive(Eq, Hash, PartialEq)]
struct AgentStanding {
    connection: i64,
    channel: &'static str,
    session: Option<Vec<u8>>,
    permission: &'static str,
    cap: &'static str,
    saved: Option<&'static str>,
}
impl Standing {
    // Both patterns name every field, so a new one does not compile until
    // someone decides whether an answer depends on it.
    fn of(scope: &Scope) -> Self {
        let Scope {
            tenant,
            actor,
            agent,
            impersonator,
            authentication: _,
            job,
            step_up: _,
            deletion_phrase: _,
            sign_in,
            company,
            pinned_company,
            withheld,
            tenant_name: _,
            user_name: _,
            email: _,
            csrf: _,
            setup,
        } = scope;
        Self {
            tenant: *tenant,
            user: actor.user,
            customer: actor.kind == AccountKind::Customer,
            person: actor.person.map(|id| id.get()),
            organisation: actor.organisation.map(|id| id.get()),
            affiliation: actor.affiliation.map(|id| id.get()),
            principal: actor.principal.clone(),
            impersonator: impersonator.as_ref().map(|operator| operator.user),
            agent: agent.as_ref().map(AgentStanding::of),
            company: company.map(|id| id.get()),
            pinned_company: pinned_company.map(|id| id.get()),
            withheld: withheld.as_ref().map(|withheld| withheld.id.get()),
            sign_in: sign_in.clone(),
            job: *job,
            setup: setup
                .as_deref()
                .map(|operator| Box::new(Self::of(operator))),
        }
    }
}
impl AgentStanding {
    fn of(facet: &AgentFacet) -> Self {
        let AgentFacet {
            connection,
            handle: _,
            trace: _,
            channel,
            self_report: _,
            client_identity: _,
            browser_session_hash,
            permission,
            permission_cap,
            saved_permission,
        } = facet;
        Self {
            connection: *connection,
            channel: Channel::as_str(*channel),
            session: browser_session_hash.clone(),
            permission: permission.code(),
            cap: permission_cap.code(),
            saved: saved_permission.map(AgentPermission::code),
        }
    }
}

/// Whether an answer given now is kept for the rest of a page load, so that a
/// question may read at once what the page will ask next.
pub fn remembering() -> bool {
    answers::remembering()
}

impl Scope {
    /// The answer this page load already has for `question` about this scope,
    /// or the one `ask` reads now. Outside a page load, and from the start of
    /// a write until it ends, `ask` always runs.
    ///
    /// Only for an answer about access, and only when `question` names all it
    /// depends on beside the scope. Keep a refusal as a value: an error is
    /// never kept.
    ///
    /// A plain function that boxes `ask`: these nest inside every page, and an
    /// unoptimised build would hold each one twice on the worker stack (#965).
    pub fn remembered<Q: AccessQuestion, F>(
        &self,
        question: Q,
        ask: F,
    ) -> impl Future<Output = Result<Q::Answer>>
    where
        F: Future<Output = Result<Q::Answer>>,
    {
        answers::remember((Standing::of(self), question), Box::pin(ask))
    }
    /// Runs `record`, which writes the evidence of one decision, unless this
    /// page load already wrote the same evidence for this scope.
    pub fn recorded_once<E, F>(&self, evidence: E, record: F) -> impl Future<Output = Result<()>>
    where
        E: Eq + Hash + Send + 'static,
        F: Future<Output = Result<()>>,
    {
        answers::once((Standing::of(self), evidence), Box::pin(record))
    }
}
