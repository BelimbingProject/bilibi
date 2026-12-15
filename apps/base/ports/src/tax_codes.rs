//! Read-only company tax-code catalog port.
//!
//! A single mounted module (such as Finance Receivables) may contribute a
//! [`TaxCodeCatalog`] to [`TAX_CODES`] so consumers (such as Commerce Sales)
//! can list a company's active tax codes without a Domain-to-Domain dependency
//! or a shared tax module. When no provider is mounted, [`crate::Ports::tax_codes`]
//! returns `Ok(None)` and callers fall back to free text.
use crate::{port_name, PortClient};
use bilibi_database::Result;
use bilibi_module_registry::{Consumer, Entry, RegistryError, Result as RegistryResult};
use bilibi_tenancy::Scope;
use rust_decimal::Decimal;
use std::{future::Future, pin::Pin};

/// The catalog a module contributes to when it supplies a company's active tax
/// codes:
/// `Contribution::new(TAX_CODES, "<module>.<name>", provenance, &TaxCodeCatalog { provider: &PROVIDER })`.
///
/// At most one mounted module may contribute to this catalog.
pub const TAX_CODES: &str = "base/ports.tax_codes";

/// One active tax code for a company, returned by a [`TaxCodeCatalog`]
/// provider.
///
/// `rate` is the percentage as an exact decimal (for example `6` or `8.00` for
/// 6% or 8%).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaxCode {
    pub code: String,
    pub rate: Decimal,
    pub name: String,
}

/// Future returned by [`TaxCodeProvider::list`].
pub type TaxCodeFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<TaxCode>>> + Send + 'a>>;

/// Implement on the provider's own type to supply a company's active tax codes
/// without a Domain-to-Domain dependency.
///
/// # Contract
///
/// - **Read-only on the caller's client:** run all queries on the supplied
///   `client` (via [`crate::on_client!`]), never opening a second database
///   connection or starting a write transaction (ADR 38).
/// - **Tenant and company isolation:** filter strictly by `scope.tenant()` and
///   `company_id`; never leak codes from another tenant or another company.
/// - **Active codes only:** return only active tax codes (`code`, `rate`,
///   `name`) in a deterministic order (such as ascending by `code`).
/// - **No Finance-only role gate:** callers such as sales staff must not need a
///   Finance capability to read a company's active tax codes. Still derive the
///   tenant strictly from the sealed `scope` and expose only `(code, rate, name)`
///   — never accounting internals such as ledger account IDs.
pub trait TaxCodeProvider: Send + Sync {
    fn list<'a>(
        &'a self,
        client: PortClient<'a>,
        scope: &'a Scope,
        company_id: i64,
    ) -> TaxCodeFuture<'a>;
}

/// Contribution payload for [`TAX_CODES`].
pub struct TaxCodeCatalog {
    pub provider: &'static dyn TaxCodeProvider,
}

pub(crate) fn validate(entries: &[Entry]) -> RegistryResult<()> {
    for entry in entries {
        entry.get::<TaxCodeCatalog>()?;
        if !port_name(entry.provenance.module, entry.id) {
            return Err(RegistryError::Contribution(format!(
                "tax-code catalog {} at {}:{} must be named {}.<snake_case name>",
                entry.id, entry.provenance.source, entry.provenance.line, entry.provenance.module
            )));
        }
    }
    if entries.len() > 1 {
        let names = entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RegistryError::Contribution(format!(
            "at most one module may contribute to {TAX_CODES}; found: {names}"
        )));
    }
    Ok(())
}

inventory::submit! { Consumer::new::<TaxCodeCatalog>(TAX_CODES, "base/ports", validate) }
