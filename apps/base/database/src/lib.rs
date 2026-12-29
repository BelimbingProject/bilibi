//! The unit of work's database (ADR 38), errors, the migration runner and
//! transactional mutation capture. The process pool itself lives in
//! `bilibi-database-pool`, which only hosts depend on.
mod list_read;
mod notifications;
pub mod page_load;
pub mod page_write;
pub mod seeds;
pub mod timing;
mod transaction;
mod unit;
pub use transaction::{
    Capture, CaptureFuture, Change, Context, MutationBoundary, MutationTransaction, Principal,
};

use bilibi_module_registry::Module;
use deadpool_postgres::{HookError, TimeoutType};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// The types a unit's connection comes in, so no module depends on the pool
/// crate itself (ADR 38: only `bilibi-database` and `bilibi-database-pool`
/// may, `scripts/db-hosts.py`).
pub use deadpool_postgres::{ClientWrapper, PoolError, Transaction as UnitTransaction};
pub use list_read::{ListRead, ListWindow};
pub use notifications::{Notice, Notifications, Subscription, NOTIFICATIONS};
#[doc(hidden)]
pub use unit::host;
pub use unit::{Background, Db, Independent};
pub type Result<T> = std::result::Result<T, Error>;
/// Registry service: [`Independent`], the pool for writes that must commit
/// even when the caller's unit rolls back.
pub const INDEPENDENT: &str = "base/database.independent";
/// Registry service: [`Background`], fresh units for work nobody waits for.
pub const BACKGROUND: &str = "base/database.background";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Sign in again")]
    Unauthorized,
    #[error("Access denied")]
    Forbidden,
    #[error("Not found")]
    NotFound,
    #[error("Invalid input")]
    Invalid,
    /// The request was understood and refused for a reason the person can act
    /// on (a form value over its limit). The message is shown as it stands.
    #[error("{0}")]
    Refused(String),
    /// A temporary capacity limit; the caller may retry shortly.
    #[error("Busy. Try again shortly.")]
    Busy,
    #[error("Someone else changed this. Reload and try again.")]
    Conflict,
    /// Optimistic-concurrency conflict carrying the authorized record's live
    /// revision so callers can reload or retry without guessing. Construct via
    /// [`Error::stale`] only after tenant scoping and authorization succeed.
    #[error("Someone else changed this. Reload and try again.")]
    Stale { current_revision: serde_json::Value },
    #[error("Database unavailable")]
    Database(#[source] Traced<tokio_postgres::Error>),
    #[error("Database unavailable")]
    Pool(#[source] Traced<deadpool_postgres::PoolError>),
    /// A registered migration that PostgreSQL refused. The reason is printed
    /// by `migrate` and recorded by the installer, so it never holds driver
    /// text.
    #[error("Migration {version} failed: {reason}")]
    Migration {
        version: &'static str,
        reason: String,
    },
    #[error(transparent)]
    Registry(#[from] bilibi_module_registry::RegistryError),
    #[error("Applied production seed definition changed: {0}; publish a new version")]
    SeedDefinition(String),
    #[error("Applied migration changed: {0}; restore the applied file and publish a new version")]
    MigrationDefinition(String),
    #[error("Migration {version} was applied by {recorded}, but {module} now declares it")]
    MigrationOwner {
        version: String,
        recorded: String,
        module: String,
    },
    #[error("Internal error")]
    Internal,
    #[error("{0}")]
    UnrecoveredTransaction(String),
    /// The operation needs a fresh check of the human account holder
    /// (`base/step_up`): every channel maps it to its own answer (a browser
    /// to the confirm prompt, an agent to `step_up_required`).
    #[error("Confirm with your authenticator code to continue")]
    StepUpRequired {
        /// The declared operation key.
        operation: &'static str,
        /// `required`, `code_required`, `invalid_code`, `locked`,
        /// `not_enrolled` or `impersonating`.
        reason: &'static str,
    },
}

/// A failure from below this crate and, in debug builds only, the stack where
/// it first surfaced: the page that explains an internal error to a developer
/// can then show the query's caller instead of the handler that propagated it.
pub struct Traced<E> {
    error: E,
    diagnostic: Box<str>,
    origin: Option<std::backtrace::Backtrace>,
}

impl<E> Traced<E> {
    fn new(error: E, diagnostic: Box<str>) -> Self {
        Self {
            error,
            diagnostic,
            origin: cfg!(debug_assertions).then(std::backtrace::Backtrace::force_capture),
        }
    }
}

// Derived Debug on an enclosing error must be safe too. Driver errors can
// include row values. The development error page reads the cause separately.
impl<E> std::fmt::Debug for Traced<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.diagnostic)
    }
}

impl<E> std::fmt::Display for Traced<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.diagnostic)
    }
}

impl<E: std::error::Error + 'static> std::error::Error for Traced<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if cfg!(debug_assertions) {
            self.error.source()
        } else {
            None
        }
    }
}

impl From<tokio_postgres::Error> for Error {
    fn from(error: tokio_postgres::Error) -> Self {
        let diagnostic = classify_pg_error(&error, false);
        Self::Database(Traced::new(error, diagnostic))
    }
}

impl From<deadpool_postgres::PoolError> for Error {
    fn from(error: deadpool_postgres::PoolError) -> Self {
        let diagnostic = match &error {
            PoolError::Timeout(TimeoutType::Wait) => "pool_wait_timeout".into(),
            PoolError::Timeout(TimeoutType::Create) => "pool_create_timeout".into(),
            PoolError::Timeout(TimeoutType::Recycle) => "pool_recycle_timeout".into(),
            PoolError::Closed => "pool_closed".into(),
            PoolError::Backend(pg) => classify_pg_error(pg, true),
            PoolError::PostCreateHook(HookError::Message(message))
                if message.starts_with(unit::BACKSTOP) =>
            {
                format!("pool_hook: {message}").into()
            }
            PoolError::PostCreateHook(_) => "pool_hook".into(),
            PoolError::NoRuntimeSpecified => "pool_error".into(),
        };
        Self::Pool(Traced::new(error, diagnostic))
    }
}

impl Error {
    /// A refusal the person can act on; see [`Error::Refused`].
    pub fn refused(reason: impl std::fmt::Display) -> Self {
        Self::Refused(reason.to_string())
    }
    /// Optimistic-concurrency conflict carrying the authorized record's live
    /// revision. Call only after tenant scoping and authorization have
    /// succeeded, so callers never learn revisions of records they cannot see.
    pub fn stale(current_revision: impl Into<serde_json::Value>) -> Self {
        Self::Stale {
            current_revision: current_revision.into(),
        }
    }
    /// Whether this error is a conflict, with or without a live revision.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict | Self::Stale { .. })
    }
    /// The authorized record's live revision when this is a stale-revision
    /// conflict.
    pub fn current_revision(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Stale { current_revision } => Some(current_revision),
            _ => None,
        }
    }
    /// Where a database failure first surfaced; `None` in release builds and
    /// for errors that did not come from the database.
    pub fn origin(&self) -> Option<&std::backtrace::Backtrace> {
        match self {
            Self::Database(traced) => traced.origin.as_ref(),
            Self::Pool(traced) => traced.origin.as_ref(),
            _ => None,
        }
    }
    /// Whether the pool stayed empty for its whole wait (`PoolLimits` in
    /// `bilibi-database-pool`): the process is out of connections, the
    /// database itself may be healthy.
    pub fn is_pool_exhausted(&self) -> bool {
        matches!(
            self,
            Self::Pool(traced) if matches!(traced.error, PoolError::Timeout(TimeoutType::Wait))
        )
    }

    /// The SQLSTATE PostgreSQL reported for a failed query. Behaviour reads
    /// this, never the source chain, which release builds do not expose.
    pub fn sqlstate(&self) -> Option<&tokio_postgres::error::SqlState> {
        match self {
            Self::Database(traced) => traced.error.code(),
            _ => None,
        }
    }

    pub fn is_serialization_failure(&self) -> bool {
        matches!(
            self,
            Self::Database(traced)
                if traced.error.code() == Some(&tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE)
        )
    }

    /// Whether PostgreSQL aborted a bounded lock wait or detected a deadlock,
    /// so the outer operation can roll back and offer a retry.
    pub fn is_retryable_lock_contention(&self) -> bool {
        matches!(
            self,
            Self::Database(traced)
                if matches!(
                    traced.error.code(),
                    Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                        | Some(&tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED)
                )
        )
    }

    /// Whether a `COMMIT` failure leaves the transaction's outcome unknown
    /// (for example `08007` or a closed/broken connection).
    pub fn commit_outcome_unknown(&self) -> bool {
        use tokio_postgres::error::SqlState;
        match self {
            Self::UnrecoveredTransaction(_) => true,
            Self::Database(traced) => {
                traced.error.is_closed()
                    || matches!(
                        traced.error.code(),
                        Some(
                            &SqlState::CONNECTION_EXCEPTION
                                | &SqlState::CONNECTION_DOES_NOT_EXIST
                                | &SqlState::CONNECTION_FAILURE
                                | &SqlState::TRANSACTION_RESOLUTION_UNKNOWN
                                | &SqlState::ADMIN_SHUTDOWN
                                | &SqlState::CRASH_SHUTDOWN
                                | &SqlState::IDLE_SESSION_TIMEOUT
                        )
                    )
            }
            _ => false,
        }
    }

    /// Bounded, redacted classification for server diagnostics: never exposes
    /// SQL, arguments, hostnames or raw error text, and appends the
    /// PostgreSQL SQLSTATE when available.
    pub fn diagnostic_class(&self) -> &str {
        match self {
            Self::Pool(traced) => &traced.diagnostic,
            Self::Database(traced) => &traced.diagnostic,
            Self::Busy => "busy",
            Self::Conflict | Self::Stale { .. } => "conflict",
            Self::Unauthorized | Self::Forbidden => "auth_error",
            _ => "internal_error",
        }
    }
}

/// Labels a `tokio_postgres::Error`, keeping any well-formed five-character
/// SQLSTATE: it names the failure and carries no row data.
fn classify_pg_error(error: &tokio_postgres::Error, pool: bool) -> Box<str> {
    let code = error
        .code()
        .map(tokio_postgres::error::SqlState::code)
        .filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        });
    if let Some(code) = code {
        let class = if pool { "pool_backend" } else { "database" };
        return format!("{class}:{code}").into();
    }
    let class = if error.is_closed() {
        if pool {
            "pool_connection_closed"
        } else {
            "database_closed"
        }
    } else if pool {
        "pool_backend"
    } else {
        "database_error"
    };
    class.into()
}

/// What a migration run did: the versions it applied, and recorded versions no
/// registered module declares (an unmounted module's), which stay valid.
#[derive(Debug, Default)]
pub struct Migrated {
    pub applied: Vec<&'static str>,
    pub unmounted: Vec<(String, String)>,
    /// Versions whose recorded owner was another module ID but whose SQL is
    /// unchanged: the module was renamed, and the ledger now names its new ID.
    pub moved: Vec<Moved>,
}

/// One version re-attributed from the module ID it was recorded under to the
/// module that declares it now.
#[derive(Debug)]
pub struct Moved {
    pub version: &'static str,
    pub from: String,
    pub to: &'static str,
}

/// The host supplies modules in dependency order. A ledger and advisory
/// transaction lock make concurrent starts safe; DDL is atomic.
///
/// Each applied version records its owner module and the SHA-256 of its SQL. A
/// version whose file changed, or that another module now claims, is refused:
/// publish a new version instead. Versions recorded by a module that is no
/// longer mounted are kept and accepted, so unmounting and remounting a Domain
/// never replays or loses its schema. Rows written before the ledger kept
/// provenance adopt the owner and hash of the module that declares them. A
/// version recorded under another module ID whose SQL is byte-identical to the
/// declared file moves to the declaring module in the same transaction
/// (`Migrated::moved`): the hash proves it is the same migration, so renaming a
/// module needs no list of old names. A changed file under another owner is
/// still refused.
pub async fn migrate(db: &mut Db, modules: &[&'static Module]) -> Result<Migrated> {
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    tx.execute("SELECT pg_advisory_xact_lock(841317)", &[])
        .await?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS bilibi_migrations (version text PRIMARY KEY, applied_at timestamptz NOT NULL DEFAULT now());
         ALTER TABLE bilibi_migrations ADD COLUMN IF NOT EXISTS module_id text, ADD COLUMN IF NOT EXISTS sha256 text",
    )
    .await?;
    let mut migrated = Migrated::default();
    let mut declared = BTreeSet::new();
    for module in modules {
        for (version, sql) in module.migrations {
            declared.insert(*version);
            let digest = sha256(sql);
            let recorded = tx
                .query_opt(
                    "SELECT module_id, sha256 FROM bilibi_migrations WHERE version=$1",
                    &[version],
                )
                .await?;
            match recorded {
                None => {
                    tx.batch_execute(sql)
                        .await
                        .map_err(|error| migration_failure(version, &error))?;
                    tx.execute(
                        "INSERT INTO bilibi_migrations(version, module_id, sha256) VALUES ($1, $2, $3)",
                        &[version, &module.id, &digest],
                    )
                    .await?;
                    migrated.applied.push(version);
                }
                Some(row) => {
                    let owner = row.get::<_, Option<String>>(0);
                    let hash = row.get::<_, Option<String>>(1);
                    match owner {
                        None if hash.is_none() => {
                            tx.execute(
                                "UPDATE bilibi_migrations SET module_id=$2, sha256=$3 WHERE version=$1",
                                &[version, &module.id, &digest],
                            )
                            .await?;
                            continue;
                        }
                        // A version has one global name, so the same name with
                        // the same SQL under another owner is the same
                        // migration after its module was renamed or moved.
                        Some(owner)
                            if owner != module.id && hash.as_deref() == Some(digest.as_str()) =>
                        {
                            tx.execute(
                                "UPDATE bilibi_migrations SET module_id=$2 WHERE version=$1",
                                &[version, &module.id],
                            )
                            .await?;
                            migrated.moved.push(Moved {
                                version,
                                from: owner,
                                to: module.id,
                            });
                        }
                        Some(owner) if owner != module.id => {
                            return Err(Error::MigrationOwner {
                                version: (*version).into(),
                                recorded: owner,
                                module: module.id.into(),
                            })
                        }
                        _ => {}
                    }
                    if hash.as_deref() != Some(digest.as_str()) {
                        return Err(Error::MigrationDefinition(format!(
                            "{version} of {}",
                            module.id
                        )));
                    }
                }
            }
        }
    }
    for row in tx
        .query(
            "SELECT version, coalesce(module_id, '') FROM bilibi_migrations ORDER BY applied_at, version",
            &[],
        )
        .await?
    {
        let version: String = row.get(0);
        if !declared.contains(version.as_str()) {
            migrated.unmounted.push((version, row.get(1)));
        }
    }
    tx.commit().await?;
    Ok(migrated)
}

/// Names the refused migration and what the operator can act on: reviewed text
/// for a Bilibi guard, otherwise the SQLSTATE and the schema identifiers.
/// PostgreSQL's message and detail can hold row values, so neither is used.
fn migration_failure(version: &'static str, error: &tokio_postgres::Error) -> Error {
    let guidance = match version {
        "base-software-004-github-and-upload" => Some(
            "Finish or cancel active instance-source installs before upgrading, including an upgrade started from an instance source. Install this upgrade through a GitHub asset or an uploaded archive. History and Undo will be preserved.",
        ),
        "core-user-007-identity" => Some(
            "A login email must be unique across tenants. Resolve the accounts that share an email address, then migrate again.",
        ),
        "core-user-028-sign-in-identities" | "core-user-033-portable-identity-authority" => Some(
            "This release requires a fresh database: it cannot convert existing user accounts. Keep an installed site on its current release.",
        ),
        _ => None,
    };
    let reason = match guidance {
        Some(guidance)
            if error.code() == Some(&tokio_postgres::error::SqlState::RAISE_EXCEPTION) =>
        {
            guidance.to_owned()
        }
        _ => {
            let mut reason = classify_pg_error(error, false).into_string();
            let db = error.as_db_error();
            for (name, value) in [
                ("table", db.and_then(|db| db.table())),
                ("constraint", db.and_then(|db| db.constraint())),
            ] {
                if let Some(value) = value {
                    let value = bilibi_module_registry::log_identifier(value);
                    reason.push_str(&format!(" {name}={value}"));
                }
            }
            reason
        }
    };
    Error::Migration { version, reason }
}

fn sha256(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Escape `%`, `_` and `\` so PostgreSQL `LIKE`/`ILIKE` matches `text` literally.
///
/// Shared helper: `let escaped = bilibi_database::escape_like(query);`
pub fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Build a `%escaped%` pattern for PostgreSQL `LIKE`/`ILIKE` matching `text` literally.
///
/// Shared helper: `let pattern = bilibi_database::like_contains(search.trim());`
pub fn like_contains(text: &str) -> String {
    format!("%{}%", escape_like(text))
}

// Frozen historical bootstrap: future tenancy/session/authz/audit migrations
// belong to their owning module descriptors, never a replay of this version.
pub const MIGRATION: (&str, &str) = ("001-base", include_str!("../migrations/001.sql"));

inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/database", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry"], migrations: &[MIGRATION, ("004-database-boundary", include_str!("../migrations/004-boundary.sql"))],
        services: &[
            bilibi_module_registry::Service {id:"base/database.mutations", factory: |_| Ok(std::sync::Arc::new(MutationBoundary::default()))},
            // The host provides both from its pool (`bilibi-database-pool`); no
            // module is ever given the pool itself (ADR 38).
            bilibi_module_registry::Service {id: INDEPENDENT, factory: |services| services.get::<Independent>("bootstrap.independent").map(|value| value as bilibi_module_registry::Value)},
            bilibi_module_registry::Service {id: BACKGROUND, factory: |services| services.get::<Background>("bootstrap.background").map(|value| value as bilibi_module_registry::Value)},
        ],
    }
}
inventory::submit! {
    bilibi_module_registry::Ready { module: "base/database", check: |services| services.get::<MutationBoundary>("base/database.mutations")?.ready() }
}
