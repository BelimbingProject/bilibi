//! The page-write check of ADR 01: while a live page handles an event, a
//! business write goes through an operation contract. The host marks the
//! event it dispatches (`during`), Agent API marks the transaction a contract
//! opens (`contract`), and `MutationBoundary::begin` asks `check`. A page
//! event that is not yet migrated carries the permit its page declared, so
//! each gap is a visible, listed allowance rather than a silent facade call.
//! Writes outside a page event (agents, jobs, seeds) are not affected.
//!
//! The host also asks whether an event may have written at all (`watched`): one
//! that did not is answered without redrawing the shell and the panels around
//! the page. `note` is called for every way to write this crate hands out, so
//! an event that only looks like a write costs a redraw, never a stale shell.
use crate::{Error, Result};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

tokio::task_local! {
    static EVENT: Event;
    static CONTRACT: &'static str;
    static WROTE: Arc<AtomicBool>;
}

/// One page event the host is dispatching.
pub struct Event {
    /// The page or panel service that owns the event.
    pub service: &'static str,
    pub name: String,
    pub permit: Permit,
}

/// What the page declared for this event.
pub enum Permit {
    /// Listed as not yet migrated: its facade writes are allowed.
    Pending,
    /// Only through one of these contracts. Empty: the event writes nothing.
    Contracts(Vec<&'static str>),
}

/// Runs a page's handling of one event under its permit.
///
/// A plain function, not an `async fn`: an `async fn` would keep `future`
/// twice in its state (the argument and the awaited scope), and the copies
/// add up through every wrapper on the live path until an unoptimised build
/// overflows a worker thread's stack (#965).
pub fn during<F: Future>(event: Event, future: F) -> impl Future<Output = F::Output> {
    // An allowance covers writes no contract or boundary may see (stored
    // bytes, a credential), so its events always count as writes.
    if matches!(event.permit, Permit::Pending) {
        note();
    }
    EVENT.scope(event, future)
}

/// Runs a page's handling of one event and says whether it may have changed
/// anything outside the page's own mounted state.
///
/// `true` when the event took a connection to write (`Db::get_mut`), opened
/// a write transaction, an independent unit or background work, ran under a
/// listed allowance, or called [`note`]. Box a large `future`: this holds it
/// beside its own state (#965).
pub async fn watched<F: Future + Unpin>(future: F) -> (F::Output, bool) {
    let wrote = Arc::new(AtomicBool::new(false));
    let output = WROTE.scope(wrote.clone(), future).await;
    (output, wrote.load(Ordering::Relaxed))
}

/// Tells the host this event may have changed what the page around it shows.
/// Already called for everything `watched` lists: call it only for a change
/// none of them sees, such as a write on the shared connection (`Db::get`)
/// or state kept in memory. A page load also forgets the access answers it
/// remembered ([`page_load`](crate::page_load)).
pub fn note() {
    crate::page_load::write();
    let _ = WROTE.try_with(|wrote| wrote.store(true, Ordering::Relaxed));
}

/// The event's watch, for a child task that works on its behalf.
pub(crate) fn watch() -> Option<Arc<AtomicBool>> {
    WROTE.try_with(Arc::clone).ok()
}
/// Runs a child task's `future` under its parent's `watch`.
pub(crate) async fn watched_by<F: Future + Unpin>(
    watch: Option<Arc<AtomicBool>>,
    future: F,
) -> F::Output {
    match watch {
        Some(wrote) => WROTE.scope(wrote, future).await,
        None => future.await,
    }
}

/// Runs one contract's transaction (Agent API's page caller). A plain
/// function for the reason `during` gives.
pub fn contract<F: Future>(key: &'static str, future: F) -> impl Future<Output = F::Output> {
    CONTRACT.scope(key, future)
}

/// The event, the page service and the action, each kept only as an identifier.
fn contract_gap(event: &Event, action: &str) -> String {
    format!(
        "event {} on {} began {}",
        bilibi_module_registry::log_identifier(&event.name),
        bilibi_module_registry::log_identifier(event.service),
        bilibi_module_registry::log_identifier(action)
    )
}

/// Refuses a business transaction a page event opens without its contract.
pub(crate) fn check(action: &str) -> Result<()> {
    EVENT
        .try_with(|event| match &event.permit {
            Permit::Pending => Ok(()),
            Permit::Contracts(keys) => {
                if CONTRACT.try_with(|key| keys.contains(key)).unwrap_or(false) {
                    return Ok(());
                }
                let detail = contract_gap(event, action);
                bilibi_module_registry::server_log!(
                    Error,
                    "page write without a contract: call its operation contract, or list the event as pending"
                        => "error: page write without a contract: {detail}; call its operation contract, or list the event as pending",
                    detail: detail.clone(),
                    detail = detail.as_str()
                );
                Err(Error::Internal)
            }
        })
        .unwrap_or(Ok(()))
}
