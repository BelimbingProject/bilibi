//! The page-write check of ADR 01: while a live page handles an event, a
//! business write goes through an operation contract. The host marks the
//! event it dispatches (`during`), Agent API marks the transaction a contract
//! opens (`contract`), and `MutationBoundary::begin` asks `check`. A page
//! event that is not yet migrated carries the permit its page declared, so
//! each gap is a visible, listed allowance rather than a silent facade call.
//! Writes outside a page event (agents, jobs, seeds) are not affected.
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
    static COMMITTED: Arc<AtomicBool>;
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

impl Permit {
    /// Whether the event was declared to write.
    pub fn writes(&self) -> bool {
        match self {
            Self::Pending => true,
            Self::Contracts(keys) => !keys.is_empty(),
        }
    }
}

/// Runs `future`, setting `committed` when a mutation in it commits.
pub fn observing<F: Future>(
    committed: Arc<AtomicBool>,
    future: F,
) -> impl Future<Output = F::Output> {
    COMMITTED.scope(committed, future)
}

pub(crate) fn committed() {
    let _ = COMMITTED.try_with(|committed| committed.store(true, Ordering::Relaxed));
}

/// Runs a page's handling of one event under its permit.
///
/// A plain function, not an `async fn`: an `async fn` would keep `future`
/// twice in its state (the argument and the awaited scope), and the copies
/// add up through every wrapper on the live path until an unoptimised build
/// overflows a worker thread's stack (#965).
pub fn during<F: Future>(event: Event, future: F) -> impl Future<Output = F::Output> {
    EVENT.scope(event, future)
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
