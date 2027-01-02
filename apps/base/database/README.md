# Database write and seed contracts

**Use it for:** every business write (`MutationBoundary`, `Change`), its transaction, migrations and seeds.

**Not for:** an inner transaction, hand-written audit rows or notifications sent outside the write.

Business owners obtain `MutationBoundary` from the `base/database.mutations`
registry service. Start one transaction with trusted `Context`, and pass its
mutable `MutationTransaction` to every nested owner. Use `mutate` for writes and
return all affected records as `Change` values, including bulk writes. Owner SQL,
record capture, action capture and nested notifications commit together. A write,
capture or cancelled future poisons the transaction, so catching its error cannot
permit commit. An owner that refuses after its own write (a rule checked against
what it just wrote) calls `poison()`, so its refusal rolls back the whole save. Dropping the transaction rolls back. `sql()` exposes locking and
query operations; it is an explicit escape hatch, not automatic SQL interception.
Every business write using it must still call `record`. Sessions and migration or
seed ledgers are lifecycle writes, rather than business mutations.

During a live page event `begin` also asks the page-write check
([src/page_write.rs](src/page_write.rs)): it refuses a business transaction
the page's declaration does not cover (the contract, the allowance and the
host's part are in `apps/base/agent_api/README.md`). The refusal log names the
page service, the event and the action. A person's own view state
(list columns, arrangement, theme, pins) opens `begin_view_state` instead,
which the check leaves alone; never use it for business data.

`commit_checked` applies a caller’s admission check after action capture and before PostgreSQL commit. A successful commit runs its post-commit callbacks before returning.

`commit_operations` captures an action for each supplied audit event key in order, using the transaction's attribution and trace. The transaction commits those actions with the business changes and skips capture of the transaction-level action.

The authoritative API is [src/transaction.rs](src/transaction.rs). Audit binds its
`Capture` implementation once through `MutationBoundary::bind_capture` during
service installation; a readiness check refuses boot, and `begin` refuses a
transaction, while nothing is bound. Capture methods receive the same PostgreSQL
transaction and must propagate failure; `Capture::mutations` receives a whole
bulk write so the implementation can batch. Rows, redaction, attribution and
attempted/refused action semantics are owned by `base/audit`
(see [apps/base/audit/README.md](../audit/README.md)). The historical
`audit_mutations` and `bilibi_action_commits` legacy ledgers are frozen; Audit
carried their rows over once in `006-audit-evidence`. `begin_with` also supports
explicit deployment adapters.

`adopt_deployment` attaches the bound capture to an open deployment transaction once the caller knows the tenant ID. It requires a system-attributed context and runs the page-write check. Use it when provisioning must allocate the tenant before the caller can supply that context, with the deployment and its captured mutations committing together.

`Context` carries tenant, actor `{kind,id}`, optional impersonator, action and one
trace ID shared by all nested changes. `agent_connection` records the durable agent grant without replacing the person as actor. Database validates its shape; it does not
prove authorization. F3's session/worker adapters supply trusted attribution.
Use the Audit actor kinds (`user`, `agent`, `guest`, `console`, `scheduler`,
`queue`, `system`, `unknown`); a `system` principal carries its name as the id and
`0` when anonymous. Audit refuses any other kind, which refuses the commit.

Register infallible, synchronous notification/cache callbacks with `after_commit`.
They run in registration order after PostgreSQL accepts commit and never on
rollback, drop, capture failure or commit failure. NotificationBoundary registers
its own bell callback; business owners do not publish manually. A callback must
not panic or perform durable work: process failure can lose fan-out, and durable
work belongs in a transactional Queue/outbox. Share the outer boundary rather
than opening or committing an inner transaction.

# Units of work

**The host opens one unit of work per request, live event, job attempt, tick or command and passes it down as `db`; module code never reaches the pool ([ADR 38](../../../docs/architecture/decisions/38-one-connection-per-unit-of-work.md), [src/unit.rs](src/unit.rs)).**

`bilibi_database::Db` is the unit: at most one pooled connection, taken on first use and kept until the unit ends or releases it. It is not `Clone`, and nothing in it yields a second connection.

Use [`Error::diagnostic_class()`](src/lib.rs) for database and pool failures in server logs: a fixed label, with PostgreSQL's five-character SQLSTATE when it reported one, or the pool backstop's own refusal with both call sites. A refused migration is `Error::Migration`: the version, then reviewed guidance for a Bilibi guard or the SQLSTATE with table and constraint names, never PostgreSQL's message. To branch on a database failure use `Error::sqlstate()`, never the source chain, which release builds do not expose. Record the operation and its request or job ID alongside the classification. Pass only the classification to structured diagnostics because driver messages and parameters can contain row values.

| You need | Use |
| --- | --- |
| To read | Take `db: &Db` and call `db.get().await?`. Futures sharing `&Db` share its one connection. |
| To refuse immediately when no pool slot is free | Call `db.try_get().await?`; creating or checking an available connection can still take time. |
| A transaction | Take `db: &mut Db` and begin it on `db.get_mut().await?`. It borrows the unit exclusively, so nested work takes the transaction (`&mut MutationTransaction`, `&Transaction`), as the `_in` methods do. |
| A transaction that only reads (one snapshot for a list and its count) | Begin it on `db.get_mut_to_read().await?`. A click that takes `get_mut()` counts as a write, so its live page redraws the shell and every panel ([What a click redraws](../../../docs/live-pages.md#what-a-click-redraws)). |
| A read that must commit audit evidence before returning | Start through `MutationBoundary::begin_audited_read`. Keep business data unchanged. |
| Part of the work to undo on its own | A savepoint of the caller's transaction, never a transaction of your own. |
| A review that must run the owner’s write to calculate its answer | Use the plan’s preview savepoint. The same mutation code runs on the caller’s transaction, then the savepoint rolls back before the review returns. |
| To wait on something slow outside the database (a model, an HTTP call, a scan, a long render) | `db.release()` first: the connection goes back to the pool and the next use takes one again. |
| To run bounded child work concurrently | `db.parallel()` releases the parent connection, runs at most four child units, and returns completed results by the deadline. It closes a child's connection if its task is cancelled; clean completions return it to the pool. |
| A connection that carries session state (a session lock, a session setting) | `db.mark_session_state()`: when the unit lets it go it is closed, never returned. |
| To drop a connection whose transaction could not be rolled back | `db.discard()`. |
| A connection that was closed (a guard that could not end its session lock closes it, as the server may) | Nothing: the next `db.get_mut()` takes another. |
| To survive an owner's panic in a sweep over many owners | `db.isolated(async \|db\| ..)`, never a spawned task. |
| A write that must commit even when the unit rolls back (an audited reveal, a spent code, a capture failure, an exchange) | `Independent` (service `bilibi_database::INDEPENDENT`): `independent.open("why")`, one short write, after the unit's own connection. A check that may be asked while the caller holds its connection but only reads takes `independent.open_to_read("why")`. |
| Work nobody waits for (an alert mailed after a sign-in, a listener) | `Background` (service `bilibi_database::BACKGROUND`): `background.spawn("why", move \|db\| async move { .. })`, a fresh unit in a new task. |
| To refresh a page when PostgreSQL reports a commit | Subscribe to a code-declared channel through `Notifications` (`bilibi_database::NOTIFICATIONS`). The host shares one listener per channel and passes subscribers a payload or a refresh hint. |

- **Never** keep a `Db` in a field, clone one (it cannot be cloned), or hand one to a spawned task: the task is another unit, opened by a host.
- **One page load keeps its access answers, settings and repeated owner reads** ([src/page_load.rs](src/page_load.rs)). `get_mut`, a `MutationTransaction`, `Independent` and `Background` forget them, and none is used again until the unit is next asked for its connection to read. Access questions go through `Scope::remembered` ([the rule](../authz/README.md#one-page-load-asks-once)); Settings, Locale, Company's primary company, Custom Fields definitions and Labels overrides use `page_load::answers` for their own reads, keyed by everything the read depends on.
- When you add a use of `Independent`, `Background` or `Notifications`, explain why it needs separate database work under `## Exceptions` in the pull request (`scripts/exceptions.py`).
- `bilibi_database` re-exports the connection types a module sees (`ClientWrapper`, `UnitTransaction`, `PoolError`), so no module depends on `deadpool-postgres`.

## One list read

**Read a paged list with `ListRead`, not a `count(*)` and a `LIMIT` written by hand.** It counts and reads from one statement text, escapes the search, orders only by a column you listed, and ends every order on your unique key.

```rust
let (rows, total) = ListRead {
    from: "core_products",
    filter: "tenant_id=$1 AND ($2='' OR status=$2)",
    params: &[&scope.tenant(), &status],
    search: &["name", "code"],
    sort: &[("name", "name"), ("code", "code")], // the first is the default
    tie: "id",
}
.page(client, COLUMNS, ListWindow { search, sort, descending, limit, offset })
.await?;
```

- Check permission first: it reads what `filter` lets through, so `filter` carries the tenant and company predicates.
- A window past the end answers no rows and the total; `ListState::load` moves a page back to the last one.
- For two queries that cannot share a `filter` (a ranked search, a keyset page over a large log), write them and use `like_contains`.

## Who opens units

**Only hosts depend on `bilibi-database-pool`, where `Pool` and `Pool::open` live; `scripts/db-hosts.py` fails the build otherwise.**

| Unit of work | Opened by |
| --- | --- |
| A web request, a download, an agent call, a webhook | `bilibi-web`, per request (`PageRequest::db`, `DownloadRequest::db`) |
| A live-page event or refresh | `bilibi-web`, per event (`LiveRequest::db`) |
| A queued job attempt | `bilibi-queue`'s executor (`Handler::perform`'s `db`) |
| A schedule tick, a resident reading, a performance or Software loop step | `bilibi-schedule`, `bilibi-residents`, `bilibi-perf`, and `bilibi-web` for the Software loops |
| A command (`bilibi-web migrate`, `seed`, ...) or a walkthrough's `main` | The command; a walkthrough takes the pool crate as a dev-dependency |

- Subscribe to a code-declared PostgreSQL channel through `Notifications` (`bilibi_database::NOTIFICATIONS`). The host opens one listener per channel outside the pool. The subscription yields notices and refresh hints. Read the records from your own unit with normal authorization.
- A walkthrough that plays two people at once runs each in its own task with its own unit: `bilibi_walkthrough_fixture::race` and `Held` (another session's open transaction). Its own checks use `bilibi_walkthrough_fixture::checking()`, a connection outside the pool.
- A runtime crate cannot depend on a walkthrough fixture. Fixtures can open connections to arrange data and check assertions outside the app's unit.
- Clippy refuses `tokio_postgres::connect` outside the few named host sites (`clippy.toml`).

## Statements

**Give the query as text; the connection keeps what it prepared and planned** ([the driver](tokio-postgres/README.md)).

- Keep values out of the text and bind them. A text with a value in it is another statement: it is planned again and pushes a useful one out.
- One text for two cases (`$3 IS NULL OR ...`) can be planned on every call. Give the common case a text of its own ([why](tokio-postgres/README.md#write-sql-that-keeps-its-plan)).
- Each query is still a trip to the server: read what a page needs in one statement, not one for each row.

## The run-time backstop

**A task that holds a connection or is waiting for one is refused a second checkout through another unit. The refusal names both call sites.**

- Why: once more callers than connections each hold one and ask for a second, every one of them waits out the pool and is refused (#406, #539). Types keep module code from doing it; the backstop catches a host that does.
- A task holding an independent connection is refused a pooled one: the order is always the unit's own connection first, then the independent one, and only one independent at a time.
- A Tokio task includes every branch of its `tokio::join!`. When `block_on` drives the future directly, the thread identifies the task.

## The pool

**One pool per process, bounded in size and in waiting time: `bilibi_database_pool::pool(url)` builds it from the environment.**

| Limit | Environment | Default | Range |
| --- | --- | --- | --- |
| Connections the process may hold | `DATABASE_POOL_SIZE` | 16 | 1 to 1000 |
| Seconds a unit waits for a free one | `DATABASE_POOL_WAIT_SECONDS` | 5 | 1 to 300 |
| Connections of the independent pool | `DATABASE_INDEPENDENT_POOL_SIZE` | 4 | 1 to 100 |

- Pages, live sockets, Queue slots, the Scheduler and the Software loops share it, one connection per open unit at most.
- A unit that finds it empty for the whole wait gets `Error::Pool` (`Error::is_pool_exhausted`): a page answers 503, a job retries. Nothing waits for ever.
- These are environment values, not settings, because the pool exists before a setting can be read. A value outside its range refuses the start and names the variable.
- The connection used last is taken next, because it has the most statements ready.
- System Info shows the size in use as Pool Size. `pool_with(url, PoolLimits { size, wait, independent })` is for a private host or a walkthrough.

Proof, on any reachable PostgreSQL database (it writes only temporary tables):

```sh
cargo run -p bilibi-database --example pool-walkthrough
```

It shows an empty pool refusing the next unit after its wait, six callers on two connections each refused a second unit at once, one unit running reads, a transaction and joined reads on one backend, `release`, `discard` and session state closing connections, `isolated` catching a panic, the independent order, a background unit, one statement prepared once and kept across units, and the environment limits with their refusals.

# Schema ownership

`001-base`, `002-user` and `003-company` and their SQL files are frozen historical
migrations of the first slices. Do not split, rename, move their registration, or replay their
DDL on databases where their versions were applied. `004-database-boundary` is
an additive bridge and Database ledger migration; `006-audit-evidence` is Audit's. Future tenancy, session,
authorization and audit DDL is contributed by those owning modules through
`Module::migrations`; Database only supplies orchestration. Use globally unique
module-prefixed versions, such as `base/settings/001-values`; a Domain or
Extension module must name them `<name>-<module>-NNN-<slug>` (`<name>` is the Domain or Extension) with
underscores as hyphens (`supply-chain-purchasing-001-suppliers`), which the
registry enforces. `migrate(db, &modules)` runs migrations in dependency order
under a transaction advisory lock. A failed batch rolls back both DDL and
migration ledger rows.

The `bilibi_migrations` ledger records each applied version's owner module and
the SHA-256 of its SQL. A version whose SQL changed, or that another module now
declares, is refused: never edit an applied migration, publish a new version.
Versions recorded by a module that is no longer mounted stay valid and are
reported as kept, so unmounting and remounting a Domain neither replays nor
loses its schema. Rows applied before the ledger kept provenance adopt the
owner and hash of the module that declares them on the next run.

## Renaming a module

A module ID is stored in the ledger as the owner of each version, but a version name is unique across modules and its SQL hash is stored beside it. So renaming or moving a module needs no list of old names: `migrate` finds a version recorded under another owner whose recorded SHA-256 equals the declared file, moves the owner to the declaring module in the same transaction, and `bilibi-web migrate` prints one `moved N migrations recorded under <old> to <new> (same SQL)` line per old ID. A version whose SQL changed under another owner is refused as before (`MigrationOwner`). Keep the version names when you rename; change the module ID and every caller together. The ledger holds the only stored module ID that stops start-up. Audit event names, mail reference kinds and the like are labels a rename may change; they have no hash to prove them, so they are not rewritten.

# Production seeds

`cargo run -p bilibi-web -- seed-production` runs the production seeds, then the [built-in role update](../authz/README.md);
`seed`, the development seed, runs the production seeds before it bootstraps the platform
operator. Application startup performs neither.

`Development` seeds are idempotent sample
data that only `bilibi-web seed` runs, through `seeds::run_development` on the
transaction that bootstraps the operator, so a repeat leaves what the operator
changed. They keep no ledger and must find their own subject (Company's sample
departments look up the operator's primary company).

Contribute a typed `Seed` to the registry's `SEEDS` catalog with Production mode,
an immutable version, and either trusted SQL or a service operation. The runner
in [src/seeds.rs](src/seeds.rs) executes module dependencies first, then contribution
IDs within each module. Publish separate dependent modules when order is needed
between owners; within a module choose ordered IDs. Development entries are excluded.
For a service seed, register `SeedService(Arc<dyn SeedExecutor>)` at the declared
service ID. The executor receives the runner's transaction and must use it for
all seed data. No extra checkout, transaction control or external IO is allowed.
Treat SQL/service operations as trusted deployment code, never client input.

The runner serializes with other seeds and migrations and commits the selected
batch's data together with `bilibi_production_seeds`. Failure leaves neither data
nor successful ledger entries from that batch; interruption can safely retry.
Repeated versions skip execution, preserving operator edits. Reusing an applied
version with a changed module, contribution ID, SQL or service/operation is refused.
Service implementations themselves must remain stable under an applied version;
publish a new version/operation when behavior changes. The definition ledger
stores SQL text, so put secrets behind service parameters rather than SQL literals.

# Runtime evidence

F2 was demonstrated with external runtime fixture executables and a disposable
PostgreSQL database, without unit tests. Evidence lives in Firstmate's task data
folder `data/bilibi-f2/`: legacy upgrade without replay, repeat development seed preserving
an edit, explicit rollback,
drop, swallowed capture failure, action-capture failure, cancelled owner/capture,
deferred commit failure, system/impersonator attribution, failed seed rollback and
retry, repeat seed skipping, definition drift refusal, SQL/service dependency
ordering, concurrent seed serialization and exclusion of non-production contributions.

## Transaction continuations

Use `MutationTransaction::coordinate` when an owner operation must call several existing audited `_in` methods before returning one result. Each nested owner still uses `mutate` or `record`; its changes are captured once. An error or cancelled continuation permanently prevents the outer commit, even if a caller catches the error after an earlier nested write succeeded. Workflow uses this seam to keep the final approval decision and its owner's business effect together.

After a transaction is poisoned or a coordinated continuation fails, explicit rollback has 250 ms to complete. Commit on that transaction also takes the rollback path. If rollback cannot be confirmed, the boundary returns `Error::UnrecoveredTransaction`. The unit that held it must close the connection with `db.discard()`.
