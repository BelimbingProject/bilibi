# ADR 38: One connection per unit of work, held by the host and passed down

**Document Type:** Architecture Decision Record
**Status:** Proposed
**Agents:** claude-code/opus-5.5-xhigh, codex
**Scope:** How request, live-event, job and command code reaches PostgreSQL, and the few connections that are separate on purpose
**Last Updated:** 2026-11-30

> The contract is [`apps/base/database/README.md`](../../../apps/base/database/README.md) ("Units of work"). Sources: [#406](https://github.com/BelimbingProject/bilibi/issues/406), [#539](https://github.com/BelimbingProject/bilibi/issues/539), [#755](https://github.com/BelimbingProject/bilibi/pull/755), [#758](https://github.com/BelimbingProject/bilibi/issues/758), [#994](https://github.com/BelimbingProject/bilibi/issues/994), [#925](https://github.com/BelimbingProject/bilibi/issues/925), [#932](https://github.com/BelimbingProject/bilibi/issues/932), [#951](https://github.com/BelimbingProject/bilibi/issues/951).

## Context

**Any function could take a connection from the shared pool, so a function already holding one could call another that took a second.**

- `Db` was a cloneable handle to the process pool. The registry handed it to every module, and almost every facade, page, job handler and provider kept one in a field and called `self.db.get()` whenever it needed SQL.
- A page that held a connection then called a module (a permission check, an owner proof, a lookup, an audit record) that took its own. Under load every holder waits for its second connection while holding its first, so the pool locks up until the wait runs out (#406, #539).
- #755 (16 Nov) added a per-task check that warned when a task asked for a second connection; #758 (23 Nov) made it a refusal. Each path that the walkthroughs never ran then failed at run time as "Temporarily unavailable": Database Tables (#994), bulk-data reads (#925), activity reads from a Domain (#951), and others fixed one by one before them (#420, #491, #782, #795, #811, #872, #936, #947).
- Each fix added a variant that takes the caller's connection (`get_on`, `_in`) or a named exception (`get_detached`). The next module repeated the mistake, because nothing stopped it.

**What was missing:** nothing tied a unit of work (a request, a live event, a queued job, a command) to its connection. The connection was ambient: any code could reach the pool, and the rule "one at a time" existed only as a run-time check on the paths that happened to run.

## Decision

**The host opens one unit of work per request, live event, job, tick or command, and passes it down. Module code receives the unit and cannot reach the pool.**

### The unit of work

- `bilibi_database::Db` is now the unit of work, not the pool. It holds at most one pooled connection, taken on first use and returned when the unit ends. It is not `Clone`, and no method of it yields a second connection.
- `db.get()` (shared borrow) is the unit's connection for reads; several futures sharing `&Db` share it. `db.get_mut()` (exclusive borrow) is the same connection for a transaction; `db.get_mut_to_read()` is that borrow for a transaction that only reads, so a live page's click is not taken for a write.
- Module and Domain code takes `db: &Db` or `db: &mut Db` as a parameter, or a client or transaction borrowed from it. Facades, page states, job handlers and providers keep no `Db` field, and the registry offers no pool service.
- The host opens the unit:

| Unit of work | Opened by |
| --- | --- |
| A web request, a download, an agent call (`/api/v1`, MCP), a webhook | Web, per request (`PageRequest::db`) |
| A live-page event or refresh | Web, per event (`LiveRequest::db`) |
| A queued job attempt | Queue's executor, per attempt (`Handler::perform`'s `db`) |
| A schedule tick, a resident reading, a software or performance loop step | The Base runtime that drives it |
| A command (`bilibi-web migrate`, `seed`, `create-owner`, ...) or a walkthrough's `main` | The command |

### Transactions

- **Nested work joins the outer transaction.** A transaction borrows the unit's connection exclusively, so while it is open the compiler refuses any other use of `db`. A nested owner therefore takes the transaction (`&mut MutationTransaction`, `&Transaction`, or a client borrowed from it) and runs inside it, as the `_in` methods always did.
- **A callee that must undo only its own part** takes a savepoint of the caller's transaction (`Transaction::savepoint`, or a `SAVEPOINT` the callee releases or rolls back itself, as Grid's bounded reads do). It never opens a transaction of its own.
- A reviewed write that needs to run its mutation to calculate a preview uses `WriteHandler::simulate_preview`. The plan or job runs the preview through `MutationBoundary::simulate` or `MutationTransaction::simulate`, which roll back the savepoint and discard its callbacks. The owner can use `WriteHandler::preflight_preview` for authorization decisions that must survive the savepoint rollback. It runs on the caller’s transaction before the savepoint. The simulated write still rechecks authorization.
- A read handler or plan preview gets the client its door holds (`OperationClient`): the unit's connection, or the door's transaction. Read facades it calls take that client (the `_on` methods).

### Concurrency inside one unit

- Futures joined inside one unit (`join!`, `join_all`) share its one connection; PostgreSQL runs their statements one after another. They cannot open two transactions at once: that needs two `&mut` borrows.
- Work that must run in parallel on separate connections uses separate units. Queue's host opens job slots; `Db::parallel` releases the parent connection before running at most four child units and cancels unfinished work at its deadline.

### Long-running work

- A unit that waits on something slow outside the database (a model call, an outbound HTTP call, a malware scan, a long render) calls `db.release()` first. The connection returns to the pool and the next use takes one again. `release` needs `&mut Db`, so it cannot happen while a transaction or a borrowed client is alive.
- A job that walks many records commits per batch and releases before any slow wait between batches.
- A connection that was closed under the unit (a guard that could not end its session lock closes it, as the server may) is replaced at the next `db.get_mut()`, as the next unit would take a fresh one.

### Connections that are separate on purpose

Each is named, owned by the host and enforced by its shape:

| Connection | For | How it is held to its purpose |
| --- | --- | --- |
| Web edge checks and error branding | Refresh proxy trust or a listener budget before routing, or render an error after the handler ends | The host drops the edge unit before running the handler and ends the handler's unit before rendering an error. The same runtime backstop enforces the order. |
| Queue's claim, lease and endings connections | Taking a job, keeping its lease, telling its owner how it ended | Units of the executor itself, never the job's; the job's own unit is separate. A job's fence (`Execution::begin`) runs inside the job's transaction. |
| `Independent` (`base/database.independent`) | A write that must commit even when the unit's own transaction rolls back: an audited reveal, a spent step-up code, a capture-failure diagnostic, an exchange record | A separate small pool (`DATABASE_INDEPENDENT_POOL_SIZE`). A task that holds an independent connection is refused a pooled one, so the lock order is always pool first, then independent. A new use is an escape hatch the pull request explains. |
| `Background` (`base/database.background`) | Work a module starts and does not wait for (a sign-in alert, a listener reacting to ended sessions) | Opens a fresh unit in a new task and returns nothing to wait on, so the starter can never hold its connection while waiting for the background one. A new use is an escape hatch the pull request explains. |
| PostgreSQL commit notifications (`bootstrap.database_notifications`) | Wake subscribers such as the Finance posting pages after a commit | The host opens one connection per named channel outside the pool. Subscribers receive payloads or a refresh hint through `Notifications`. The connection itself stays private. |
| The release follower's `LISTEN` connection | Hearing that a release arrived | Opened by Software's host loop with its own connection, outside the pool. |

### Enforcement

| Layer | What it refuses |
| --- | --- |
| Types (compile time) | Module code has only the unit it was given. `Db` yields only its own connection, and a transaction borrows it exclusively. |
| Crates (CI, `scripts/db-hosts.py`) | Only named host crates depend on `bilibi-database-pool`, where `Pool` and `Pool::open` live, or on `deadpool-postgres`. Any crate may use the pool crate in a walkthrough (a dev-dependency): a walkthrough's `main` is a host. Runtime modules cannot depend on the web host or on fixtures, which can open outside checking connections. |
| Clippy (CI) | `tokio_postgres::connect`, `Config::connect` and `Config::connect_raw` (a raw connection beside the pool), except at named host sites. |
| Escape hatches (CI, `scripts/exceptions.py`) | A pull request that adds `Independent`, `Background` or `Notifications` explains it under `## Exceptions`. |
| Run time (backstop) | A task that holds a connection or is waiting for one cannot start a second pooled checkout. The refusal names both call sites. The same check enforces checkout order for the independent pool. |

## Consequences

- A facade method's signature says whether it touches the database (`db: &Db`), writes (`db: &mut Db`) or runs inside the caller's transaction (`tx`). A missing connection is a compile error at the call site, not a 503 on a path nobody ran.
- Every module is migrated in the same change, with companion pull requests for the official Domains: no module keeps a pool handle.
- One request uses at most one pooled connection, plus at most one independent connection for the moment of a single evidence write. Pool sizing follows the number of concurrent units, not their call depth.
- The `_on` and `_in` variants stay where a read or write must also run inside a caller's transaction; the case-by-case "take the caller's connection" variants added only to dodge the refusal are no longer needed.
- `Db::get_detached`, `try_get_detached`, `get_independent` and `Connection::take` are gone. A unit whose connection carries session state, or whose transaction could not be rolled back, calls `db.discard()`, which closes the connection instead of returning it.

## Rejected alternatives

- **Keep the run-time check and fix callers as they fail.** That is what recurred: the check only sees executed paths, so every unexercised path is a production failure waiting to happen.
- **A unit of work in a task-local, reached through an ambient `Db::get`.** No signature changes, but exclusivity for transactions would be a run-time lock or refusal again, and a spawned task would silently lose or share the unit.
- **One shared, locked connection per unit.** A nested owner that takes the lock while its caller holds it deadlocks or is refused at run time: the same failure in a different place.
- **Nested transactions as savepoints on a shared handle.** Hides where a transaction begins and lets two joined futures interleave transaction statements on one connection.
- **A bigger pool.** Moves the cliff without removing it: once callers outnumber connections, nested asks lock up again.
