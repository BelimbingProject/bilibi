//! The unit of work (ADR 38): one request, live event, job attempt, tick or
//! command, and the one pooled connection it may hold.
//!
//! A host opens a [`Db`] (`bilibi_database_pool::Pool::open`) and passes it
//! down; module code receives `&Db` or `&mut Db` and has no way to reach the
//! pool. The connection is taken on first use and returned when the unit is
//! dropped or [`Db::release`]d. A transaction borrows it exclusively, so the
//! compiler refuses every other use of the unit while one is open: nested
//! work takes the transaction instead.
//!
//! The notes below are the run-time backstop for host code, which can open
//! units: a task whose unit holds a connection may not take a second through
//! another unit, and a task holding an [`Independent`] connection may not
//! take a pooled one. Both are refused at once with both call sites, because
//! once more callers than connections do that, each waits out the pool and
//! is refused (#406, #539). The note is keyed by the Tokio task, or by the
//! thread for the future a `block_on` drives (a walkthrough's `main`).
use deadpool_postgres::{ClientWrapper, HookError, Object, Pool, PoolError, Status};
use std::{
    collections::HashMap,
    future::Future,
    panic::Location,
    sync::{LazyLock, Mutex, MutexGuard},
};

type Site = &'static Location<'static>;

/// Who holds a connection: a task, or the thread of a `block_on` future.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Holder {
    Task(tokio::task::Id),
    Thread(std::thread::ThreadId),
}
impl Holder {
    fn current() -> Self {
        tokio::task::try_id().map_or_else(|| Self::Thread(std::thread::current().id()), Self::Task)
    }
}

/// Which pool a held connection came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Pooled,
    Independent,
}

/// Each holder's pending and completed checkouts across all process pools.
type Notes = HashMap<Holder, Vec<Checkout>>;
struct Checkout {
    kind: Kind,
    site: Site,
    ready: bool,
}
static HELD: LazyLock<Mutex<Notes>> = LazyLock::new(Mutex::default);
fn held() -> MutexGuard<'static, Notes> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
/// Marks the backstop's own refusals, the only hook text diagnostics repeat.
pub(crate) const BACKSTOP: &str = "ADR 38 backstop: ";
fn refused(message: String) -> PoolError {
    // Deadpool's message-bearing pool error keeps the public checkout error
    // type while carrying both call sites to the caller.
    PoolError::PostCreateHook(HookError::message(format!("{BACKSTOP}{message}")))
}
/// The backstop: whether `holder` may take a connection of `kind` now.
fn ask(checkouts: &[Checkout], kind: Kind, asked: Site) -> Result<(), PoolError> {
    let first = |wanted: Kind| checkouts.iter().find(|entry| entry.kind == wanted);
    match kind {
        Kind::Pooled => {
            if let Some(independent) = first(Kind::Independent) {
                let site = independent.site;
                return Err(refused(format!(
                    "this task holds or is waiting for an independent connection (asked at {site}) and asked the pool at {asked}. \
                     Take the unit's pooled connection before the independent one, never after (ADR 38)"
                )));
            }
            if let Some(pooled) = first(Kind::Pooled) {
                let site = pooled.site;
                return Err(refused(format!(
                    "this task's unit of work already holds or is waiting for a pooled connection (asked at {site}) and another unit asked \
                     for one at {asked}. A host opens one unit per request, event, job or command and passes that `Db` down \
                     (ADR 38): when more callers than connections do this, each waits out the pool and is refused (#406, #539)"
                )));
            }
        }
        Kind::Independent => {
            if let Some(independent) = first(Kind::Independent) {
                let site = independent.site;
                return Err(refused(format!(
                    "this task already has an independent checkout at {site} and asked for another at \
                     {asked}: finish one independent write before the next (ADR 38)"
                )));
            }
            if let Some(pooled) = first(Kind::Pooled).filter(|entry| !entry.ready) {
                let site = pooled.site;
                return Err(refused(format!(
                    "this task is still waiting for its pooled checkout at {site} and asked for an independent one at {asked}. \
                     Take the unit's pooled connection before the independent one (ADR 38)"
                )));
            }
        }
    }
    Ok(())
}
/// One holder's note of one connection, erased when the connection goes.
struct Mark {
    holder: Holder,
    kind: Kind,
    site: Site,
}
impl Mark {
    fn reserve(holder: Holder, kind: Kind, site: Site) -> Result<Self, PoolError> {
        let mut map = held();
        let checkouts = map.entry(holder).or_default();
        ask(checkouts, kind, site)?;
        checkouts.push(Checkout {
            kind,
            site,
            ready: false,
        });
        Ok(Self { holder, kind, site })
    }

    fn complete(&self) {
        if let Some(checkout) = held()
            .get_mut(&self.holder)
            .and_then(|checkouts| checkouts.iter_mut().find(|entry| entry.kind == self.kind))
        {
            checkout.ready = true;
        }
    }
}
impl Drop for Mark {
    fn drop(&mut self) {
        let mut map = held();
        let Some(sites) = map.get_mut(&self.holder) else {
            return;
        };
        if let Some(at) = sites
            .iter()
            .position(|checkout| checkout.kind == self.kind && checkout.site == self.site)
        {
            sites.remove(at);
        }
        if sites.is_empty() {
            map.remove(&self.holder);
        }
    }
}

/// The connection a unit holds, with its note.
struct Held {
    object: Object,
    _mark: Mark,
}

/// This unit of work's database: at most one connection, taken on first use
/// and returned when the unit ends (ADR 38). Take it as a parameter, never
/// keep it in a field: `&Db` to read, `&mut Db` to open a transaction or to
/// [`release`](Db::release) the connection before a slow wait.
pub struct Db {
    pool: Pool,
    kind: Kind,
    connection: tokio::sync::OnceCell<Held>,
    /// The connection carries session state: close it, never return it.
    session_state: bool,
    cancel_on_drop: bool,
}
impl Db {
    fn new(pool: Pool, kind: Kind) -> Self {
        Self {
            pool,
            kind,
            connection: tokio::sync::OnceCell::new(),
            session_state: false,
            cancel_on_drop: false,
        }
    }
    async fn acquire(&self, site: Site, wait: bool) -> Result<Held, PoolError> {
        // Reserve before yielding: joined futures must not both pass the
        // check while waiting for the pool. Failure or cancellation drops it.
        let mark = Mark::reserve(Holder::current(), self.kind, site)?;
        let object = if wait {
            self.pool.get().await?
        } else {
            let mut timeouts = self.pool.timeouts();
            timeouts.wait = Some(std::time::Duration::ZERO);
            self.pool.timeout_get(&timeouts).await?
        };
        mark.complete();
        Ok(Held {
            object,
            _mark: mark,
        })
    }
    /// The unit's connection, taken from the pool on first use. Futures that
    /// share `&Db` share it; PostgreSQL runs their statements in turn.
    #[track_caller]
    pub fn get(&self) -> impl Future<Output = Result<&ClientWrapper, PoolError>> + Send + '_ {
        let site = Location::caller();
        self.reading(false);
        async move {
            let held = self
                .connection
                .get_or_try_init(|| self.acquire(site, true))
                .await?;
            Ok(&*held.object)
        }
    }
    /// Takes the unit's connection without waiting for a free pool slot.
    #[track_caller]
    pub fn try_get(&self) -> impl Future<Output = Result<&ClientWrapper, PoolError>> + Send + '_ {
        let site = Location::caller();
        self.reading(false);
        async move {
            let held = self
                .connection
                .get_or_try_init(|| self.acquire(site, false))
                .await?;
            Ok(&*held.object)
        }
    }
    /// The unit's connection, borrowed exclusively: for a transaction, which
    /// then holds the unit until it ends, so nested work must take the
    /// transaction (ADR 38).
    ///
    /// During a live page event this counts as a write, so the reply redraws
    /// the shell and the panels: a read takes [`Db::get_mut_to_read`].
    #[track_caller]
    pub fn get_mut(
        &mut self,
    ) -> impl Future<Output = Result<&mut ClientWrapper, PoolError>> + Send + '_ {
        crate::page_write::note();
        self.exclusive(Location::caller())
    }
    /// [`Db::get_mut`] for a transaction that only reads (one snapshot for a
    /// list and its count) and may log evidence such as an access decision:
    /// a live page event that takes nothing else is answered without
    /// redrawing the shell and the panels around the page.
    #[track_caller]
    pub fn get_mut_to_read(
        &mut self,
    ) -> impl Future<Output = Result<&mut ClientWrapper, PoolError>> + Send + '_ {
        self.reading(true);
        self.exclusive(Location::caller())
    }
    /// Tells a page load that this unit is about to read (`page_load`). An
    /// independent unit runs beside the pooled one, so it says nothing.
    fn reading(&self, transaction: bool) {
        if self.kind == Kind::Pooled {
            crate::page_load::read(transaction);
        }
    }
    async fn exclusive(&mut self, site: Site) -> Result<&mut ClientWrapper, PoolError> {
        // A guard that could not end its session lock closes the
        // connection (as the server may): the unit takes another, as the
        // next unit would, and never hands out a closed one for a write.
        if self
            .connection
            .get()
            .is_some_and(|held| held.object.is_closed())
        {
            self.discard();
        }
        if self.connection.get().is_none() {
            let held = self.acquire(site, true).await?;
            // Nothing else can reach the cell while it is borrowed mutably.
            let _ = self.connection.set(held);
        }
        match self.connection.get_mut() {
            Some(held) => Ok(&mut *held.object),
            None => Err(refused("the unit's connection was not kept".into())),
        }
    }
    /// Returns the connection to the pool now, before a slow wait outside
    /// the database (a model or HTTP call, a scan, a long render). The next
    /// use takes one again.
    pub fn release(&mut self) {
        if self.session_state {
            self.discard();
        } else {
            drop(self.connection.take());
        }
    }
    /// Runs bounded child units after releasing this unit's connection.
    pub async fn parallel<I, T, R, F>(
        &mut self,
        items: I,
        concurrency: usize,
        deadline: tokio::time::Instant,
        work: F,
    ) -> Result<Vec<R>, tokio::task::JoinError>
    where
        I: IntoIterator<Item = T>,
        I::IntoIter: Send,
        T: Send + 'static,
        R: Send + 'static,
        F: for<'a> Fn(&'a mut Db, T) -> std::pin::Pin<Box<dyn Future<Output = R> + Send + 'a>>
            + Clone
            + Send
            + 'static,
    {
        self.release();
        let mut pending = items.into_iter();
        let mut tasks = tokio::task::JoinSet::new();
        let mut results = Vec::new();
        loop {
            while tasks.len() < concurrency.clamp(1, 4) {
                let Some(item) = pending.next() else {
                    break;
                };
                let mut child = Db::new(self.pool.clone(), self.kind);
                child.cancel_on_drop = true;
                let work = work.clone();
                let watch = crate::page_write::watch();
                let load = crate::page_load::share();
                tasks.spawn(async move {
                    let work = Box::pin(crate::page_load::shared_by(load, work(&mut child, item)));
                    let result = crate::page_write::watched_by(watch, work).await;
                    child.finish_parallel();
                    result
                });
            }
            match tokio::time::timeout_at(deadline, tasks.join_next()).await {
                Ok(Some(result)) => results.push(result?),
                Ok(None) | Err(_) => return Ok(results),
            }
        }
    }
    fn finish_parallel(&mut self) {
        self.cancel_on_drop = false;
        self.release();
    }
    /// Closes the connection instead of returning it: it carries session
    /// state (a session lock or setting) the next unit must not inherit, or a
    /// transaction that could not be rolled back. The next use takes another.
    pub fn discard(&mut self) {
        if let Some(held) = self.connection.take() {
            drop(Object::take(held.object));
        }
        self.session_state = false;
    }
    /// The connection now carries session state (a session advisory lock, a
    /// session setting): whenever the unit lets it go (released, dropped,
    /// even when its future is cancelled) it is closed instead of returned,
    /// so the next unit never inherits it.
    pub fn mark_session_state(&mut self) {
        self.session_state = true;
    }
    /// Whether the held connection carries caller-owned session state (such as
    /// a session advisory lock) that a callee must not discard by releasing the
    /// unit.
    pub fn has_session_state(&self) -> bool {
        self.session_state
    }
    /// Runs `work` on this unit and catches a panic in it, for a caller that
    /// must survive an owner's panic (a sweep over many owners' records).
    /// Never spawn a task for that: it would need a unit of its own while
    /// this one waits. `None` when `work` panicked; its connection, maybe in
    /// the middle of a transaction, is then closed. Dropping the returned
    /// future drops `work` and rolls its transaction back.
    pub async fn isolated<T>(&mut self, work: impl AsyncFnOnce(&mut Db) -> T) -> Option<T> {
        let outcome = {
            let mut future = Box::pin(work(self));
            std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(std::task::Poll::Ready(value)) => std::task::Poll::Ready(Some(value)),
                    Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                    Err(_) => std::task::Poll::Ready(None),
                }
            })
            .await
        };
        if outcome.is_none() {
            self.discard();
        }
        outcome
    }
    /// Whether the unit holds a connection now.
    pub fn holds(&self) -> bool {
        self.connection.initialized()
    }
    /// The pool this unit draws from, as System Info shows it.
    pub fn status(&self) -> Status {
        self.pool.status()
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if self.session_state || self.cancel_on_drop {
            self.discard();
        }
    }
}

/// Writes that must commit even when the caller's unit of work rolls back
/// (an audited reveal, a spent step-up code, a capture-failure diagnostic):
/// a separate small pool the host sizes with `DATABASE_INDEPENDENT_POOL_SIZE`
/// (ADR 38). Registry service [`INDEPENDENT`](crate::INDEPENDENT).
///
/// Take the unit's own connection first: a task holding an independent
/// connection is refused a pooled one, so the two pools never wait on each
/// other. Keep it to one short write and drop it; never use it as a whole
/// job's working unit. A new use is an escape hatch the pull request
/// explains (`scripts/exceptions.py`).
#[derive(Clone)]
pub struct Independent {
    pool: Pool,
}
impl Independent {
    /// A unit on the independent pool. `why` says why the write cannot ride
    /// the caller's transaction, written for the reader of the call site.
    pub fn open(&self, why: &'static str) -> Db {
        debug_assert!(
            !why.trim().is_empty(),
            "an independent write needs its reason"
        );
        crate::page_write::note();
        self.open_to_read(why)
    }
    /// [`Independent::open`] for a check that only reads but may be asked
    /// while the caller holds its connection (whether step-up's window still
    /// holds): it does not count as a write of the page event that asked.
    pub fn open_to_read(&self, why: &'static str) -> Db {
        debug_assert!(
            !why.trim().is_empty(),
            "an independent read needs its reason"
        );
        Db::new(self.pool.clone(), Kind::Independent)
    }
}

/// Work a module starts and never waits for (an alert mailed after a
/// sign-in, a listener reacting to ended sessions): each runs in a new task
/// on a fresh unit of work (ADR 38). Registry service
/// [`BACKGROUND`](crate::BACKGROUND).
///
/// Nothing is returned to wait on, so the starter can never hold its own
/// connection while waiting for the background one. Never hand the work a
/// channel to answer on and wait for it. A new use is an escape hatch the
/// pull request explains (`scripts/exceptions.py`).
#[derive(Clone)]
pub struct Background {
    pool: Pool,
}
impl Background {
    /// Runs `work` on its own unit in a new task. `why` names the work for
    /// the reader of the call site.
    pub fn spawn<F, Fut>(&self, why: &'static str, work: F)
    where
        F: FnOnce(Db) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        debug_assert!(!why.trim().is_empty(), "background work needs its name");
        crate::page_write::note();
        let db = Db::new(self.pool.clone(), Kind::Pooled);
        tokio::spawn(async move { work(db).await });
    }
}

/// For `bilibi-database-pool` alone, the one crate that holds the process
/// pool (`scripts/db-hosts.py` keeps every other crate from depending on
/// `deadpool-postgres`, so nothing else can call these).
#[doc(hidden)]
pub mod host {
    use super::{Background, Db, Independent, Kind, Pool};
    pub fn notifications(_pool: &Pool, config: tokio_postgres::Config) -> crate::Notifications {
        crate::Notifications::new(config)
    }
    pub fn unit(pool: &Pool) -> Db {
        Db::new(pool.clone(), Kind::Pooled)
    }
    pub fn independent(pool: Pool) -> Independent {
        Independent { pool }
    }
    pub fn background(pool: &Pool) -> Background {
        Background { pool: pool.clone() }
    }
}
