//! Pre-route onboarding gates for signed-in customer portal requests
//! (issue #1030).
//!
//! A mounted Domain contributes one or more [`PortalGate`] entries under
//! [`PORTAL_GATES`]. Before rendering a signed-in portal route (or serving a
//! portal download or live mount), the host evaluates contributed gates in
//! deterministic `(order, contribution id)` order. The first gate whose
//! [`PortalGateCheck::required`] returns `Ok(true)` redirects the customer to
//! that gate's declared `/portal/...` path with a validated safe portal
//! `return` query parameter.
//!
//! Host credential/sign-out routes, 2FA setup/confirmation routes
//! (`/portal/account/two-factor/...`), and the gate's own route (and any
//! sub-route under it) stay reachable without redirect loops. Earlier gates
//! still run before a later gate's route so a customer cannot skip ahead.
use crate::{ACCOUNT_PATH, HOME_PATH, TWO_FACTOR_PATH};
use bilibi_database::{Db, Result as DbResult};
use bilibi_module_registry::{
    contributions::PORTAL_HOST, Catalog, Consumer, Entry, RegistryError, Result as RegistryResult,
    Services,
};
use bilibi_tenancy::PortalScope;
use std::{collections::BTreeSet, future::Future, pin::Pin};

/// Contribution consumer ID for portal pre-route onboarding gates.
pub const PORTAL_GATES: &str = "core/portal.gates";

/// Maximum length of a portal `return` query value accepted by
/// [`safe_portal_return`].
const MAX_RETURN: usize = 512;

pub type GateFuture<'a> = Pin<Box<dyn Future<Output = DbResult<bool>> + Send + 'a>>;

/// Evaluates whether a signed-in portal customer must complete this gate's
/// onboarding step before visiting other `/portal/...` routes.
///
/// Return `Ok(true)` to redirect to [`PortalGate::path`], or `Ok(false)` to
/// allow the request to continue.
pub trait PortalGateCheck: Send + Sync {
    fn required<'a>(
        &'a self,
        db: &'a Db,
        services: &'a Services,
        portal: &'a PortalScope,
    ) -> GateFuture<'a>;
}

/// One contributed pre-route onboarding gate for the customer portal.
pub struct PortalGate {
    /// Deterministic evaluation order (ascending); ties break by contribution
    /// id.
    pub order: i32,
    /// The static `/portal/...` path rendering this gate's onboarding step.
    /// Must be a registered portal GET route, never a reserved host path,
    /// `/portal`, or `/portal/account/...`.
    pub path: &'static str,
    /// Evaluates whether the signed-in customer must complete this step.
    pub check: &'static dyn PortalGateCheck,
}

/// A validated, ordered portal gate entry discovered from the module catalog.
#[derive(Clone, Copy)]
pub struct RegisteredPortalGate {
    pub id: &'static str,
    pub order: i32,
    pub path: &'static str,
    pub check: &'static dyn PortalGateCheck,
}

/// Returns `true` when `request_path` is `gate_path` itself or a sub-path
/// directly beneath it (`<gate_path>/...`).
pub fn gate_owns_path(gate_path: &str, request_path: &str) -> bool {
    request_path == gate_path
        || request_path
            .strip_prefix(gate_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns `true` for portal paths that pre-route onboarding gates must never
/// block: host credential/sign-out/live paths and 2FA setup/confirmation
/// routes (`/portal/account/two-factor` and `/portal/account/two-factor/...`).
pub fn is_exempt_portal_path(request_path: &str) -> bool {
    let lower = request_path.to_ascii_lowercase();
    if lower == TWO_FACTOR_PATH
        || lower
            .strip_prefix(TWO_FACTOR_PATH)
            .is_some_and(|rest| rest.starts_with('/'))
    {
        return true;
    }
    lower
        .strip_prefix("/portal/")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|section| PORTAL_HOST.contains(&section))
}

/// Validates a portal return destination so an onboarding gate redirect can
/// return the customer to the page they originally requested without allowing
/// open redirects, path traversal, or loops into host credential or 2FA
/// routes.
pub fn safe_portal_return(path: &str) -> Option<String> {
    if path.is_empty()
        || path.len() > MAX_RETURN
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('\\')
        || path.contains('#')
        || path.chars().any(char::is_control)
        || path != path.trim()
    {
        return None;
    }
    let address = path.split('?').next().unwrap_or_default();
    let lower = address.to_ascii_lowercase();
    if (lower != HOME_PATH && !lower.starts_with("/portal/"))
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.split('/').any(|segment| {
            let segment = segment.replace("%2e", ".");
            segment == "." || segment == ".."
        })
    {
        return None;
    }
    if is_exempt_portal_path(address) {
        return None;
    }
    Some(path.to_owned())
}

/// Builds the redirect target for `gate_path`, appending a validated
/// `?return=...` query parameter when `return_to` is a safe portal destination
/// outside `gate_path`.
pub fn with_portal_return(gate_path: &str, return_to: Option<&str>) -> String {
    let Some(destination) = return_to.and_then(safe_portal_return) else {
        return gate_path.to_owned();
    };
    let dest_path = destination.split('?').next().unwrap_or_default();
    if gate_owns_path(gate_path, dest_path) {
        return gate_path.to_owned();
    }
    format!("{gate_path}?return={}", percent_encode(&destination))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn invalid(message: impl Into<String>) -> RegistryError {
    RegistryError::Contribution(message.into())
}

fn valid_gate_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/portal/") else {
        return false;
    };
    if rest.is_empty()
        || path.ends_with('/')
        || path.contains(['?', '#', '\\', '{', '}', '%'])
        || path.chars().any(char::is_control)
        || path.chars().any(char::is_whitespace)
    {
        return false;
    }
    if rest
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    let first = lower
        .strip_prefix("/portal/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    if PORTAL_HOST.contains(&first) {
        return false;
    }
    if gate_owns_path(ACCOUNT_PATH, &lower) {
        return false;
    }
    true
}

fn validate_gates(entries: &[Entry]) -> RegistryResult<()> {
    let mut paths: BTreeSet<&'static str> = BTreeSet::new();
    for entry in entries {
        let gate = entry.get::<PortalGate>()?;
        let at = format!(
            "{} at {}:{}",
            entry.id, entry.provenance.source, entry.provenance.line
        );
        if !valid_gate_path(gate.path) {
            return Err(invalid(format!(
                "invalid portal gate {at}: path {} must be a static /portal/... route outside reserved host and /portal/account paths",
                gate.path
            )));
        }
        if !paths.insert(gate.path) {
            return Err(invalid(format!(
                "duplicate portal gate path {} at {at}",
                gate.path
            )));
        }
    }
    for path in &paths {
        for other in &paths {
            if path != other && gate_owns_path(path, other) {
                return Err(invalid(format!(
                    "overlapping portal gate paths: {path} and {other}"
                )));
            }
        }
    }
    Ok(())
}

inventory::submit! {
    Consumer::new::<PortalGate>(PORTAL_GATES, "core/portal", validate_gates)
}

/// Discovers and orders all validated portal gates from `catalog` by
/// `(order, id)`.
pub fn portal_gates(catalog: &Catalog) -> RegistryResult<Vec<RegisteredPortalGate>> {
    let mut gates = Vec::new();
    for entry in catalog.entries::<PortalGate>(PORTAL_GATES)? {
        let gate = entry.get::<PortalGate>()?;
        gates.push(RegisteredPortalGate {
            id: entry.id,
            order: gate.order,
            path: gate.path,
            check: gate.check,
        });
    }
    gates.sort_by_key(|gate| (gate.order, gate.id));
    Ok(gates)
}

/// Evaluates `gates` in deterministic order for `portal` on `request_path`.
/// Returns `Ok(Some(redirect_destination))` when a gate requires the customer
/// to complete its step, or `Ok(None)` when the request may proceed.
pub async fn evaluate_portal_gates(
    gates: &[RegisteredPortalGate],
    db: &Db,
    services: &Services,
    portal: &PortalScope,
    request_path: &str,
    return_to: Option<&str>,
) -> DbResult<Option<String>> {
    if gates.is_empty() || is_exempt_portal_path(request_path) {
        return Ok(None);
    }
    for gate in gates {
        if gate_owns_path(gate.path, request_path) {
            // Earlier gates already ran and passed; do not let a later gate
            // hijack the customer away from this gate's own onboarding route.
            return Ok(None);
        }
        if gate.check.required(db, services, portal).await? {
            return Ok(Some(with_portal_return(gate.path, return_to)));
        }
    }
    Ok(None)
}
