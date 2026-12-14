//! Pages as callers of operation contracts (ADR 01). A page's write event
//! invokes the contract the agent doors call, through the same validation,
//! capability check, owner preview, audited transaction, version fence and
//! step-up; the page keeps its own rendering and live patching.
//!
//! Each page service declares its write events once (Module Registry's
//! `PageWrites`, so Base modules below this one can declare too): the
//! contract each event calls, and the events still writing through a facade
//! as a listed, visible allowance (`Pending`). The host dispatches every
//! live event under the permit this declaration gives
//! (`bilibi_database::page_write`), so a business write the declaration does
//! not cover is refused.
use crate::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Definitions, Handler, RegisteredDefinitions, RegisteredOperation, Registry, Result,
    DEFINITIONS,
};
use bilibi_database::{
    page_write::{self, Permit},
    Db,
};
use bilibi_module_registry::{
    contributions::{Embed, PageWrites, Pending, Route, EMBEDS, HOST_WRITES, PAGE_WRITES, ROUTES},
    Catalog, Entry, RegistryError,
};
use bilibi_session::Sessions;
use bilibi_tenancy::{Channel, ProofFuture, Scope};
use bilibi_ui::{page::LiveBody, StatusKind};
use serde_json::{Map, Value};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio_postgres::Transaction;

pub const SERVICE: &str = "base/agent_api.pages";

const REFUSED: &str = "page.refused";

tokio::task_local! {
    /// Why contract calls of the page event being handled were refused.
    static CONTRACT_REFUSALS: RefCell<Vec<Map<String, Value>>>;
}

/// What [`watching`] saw while a page handled one event.
pub struct Watched {
    refusals: Vec<Map<String, Value>>,
    committed: bool,
}

/// Runs a host's handling of one page event, keeping why its contract calls
/// were refused and whether it committed anything.
pub fn watching<F: Future>(update: F) -> impl Future<Output = (F::Output, Watched)> {
    CONTRACT_REFUSALS.scope(RefCell::default(), async {
        let committed = Arc::new(AtomicBool::new(false));
        let output = page_write::observing(committed.clone(), update).await;
        let watched = Watched {
            refusals: CONTRACT_REFUSALS.with(RefCell::take),
            committed: committed.load(Ordering::Relaxed),
        };
        (output, watched)
    })
}

/// The event's save was refused because the record had changed, which the host
/// found before the page called a contract.
pub fn note_conflict() {
    let _ = CONTRACT_REFUSALS.try_with(|refusals| {
        let mut refusals = refusals.borrow_mut();
        if !refusals.iter().any(is_conflict) {
            refusals.push(crate::refusal::class("conflict"));
        }
    });
}

/// The host is saving again after a conflict, which is no refusal of its own.
pub fn retrying() {
    let _ = CONTRACT_REFUSALS
        .try_with(|refusals| refusals.borrow_mut().retain(|why| !is_conflict(why)));
}

fn is_conflict(why: &Map<String, Value>) -> bool {
    why.get("error").and_then(Value::as_str) == Some("conflict")
}

fn note(outcome: &Result<Value>) {
    let _ = CONTRACT_REFUSALS.try_with(|refusals| {
        let mut refusals = refusals.borrow_mut();
        if refusals.len() < crate::refusal::KEPT {
            refusals.extend(crate::refusal::of(outcome.as_ref()));
        }
    });
}

/// One handled page event: its page or panel, its name, whether it was
/// declared to write, and the errors painted before it.
pub struct Handled<'a> {
    pub service: &'a str,
    pub event: &'a str,
    pub writes: bool,
    pub painted: &'a [String],
}

/// Records a page event in Base Audit for each way it was refused or failed:
/// the host got an error, a contract call was refused, or the reply shows an
/// error this event raised. An error painted before the event counts again
/// only when a write event committed nothing. The record names the page, the
/// event and why; never what was posted.
pub async fn record(
    db: &mut Db,
    scope: &Scope,
    handled: Handled<'_>,
    answer: &bilibi_database::Result<LiveBody>,
    watched: Watched,
) {
    let mut refusals = watched.refusals;
    match answer {
        Err(error) => {
            if let Some(why) = crate::refusal::database(error) {
                if !refusals.iter().any(|seen| seen["error"] == why["error"]) {
                    refusals.push(why);
                }
            }
        }
        Ok(body) => {
            let again = handled.writes && !watched.committed;
            let mut shown: Vec<String> = [&body.notice, &body.flash]
                .into_iter()
                .flatten()
                .filter(|(kind, message)| *kind == StatusKind::Error && !message.is_empty())
                .map(|(_, message)| message.clone())
                .collect();
            shown.extend(
                bilibi_ui::painted_errors(&body.html)
                    .into_iter()
                    .filter(|message| again || !handled.painted.contains(message)),
            );
            let mut messages: Vec<String> = Vec::new();
            for message in shown {
                if !messages.contains(&message) {
                    messages.push(message);
                }
            }
            if refusals.is_empty() {
                refusals = messages
                    .iter()
                    .map(|message| {
                        crate::refusal::reason(crate::refusal::class("rejected"), message)
                    })
                    .collect();
            } else if let Some(message) = messages.first() {
                for why in &mut refusals {
                    if !why.contains_key("reason") {
                        *why = crate::refusal::reason(std::mem::take(why), message);
                    }
                }
            }
        }
    }
    // The browser names the event: keep only what a declared one looks like.
    let event = handled.event;
    let named = (1..=64).contains(&event.len())
        && event
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-/".contains(&byte));
    for mut payload in refusals {
        payload.insert("page".into(), handled.service.into());
        payload.insert("event".into(), if named { event } else { "unknown" }.into());
        crate::refusal::write(db, scope, REFUSED, payload).await;
    }
}

/// A shared page explicitly accepts contributed owner operations. The page
/// owner declares the family; each operation owner binds only its own write.
pub const PAGE_FAMILIES: &str = "base/agent_api.page_families";
pub const PAGE_BINDINGS: &str = "base/agent_api.page_bindings";
pub struct PageFamily {
    pub service: &'static str,
    pub event_prefix: &'static str,
}
pub struct PageBinding {
    pub service: &'static str,
    pub event: &'static str,
    pub contract: &'static str,
}
fn validate_families(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let family = entry.get::<PageFamily>()?;
        if !family
            .service
            .starts_with(&format!("{}.", entry.provenance.module))
            || family.event_prefix.is_empty()
        {
            return Err(invalid(
                entry,
                "has a foreign service or empty event prefix",
            ));
        }
    }
    Ok(())
}
fn validate_bindings(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let binding = entry.get::<PageBinding>()?;
        if !binding
            .contract
            .starts_with(&format!("{}.", entry.provenance.module.replace('/', ".")))
            || binding.event.is_empty()
        {
            return Err(invalid(entry, "binds a foreign contract or empty event"));
        }
    }
    Ok(())
}
inventory::submit! {bilibi_module_registry::Consumer::new::<PageFamily>(PAGE_FAMILIES,"base/agent_api",validate_families)}
inventory::submit! {bilibi_module_registry::Consumer::new::<PageBinding>(PAGE_BINDINGS,"base/agent_api",validate_bindings)}

fn invalid(entry: &Entry, reason: &str) -> RegistryError {
    RegistryError::Contribution(format!(
        "page writes {} at {}:{} {reason}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

fn shared_write(operation: &RegisteredOperation) -> bool {
    let definition = operation.definition;
    matches!(definition.handler, Handler::SafeWrite(_))
        && [Channel::Web, Channel::Api, Channel::Mcp]
            .into_iter()
            .all(|channel| definition.channels.allows(channel))
}

struct Bindings {
    extensions: BTreeMap<(&'static str, &'static str), &'static str>,
    writes: BTreeMap<&'static str, &'static PageWrites>,
}

impl Bindings {
    fn from_catalog(
        catalog: &Catalog,
        operations: &BTreeMap<&'static str, RegisteredOperation>,
    ) -> bilibi_module_registry::Result<Self> {
        let pages: BTreeSet<&str> = catalog
            .entries::<Route>(ROUTES)?
            .iter()
            .map(|entry| entry.get::<Route>().map(|route| route.service))
            .chain(
                catalog
                    .entries::<Embed>(EMBEDS)?
                    .iter()
                    .map(|entry| entry.get::<Embed>().map(|embed| embed.service)),
            )
            .collect::<bilibi_module_registry::Result<_>>()?;
        let mut writes = BTreeMap::new();
        for entry in catalog.entries::<PageWrites>(PAGE_WRITES)? {
            let declared = entry.get::<PageWrites>()?;
            if !pages.contains(declared.service) {
                return Err(invalid(entry, "names no route or embed service"));
            }
            for (event, key) in declared.contracts {
                let write = operations.get(key).is_some_and(shared_write);
                if !write {
                    return Err(invalid(
                        entry,
                        &format!("event {event} needs {key} to be a registered write open to Web, API and MCP"),
                    ));
                }
            }
            writes.insert(declared.service, declared);
        }
        let families = catalog.entries::<PageFamily>(PAGE_FAMILIES)?;
        let mut extensions = BTreeMap::new();
        for entry in catalog.entries::<PageBinding>(PAGE_BINDINGS)? {
            let binding = entry.get::<PageBinding>()?;
            let accepted = families.iter().any(|family| {
                family.get::<PageFamily>().is_ok_and(|f| {
                    f.service == binding.service && binding.event.starts_with(f.event_prefix)
                })
            });
            let owned = operations.get(binding.contract).is_some_and(|op| {
                op.provenance.module == entry.provenance.module && shared_write(op)
            });
            if !accepted
                || !owned
                || !pages.contains(binding.service)
                || !writes.contains_key(binding.service)
                || extensions
                    .insert((binding.service, binding.event), binding.contract)
                    .is_some()
                || writes
                    .get(binding.service)
                    .is_some_and(|w| w.contracts.iter().any(|(event, _)| *event == binding.event))
            {
                return Err(invalid(
                    entry,
                    "has no opted-in page, duplicates an event, or names no owner write",
                ));
            }
        }
        Ok(Self { extensions, writes })
    }
}

inventory::submit! { bilibi_module_registry::Contribution::new(HOST_WRITES, "base/agent_api.host", bilibi_module_registry::Provenance { module: "base/agent_api", source: file!(), line: line!() }, &PageWrites {
    service: "base/agent_api.host",
    contracts: &[
        ("/session/tenant", "core.agent.tenant.switch"),
        ("/session/company", "core.agent.company.switch"),
        ("/preferences", "view-state"),
        ("/api/pins/toggle", "view-state"),
        ("/api/pins/reorder", "view-state"),
    ],
    pending: Pending::Multiple(&[
        Pending::Temporary { events: &["/logout", "/portal/sign-out"], reason: "Ending the browser session remains a browser action.", issue: "https://github.com/BelimbingProject/bilibi/issues/1011" },
        Pending::HumanOnly { events: &["/admin/impersonate/{id}", "/admin/impersonate/leave"], reason: "Impersonation changes the person's browser identity." },
    ]),
}) }

/// Validate and list the browser write declarations in a linked composition.
pub fn inventory(catalog: &Catalog) -> bilibi_module_registry::Result<Vec<String>> {
    let definitions =
        RegisteredDefinitions::from_entries(catalog.entries::<Definitions>(DEFINITIONS)?)?;
    let bindings = Bindings::from_catalog(catalog, &definitions.operations)?;
    let mut rows = Vec::new();
    let host_writes = catalog.entries::<PageWrites>(HOST_WRITES)?;
    let host_writes = host_writes
        .iter()
        .map(|entry| {
            entry
                .get::<PageWrites>()
                .map(|writes| (writes.service, writes))
        })
        .collect::<bilibi_module_registry::Result<Vec<_>>>()?;
    let all_writes = bindings.writes.into_iter().chain(host_writes);
    for (service, writes) in all_writes {
        rows.extend(writes.contracts.iter().map(|&(event, key)| {
            if key == "view-state" {
                format!("{service}\t{event}\tview-state")
            } else {
                format!("{service}\t{event}\toperation\t{key}")
            }
        }));
        for allowance in writes.pending.entries() {
            match allowance {
                Pending::Temporary {
                    events,
                    reason,
                    issue,
                } => rows.extend(
                    events
                        .iter()
                        .map(|event| format!("{service}\t{event}\ttemporary\t{reason}\t{issue}")),
                ),
                Pending::HumanOnly { events, reason } => rows.extend(
                    events
                        .iter()
                        .map(|event| format!("{service}\t{event}\thuman-only\t{reason}")),
                ),
                Pending::None | Pending::Multiple(_) => {
                    return Err(RegistryError::Contribution(format!(
                        "page writes {service} has an unclassified allowance"
                    )))
                }
            }
        }
    }
    rows.extend(
        bindings
            .extensions
            .into_iter()
            .map(|((service, event), key)| format!("{service}\t{event}\toperation\t{key}")),
    );
    rows.sort_unstable();
    Ok(rows)
}

/// The page caller: one facade for every page that invokes a contract.
pub struct PageContracts {
    registry: Arc<Registry>,
    plans: Arc<Plans>,
    sessions: Arc<Sessions>,
    bindings: Bindings,
}

/// One page write: who asks (the live request's scope and session), from
/// which page event, and the contract the page declared for it.
pub struct Call<'a> {
    pub scope: &'a Scope,
    /// The live request's credential (`LiveRequest::credential`).
    pub credential: &'a str,
    pub service: &'static str,
    pub event: &'a str,
    pub contract: &'static str,
}

impl PageContracts {
    pub fn new(
        registry: Arc<Registry>,
        plans: Arc<Plans>,
        sessions: Arc<Sessions>,
        catalog: &Catalog,
    ) -> bilibi_module_registry::Result<Self> {
        let bindings = Bindings::from_catalog(catalog, &registry.operations)?;
        Ok(Self {
            bindings,
            registry,
            plans,
            sessions,
        })
    }

    /// What the host lets a page event write. An undeclared service or
    /// event may write nothing.
    pub fn permit(&self, service: &str, event: &str) -> Permit {
        if let Some(key) = self.bindings.extensions.get(&(service, event)) {
            return Permit::Contracts(vec![*key]);
        }
        let Some(writes) = self.bindings.writes.get(service) else {
            return Permit::Contracts(Vec::new());
        };
        if writes
            .pending
            .entries()
            .iter()
            .any(|allowance| match allowance {
                Pending::Temporary { events, .. } | Pending::HumanOnly { events, .. } => {
                    events.contains(&event)
                }
                Pending::None | Pending::Multiple(_) => false,
            })
        {
            return Permit::Pending;
        }
        Permit::Contracts(
            writes
                .contracts
                .iter()
                .filter(|(name, _)| *name == event)
                .map(|(_, key)| *key)
                .collect(),
        )
    }

    /// A read contract, called directly: the same validation and logged
    /// capability decision as the agent doors.
    pub async fn read(
        &self,
        db: &mut Db,
        scope: &Scope,
        key: &str,
        input: &Value,
    ) -> Result<Value> {
        self.registry.read(db, scope, key, input).await
    }

    /// A form the person has just reviewed on the page: the owner's preview
    /// and commit in one transaction (`Plans::submit`). Answers the result
    /// envelope, or the owner's refusal typed (`InvalidInput`, `Forbidden`,
    /// `Backend(Conflict)`, `Backend(StepUpRequired)` …).
    pub async fn submit(&self, db: &mut Db, call: &Call<'_>, input: Value) -> Result<Value> {
        let op = self.declared(call, input)?;
        let session = self.session(call);
        let authority = self.authority(call, &session);
        let result = page_write::contract(
            call.contract,
            self.plans.submit(db, call.scope, authority.as_ref(), &op),
        )
        .await;
        note(&result);
        if result.as_ref().is_err_and(crate::Error::is_conflict) {
            bilibi_ui::inline::InlineRead::mark_stale();
        }
        result
    }

    /// Commit a form's repeated inputs as one atomic write of the same contract.
    pub async fn submit_many(
        &self,
        db: &mut Db,
        call: &Call<'_>,
        inputs: Vec<Value>,
    ) -> Result<Value> {
        let operations = inputs
            .into_iter()
            .map(|input| self.declared(call, input))
            .collect::<Result<Vec<_>>>()?;
        let session = self.session(call);
        let authority = self.authority(call, &session);
        let result = page_write::contract(
            call.contract,
            self.plans
                .commit(db, call.scope, authority.as_ref(), &operations),
        )
        .await;
        note(&result);
        if result.as_ref().is_err_and(crate::Error::is_conflict) {
            bilibi_ui::inline::InlineRead::mark_stale();
        }
        result
    }

    /// The review half of a confirmation: the owner's dry-run preview. The
    /// page keeps the input server-side and shows the review.
    pub async fn preview(&self, db: &mut Db, call: &Call<'_>, input: Value) -> Result<Value> {
        let op = self.declared(call, input)?;
        let session = self.session(call);
        let authority = self.authority(call, &session);
        let result = self
            .plans
            .preview(db, authority.as_ref(), std::slice::from_ref(&op))
            .await;
        note(&result);
        result
    }

    /// Rechecks and commits a reviewed confirmation with the same input.
    pub async fn commit(&self, db: &mut Db, call: &Call<'_>, input: Value) -> Result<Value> {
        let op = self.declared(call, input)?;
        let session = self.session(call);
        let authority = self.authority(call, &session);
        let result = page_write::contract(
            call.contract,
            self.plans.commit(
                db,
                call.scope,
                authority.as_ref(),
                std::slice::from_ref(&op),
            ),
        )
        .await;
        note(&result);
        result
    }

    /// The page must have declared this event as this contract.
    fn declared(&self, call: &Call<'_>, input: Value) -> Result<PlannedOperation> {
        let declared = self
            .bindings
            .extensions
            .get(&(call.service, call.event))
            .is_some_and(|key| *key == call.contract)
            || self
                .bindings
                .writes
                .get(call.service)
                .is_some_and(|writes| writes.contracts.contains(&(call.event, call.contract)));
        if !declared {
            bilibi_module_registry::server_log!(
                Error,
                "error: page {} event {} calls {} without declaring it in its page writes",
                call.service,
                call.event,
                call.contract
            );
            return Err(bilibi_database::Error::Internal.into());
        }
        Ok(PlannedOperation {
            key: call.contract.into(),
            input,
        })
    }
    fn session<'a>(&'a self, call: &Call<'a>) -> Session<'a> {
        Session {
            sessions: &self.sessions,
            token: call.credential,
        }
    }
    /// The browser session as the plan's credential. A page that holds a
    /// tenant-setup scope (the operator console, ADR 36) plans on that
    /// tenant's setup: the session is proved, then sealed for it again.
    fn authority<'a>(
        &'a self,
        call: &Call<'a>,
        session: &'a Session<'a>,
    ) -> Box<dyn PlanAuthority + 'a> {
        match call.scope.setup_operator() {
            Some(_) => Box::new(self.plans.tenant_setup(session, call.scope.tenant())),
            None => Box::new(Session {
                sessions: session.sessions,
                token: session.token,
            }),
        }
    }
}

/// The browser session as the plan's credential: proved and held on the
/// plan's own transaction, so a sign-out cannot race the write.
struct Session<'a> {
    sessions: &'a Sessions,
    token: &'a str,
}
impl Session<'_> {
    fn verify_with<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        hold: bool,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = if hold {
                self.sessions.hold(tx, self.token).await?
            } else {
                self.sessions.check(tx, self.token).await?
            };
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser-session:{}", self.token),
            })
        })
    }
}
impl PlanAuthority for Session<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, true)
    }
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, false)
    }
    fn credential_hold(&self, identity: &PlanIdentity) -> Option<crate::plans::CredentialHold> {
        let holder = identity.scope.setup_operator().unwrap_or(&identity.scope);
        Some(crate::plans::CredentialHold::Session {
            id: bilibi_session::session_id(self.token),
            tenant: holder.tenant(),
            user: holder.user(),
        })
    }
}
