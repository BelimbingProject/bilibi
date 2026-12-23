//! Optional ports: how a module reaches another module it does not depend on.
//! A provider contributes a `Port` under an ID in
//! its own namespace, `<module ID>.<name>`; a consumer calls that ID through
//! the `Ports` service with its own client and sealed scope, and gets
//! `PortError::Unavailable` when no mounted module provides it. Neither side
//! names the other's crate or declares an edge, so each composes alone.
//!
//! The request and the answer cross as JSON, and each side keeps its own serde
//! types for the shape the provider documents. The provider runs on the
//! caller's connection or transaction (so it sees the caller's uncommitted
//! writes and takes part in its locks), acts for the caller's actor, and checks
//! its own capability as every facade does: a consumer that holds its own
//! capability but not the provider's is refused by the provider.
//!
//! A port that writes is a `WritePort`: the consumer calls `Ports::write` with
//! its own `MutationTransaction`, and the provider's audited write commits or
//! rolls back with the consumer's.
mod tax_codes;

use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_module_registry::{
    Catalog, Consumer, Entry, Layer, Module, RegistryError, Result as RegistryResult, Service,
};
use bilibi_tenancy::Scope;
pub use rust_decimal::Decimal;
use serde::{de::DeserializeOwned, Serialize};
pub use serde_json::Value;
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};
pub use tax_codes::{TaxCode, TaxCodeCatalog, TaxCodeFuture, TaxCodeProvider, TAX_CODES};
use tokio_postgres::{Client, Transaction};

/// The catalog providers contribute to:
/// `Contribution::new(PORTS, "<module>.<name>", provenance, &Port { provider: &PROVIDER })`.
pub const PORTS: &str = "base/ports.ports";
/// The `Ports` service consumers resolve, after declaring `base/ports`.
pub const SERVICE: &str = "base/ports.directory";
/// The catalog providers of a port that writes contribute to:
/// `Contribution::new(WRITE_PORTS, "<module>.<name>", provenance, &WritePort { writer: &WRITER })`.
pub const WRITE_PORTS: &str = "base/ports.write_ports";
/// Contributions of bounded facts for record pages.
pub const RECORD_FACTS: &str = "base/ports.record_facts";

/// A fact provider is an ordinary port accepting `{ "id": "..." }` and
/// returning a `RecordFactValue`. It must authorize the reader itself.
pub struct RecordFact {
    pub record_kind: &'static str,
    pub port: &'static str,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct RecordFactValue {
    pub label: String,
    pub value: String,
}

const MAX_FACTS_PER_KIND: usize = 8;

fn validate_facts(entries: &[Entry]) -> RegistryResult<()> {
    let mut per_kind = BTreeMap::<&str, usize>::new();
    for entry in entries {
        let fact = entry.get::<RecordFact>()?;
        if fact.record_kind.is_empty() || !port_name(entry.provenance.module, fact.port) {
            return Err(RegistryError::Contribution(format!(
                "invalid record fact {}",
                entry.id
            )));
        }
        let count = per_kind.entry(fact.record_kind).or_default();
        *count += 1;
        if *count > MAX_FACTS_PER_KIND {
            return Err(RegistryError::Contribution(format!(
                "record fact {} exceeds {MAX_FACTS_PER_KIND} facts for record kind {}",
                entry.id, fact.record_kind
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<RecordFact>(RECORD_FACTS, "base/ports", validate_facts) }

pub type PortFuture<'a> = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;

/// The caller's own client, handed through unchanged. Facades take
/// `&impl GenericClient`, which cannot cross a trait object, so a provider
/// unpacks this with [`on_client!`] and calls its facade with the concrete
/// client: a pool connection's `Client` or an open `Transaction`.
#[derive(Clone, Copy)]
pub enum PortClient<'a> {
    Client(&'a Client),
    Transaction(&'a Transaction<'a>),
}
impl<'a> From<&'a Client> for PortClient<'a> {
    fn from(client: &'a Client) -> Self {
        Self::Client(client)
    }
}
impl<'a, 't: 'a> From<&'a Transaction<'t>> for PortClient<'a> {
    fn from(transaction: &'a Transaction<'t>) -> Self {
        Self::Transaction(transaction)
    }
}
impl<'a, 't: 'a> From<&'a bilibi_database::UnitTransaction<'t>> for PortClient<'a> {
    fn from(transaction: &'a bilibi_database::UnitTransaction<'t>) -> Self {
        Self::Transaction(transaction)
    }
}
impl<'a, 't: 'a> From<&'a MutationTransaction<'t>> for PortClient<'a> {
    fn from(transaction: &'a MutationTransaction<'t>) -> Self {
        Self::Transaction(transaction.sql())
    }
}

/// Runs `$body` with `$c` bound to the concrete client inside a
/// [`PortClient`], so a provider calls its `&impl GenericClient` facade:
/// `on_client!(client, |c| facade::order_line(c, scope, company, line).await)`.
#[macro_export]
macro_rules! on_client {
    ($client:expr, |$c:ident| $body:expr) => {
        match $client {
            $crate::PortClient::Client($c) => $body,
            $crate::PortClient::Transaction($c) => $body,
        }
    };
}

/// Implement on the provider's own type. Read the request with [`request`]
/// (any other shape is `Invalid`), check the provider's own capability against
/// `scope`, and answer with [`answer`]. Errors are the provider's facade
/// errors and reach the consumer as `PortError::Refused`.
pub trait PortProvider: Send + Sync {
    fn call<'a>(
        &'a self,
        client: PortClient<'a>,
        scope: &'a Scope,
        request: Value,
    ) -> PortFuture<'a>;
}
/// Contribution payload.
pub struct Port {
    pub provider: &'static dyn PortProvider,
}

/// Implement on the provider's own type for a port that writes. The provider
/// calls its own audited facade with the consumer's `tx`, so its `Change`s are
/// captured on the consumer's write and commit or roll back with it. Check the
/// provider's own capability against `scope` inside, as for [`PortProvider`].
/// An error leaves the consumer's transaction unable to commit, so answer a
/// refusal the consumer should show (a field the person must correct) as part
/// of the documented answer, decided before the first write.
pub trait PortWriter: Send + Sync {
    fn write<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        request: Value,
    ) -> PortFuture<'a>;
}
/// Contribution payload of a port that writes.
pub struct WritePort {
    pub writer: &'static dyn PortWriter,
}

/// The provider's documented request, or `Invalid` for any other shape.
pub fn request<T: DeserializeOwned>(request: Value) -> Result<T> {
    serde_json::from_value(request).map_err(|_| Error::Invalid)
}
/// The provider's answer as the JSON that crosses the port.
pub fn answer<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| Error::Internal)
}

#[derive(Debug, thiserror::Error)]
pub enum PortError {
    /// No mounted module provides the port: the consumer's own "unavailable"
    /// state (matching unavailable, nothing to post), never a failure.
    #[error("{0} is unavailable: no mounted module provides it")]
    Unavailable(String),
    /// The provider's own answer: `Forbidden` without its capability,
    /// `NotFound` for a record this scope may not see, `Invalid` for a request
    /// it does not accept, or a database failure.
    #[error(transparent)]
    Refused(#[from] Error),
    /// The two sides disagree on the documented shape.
    #[error("{port} answered a shape this caller does not read: {detail}")]
    Shape { port: String, detail: String },
}

/// A port ID is its provider's module ID, a dot and a snake_case name.
fn port_name(module: &str, id: &str) -> bool {
    id.strip_prefix(module)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|name| {
            name.len() <= 64
                && name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}
fn validate<T: 'static>(entries: &[Entry]) -> RegistryResult<()> {
    for entry in entries {
        entry.get::<T>()?;
        if !port_name(entry.provenance.module, entry.id) {
            return Err(RegistryError::Contribution(format!(
                "port {} at {}:{} must be named {}.<snake_case name>",
                entry.id, entry.provenance.source, entry.provenance.line, entry.provenance.module
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<Port>(PORTS, "base/ports", validate::<Port>) }
inventory::submit! { Consumer::new::<WritePort>(WRITE_PORTS, "base/ports", validate::<WritePort>) }

/// The mounted ports, built once from the catalog.
#[derive(Default)]
pub struct Ports {
    providers: BTreeMap<&'static str, &'static dyn PortProvider>,
    writers: BTreeMap<&'static str, &'static dyn PortWriter>,
    facts: Vec<&'static RecordFact>,
    tax_codes: Option<&'static dyn TaxCodeProvider>,
}
impl Ports {
    /// A provider must depend on `base/ports`, so the graph shows which
    /// modules answer ports.
    pub fn from_catalog(catalog: &Catalog, modules: &[&Module]) -> RegistryResult<Self> {
        let declared = |entry: &Entry| {
            let depends = modules.iter().any(|module| {
                module.id == entry.provenance.module && module.dependencies.contains(&"base/ports")
            });
            if depends {
                Ok(())
            } else {
                Err(RegistryError::Contribution(format!(
                    "port {} at {}:{} is contributed by a module that does not depend on base/ports",
                    entry.id, entry.provenance.source, entry.provenance.line
                )))
            }
        };
        let mut providers = BTreeMap::new();
        for entry in catalog.entries::<Port>(PORTS)? {
            declared(entry)?;
            providers.insert(entry.id, entry.get::<Port>()?.provider);
        }
        // One ID is one call: a consumer must never have to guess whether a
        // name reads or writes.
        let mut writers = BTreeMap::new();
        for entry in catalog.entries::<WritePort>(WRITE_PORTS)? {
            declared(entry)?;
            if providers.contains_key(entry.id) {
                return Err(RegistryError::Contribution(format!(
                    "port {} at {}:{} is contributed both as a port and as a write port",
                    entry.id, entry.provenance.source, entry.provenance.line
                )));
            }
            writers.insert(entry.id, entry.get::<WritePort>()?.writer);
        }
        let mut facts = Vec::new();
        for entry in catalog.entries::<RecordFact>(RECORD_FACTS)? {
            let fact = entry.get::<RecordFact>()?;
            if !providers.contains_key(fact.port) {
                return Err(RegistryError::Contribution(format!(
                    "record fact {} names missing port {}",
                    entry.id, fact.port
                )));
            }
            facts.push(fact);
        }
        let mut tax_codes = None;
        for entry in catalog.entries::<TaxCodeCatalog>(TAX_CODES)? {
            declared(entry)?;
            if tax_codes
                .replace(entry.get::<TaxCodeCatalog>()?.provider)
                .is_some()
            {
                return Err(RegistryError::Contribution(format!(
                    "at most one module may contribute to {TAX_CODES}; duplicate {}",
                    entry.id
                )));
            }
        }
        Ok(Self {
            providers,
            writers,
            facts,
            tax_codes,
        })
    }
    /// Read facts concurrently within one 100 ms deadline, omitting failures.
    pub async fn record_facts(
        &self,
        db: &mut bilibi_database::Db,
        scope: &Scope,
        kind: &str,
        id: &str,
    ) -> Vec<RecordFactValue> {
        use futures_util::FutureExt;
        use std::time::Duration;
        let providers: Vec<_> = self
            .facts
            .iter()
            .filter(|fact| fact.record_kind == kind)
            .enumerate()
            .filter_map(|(index, fact)| {
                self.providers
                    .get(fact.port)
                    .map(|provider| (index, *provider))
            })
            .collect();
        let scope = scope.clone();
        let id = id.to_owned();
        let mut values = db
            .parallel(
                providers,
                4,
                tokio::time::Instant::now() + Duration::from_millis(100),
                move |db, (index, provider)| {
                    let scope = scope.clone();
                    let id = id.clone();
                    Box::pin(async move {
                        let value = std::panic::AssertUnwindSafe(async {
                            let client = db.get_mut_to_read().await.ok()?;
                            let tx = client
                                .build_transaction()
                                .read_only(true)
                                .start()
                                .await
                                .ok()?;
                            tx.batch_execute("SET LOCAL statement_timeout = '75ms'")
                                .await
                                .ok()?;
                            let answer = provider
                                .call(
                                    PortClient::from(&*tx),
                                    &scope,
                                    serde_json::json!({"id": id}),
                                )
                                .await
                                .ok()?;
                            let value: RecordFactValue = serde_json::from_value(answer).ok()?;
                            if value.label.is_empty()
                                || value.label.chars().count() > 80
                                || value.value.chars().count() > 160
                            {
                                return None;
                            }
                            tx.rollback().await.ok()?;
                            Some(value)
                        })
                        .catch_unwind()
                        .await;
                        if value.is_err() {
                            db.discard();
                        }
                        let value = value.ok().flatten();
                        (index, value)
                    })
                },
            )
            .await
            .unwrap_or_default();
        values.sort_by_key(|(index, _)| *index);
        values.into_iter().filter_map(|(_, value)| value).collect()
    }
    /// Whether a mounted module supplies the company tax-code catalog
    /// ([`TAX_CODES`]).
    pub fn tax_codes_available(&self) -> bool {
        self.tax_codes.is_some()
    }
    /// Lists a company's active tax codes from the mounted [`TAX_CODES`]
    /// provider, running read-only on the caller's client and sealed `scope`.
    ///
    /// Returns `Ok(None)` when no provider is mounted, so callers fall back to
    /// free text. Returns `Ok(Some(codes))` when a provider is mounted; an
    /// empty `Vec` means the company has no active tax codes configured
    /// (distinct from unmounted `Ok(None)`). Returns `Err(Error::Invalid)` if a
    /// provider is mounted and `company_id <= 0`.
    pub async fn tax_codes<'a>(
        &self,
        client: impl Into<PortClient<'a>>,
        scope: &'a Scope,
        company_id: i64,
    ) -> Result<Option<Vec<TaxCode>>> {
        let Some(provider) = self.tax_codes else {
            return Ok(None);
        };
        if company_id <= 0 {
            return Err(Error::Invalid);
        }
        provider
            .list(client.into(), scope, company_id)
            .await
            .map(Some)
    }
    /// Whether a mounted module provides `id`, for a page that withholds a
    /// control rather than offering one that would answer `Unavailable`.
    pub fn available(&self, id: &str) -> bool {
        self.providers.contains_key(id)
    }
    /// Whether a mounted module provides write port `id`, for a page that
    /// withholds its control when nothing would answer.
    pub fn writable(&self, id: &str) -> bool {
        self.writers.contains_key(id)
    }
    /// Every mounted write port ID, sorted.
    pub fn write_ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.writers.keys().copied()
    }
    /// Calls write port `id` on the caller's own write: the provider's
    /// changes are audited on `tx` and commit or roll back with the caller's.
    /// `Unavailable` changes nothing. Any other error leaves `tx` unable to
    /// commit, even if the caller catches it, because the provider may have
    /// written before it failed: roll back and report it.
    pub async fn write<Req: Serialize, Res: DeserializeOwned>(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: &str,
        request: &Req,
    ) -> std::result::Result<Res, PortError> {
        let writer = self
            .writers
            .get(id)
            .ok_or_else(|| PortError::Unavailable(id.to_owned()))?;
        let shape = |detail: serde_json::Error| PortError::Shape {
            port: id.to_owned(),
            detail: detail.to_string(),
        };
        let request = serde_json::to_value(request).map_err(shape)?;
        let answer = match writer.write(tx, scope, request).await {
            Ok(answer) => answer,
            Err(error) => {
                tx.poison();
                return Err(error.into());
            }
        };
        serde_json::from_value(answer).map_err(|detail| {
            tx.poison();
            shape(detail)
        })
    }
    /// Every mounted port ID, sorted.
    pub fn ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.providers.keys().copied()
    }
    /// Calls `id` with the caller's client and scope; the request and answer
    /// are the caller's own serde types for the provider's documented shape.
    pub async fn call<'a, Req: Serialize, Res: DeserializeOwned>(
        &'a self,
        client: impl Into<PortClient<'a>>,
        scope: &'a Scope,
        id: &str,
        request: &Req,
    ) -> std::result::Result<Res, PortError> {
        let shape = |detail: serde_json::Error| PortError::Shape {
            port: id.to_owned(),
            detail: detail.to_string(),
        };
        let request = serde_json::to_value(request).map_err(shape)?;
        let answer = self.call_json(client, scope, id, request).await?;
        serde_json::from_value(answer).map_err(shape)
    }
    /// [`Ports::call`] without the typed ends.
    pub async fn call_json<'a>(
        &'a self,
        client: impl Into<PortClient<'a>>,
        scope: &'a Scope,
        id: &str,
        request: Value,
    ) -> std::result::Result<Value, PortError> {
        let provider = self
            .providers
            .get(id)
            .ok_or_else(|| PortError::Unavailable(id.to_owned()))?;
        Ok(provider.call(client.into(), scope, request).await?)
    }
}

inventory::submit! {
    Module {
        id: "base/ports", layer: Layer::Base,
        dependencies: &["base/database", "base/tenancy"], migrations: &[],
        services: &[Service { id: SERVICE, factory: |_| {
            let modules = bilibi_module_registry::discover()?;
            let catalog = Catalog::discover(&modules)?;
            Ok(Arc::new(Ports::from_catalog(&catalog, &modules)?))
        } }],
    }
}
