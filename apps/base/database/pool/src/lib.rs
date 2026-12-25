//! The process pool, from which a host opens one unit of work per request,
//! live event, job attempt, tick or command (ADR 38).
//!
//! Only hosts depend on this crate (`scripts/db-hosts.py`): module and Domain
//! code receives the unit (`bilibi_database::Db`) its host opened and has no
//! way to reach the pool. `Db` takes at most one connection from here.
use bilibi_database::{host, Background, Db, Error, Independent, Result};
use deadpool_postgres::{Manager, Pool as Raw, Runtime, Status, Timeouts};
use std::time::Duration;
use tokio_postgres::NoTls;

/// The process pool and its small independent pool. Cloning shares both.
#[derive(Clone)]
pub struct Pool {
    pool: Raw,
    independent: Raw,
    config: tokio_postgres::Config,
}
impl Pool {
    /// A new unit of work: no connection yet, one on first use, returned
    /// when the unit is dropped. Open it where the work enters (the request,
    /// the event, the job attempt, the command) and pass it down; never open
    /// one inside another unit's work, which the backstop refuses once both
    /// hold a connection.
    pub fn open(&self) -> Db {
        host::unit(&self.pool)
    }
    /// The independent pool, which the host provides as
    /// `bootstrap.independent` (`bilibi_database::INDEPENDENT`).
    pub fn independent(&self) -> Independent {
        host::independent(self.independent.clone())
    }
    /// Background units, which the host provides as `bootstrap.background`
    /// (`bilibi_database::BACKGROUND`).
    pub fn background(&self) -> Background {
        host::background(&self.pool)
    }
    pub fn notifications(&self) -> bilibi_database::Notifications {
        host::notifications(&self.pool, self.config.clone())
    }
    pub fn status(&self) -> Status {
        self.pool.status()
    }
    pub fn timeouts(&self) -> Timeouts {
        self.pool.timeouts()
    }
    /// Changes how many connections the pool may hold (a walkthrough that
    /// proves behaviour on a full pool).
    pub fn resize(&self, size: usize) {
        self.pool.resize(size);
    }
    pub fn independent_status(&self) -> Status {
        self.independent.status()
    }
    /// Changes how many connections the independent pool may hold (a
    /// walkthrough that sets up the one connection an independent write
    /// will take).
    pub fn resize_independent(&self, size: usize) {
        self.independent.resize(size);
    }
}

/// How many connections one process may hold, and how long a caller waits
/// for one. Every unit of a process (pages, live sockets, Queue slots,
/// schedulers) shares the pool, so both are bounded: a caller that finds the
/// pool empty for `wait` gets `Error::Pool` (a 503 for a page, a retry for a
/// job) instead of waiting for ever. `independent` is the separate pool for
/// writes that must survive the caller's rollback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolLimits {
    pub size: usize,
    pub wait: Duration,
    pub independent: usize,
}
impl PoolLimits {
    pub const SIZE_ENV: &'static str = "DATABASE_POOL_SIZE";
    pub const WAIT_ENV: &'static str = "DATABASE_POOL_WAIT_SECONDS";
    pub const INDEPENDENT_ENV: &'static str = "DATABASE_INDEPENDENT_POOL_SIZE";
    /// The operator's limits: `DATABASE_POOL_SIZE` (1 to 1000, default 16),
    /// `DATABASE_POOL_WAIT_SECONDS` (1 to 300, default 5) and
    /// `DATABASE_INDEPENDENT_POOL_SIZE` (1 to 100, default 4). They are
    /// environment values, not settings: the pool exists before a setting
    /// can be read. A value outside its range refuses the start.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            size: env_number(Self::SIZE_ENV, 16, 1..=1000)? as usize,
            wait: Duration::from_secs(env_number(Self::WAIT_ENV, 5, 1..=300)?),
            independent: env_number(Self::INDEPENDENT_ENV, 4, 1..=100)? as usize,
        })
    }
}
fn env_number(name: &str, default: u64, range: std::ops::RangeInclusive<u64>) -> Result<u64> {
    let value: Option<u64> = match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => return Ok(default),
        Ok(value) if value.trim().is_empty() => return Ok(default),
        Ok(value) => value.trim().parse().ok(),
        Err(_) => None,
    };
    value.filter(|value| range.contains(value)).ok_or_else(|| {
        eprintln!(
            "{name} must be a whole number from {} to {}.",
            range.start(),
            range.end()
        );
        Error::Invalid
    })
}

/// The process pool, with the operator's [`PoolLimits::from_env`].
pub fn pool(url: &str) -> Result<Pool> {
    pool_with(url, PoolLimits::from_env()?)
}
/// A pool with explicit limits, for a private host or a walkthrough.
pub fn pool_with(url: &str, limits: PoolLimits) -> Result<Pool> {
    if limits.size == 0 || limits.wait.is_zero() || limits.independent == 0 {
        return Err(Error::Invalid);
    }
    let mut config: tokio_postgres::Config = url.parse().map_err(|_| Error::Invalid)?;
    // Every session reads and prints time in UTC, whatever zone the database
    // server was set up in, so a site behaves as CI does. The last option wins.
    let options = config.get_options().unwrap_or_default();
    config.options(format!("{options} -c TimeZone=UTC").trim());
    let build = |size| {
        Raw::builder(Manager::new(config.clone(), NoTls))
            .max_size(size)
            .wait_timeout(Some(limits.wait))
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(|_| Error::Internal)
    };
    Ok(Pool {
        pool: build(limits.size)?,
        independent: build(limits.independent)?,
        config,
    })
}
