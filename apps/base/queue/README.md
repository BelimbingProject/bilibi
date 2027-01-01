# Durable Queue

**Use it for:** background work: a durable job enqueued in your write's transaction, retried, and run as a named system principal.

**Not for:** `tokio::spawn`, a jobs table or a worker loop of your own, or a reader that never finishes (a live connection is a `base/residents` reader, which takes no job slot).

Queue stores every job in PostgreSQL. Owners contribute a `Worker` through the
`base/queue.workers` typed catalog, using `Contribution::new` and source provenance.
Boot rejects invalid/duplicate worker IDs and attempts outside 1–100. The worker's
validator must reject unknown keys and enforce its own business types; it can
normalize values. Queue applies the transport bounds both before and after that
validator: object root, depth 8, 100 members per container, 128-byte keys,
16,384-byte strings, and 65,536 bytes encoded JSON. Only the default queue is
supported. Callers cannot choose attempts, transport metadata, or actor identity.

Use `Queue::enqueue_for` with the sealed `Scope` and the owner's existing
`MutationTransaction`. The audit context must match the tenant/user in that
scope. It refuses a job-channel scope (`Channel::Job`): a handler continues its
work with `Queue::enqueue_next`, which carries the AI marker, or enqueues
Platform work with `Queue::enqueue_system_within`. For tenant-wide work, use `Queue::enqueue_tenant_wide` to capture the same actor without a work company.

`Queue::enqueue_next(tx, execution, scope, ..)` takes the sealed scope of the person the next job runs as, and the transaction must be that person's. The scope is in the execution's tenant, with one exception: a system principal's execution (an installation-wide sweep such as scheduled reports) may queue a person's job in another tenant. Such a job never carries the execution's `ai_connection_id`.

Queue inserts through `mutate`, so insertion or audit failure poisons the
transaction. Owner writes, job insertion, and audit evidence commit or roll back
together. A returned `JobRef` is provisional until the outer commit. Queue audit
rows exclude arguments; jobs should contain references, never secrets.

Actor user and optional Person/Organisation/Affiliation IDs are captured in
separate columns, together with the selected work company, optional originating
AI connection ID (`ai_connection_id`), worker owner and trace ID. Names, email, CSRF,
sessions and passwords are never copied. These are historical references, not
proofs of current authority. There are no foreign keys to Core identities: a job
survives deletion so execution can record an explicit refusal. `user_actor` lets an owner that has already authorized its own read identify the user on its tracked job, bounded by tenant and worker; a pruned or non-user job returns no actor. It grants no access.

`Queue::enqueue_system_at_within` takes the same principal, worker and arguments as `enqueue_system_within`, plus a UTC `SystemTime`. The job commits with the caller's writes and is eligible only at that instant. A future instant starts in `scheduled`; an instant already past runs immediately. This controls the first eligible instant of that job. Infrastructure failures and expired leases continue to use Queue's existing retry policy. Owners can use a new delayed job for each business retry, recording their retry count and chosen delay in their own transaction.

Owners also contribute a `HandlerBinding` through `HANDLERS`, using
exactly the same worker ID and module provenance. Its `service` must belong to
that module and resolve to `HandlerService(Arc<dyn Handler>)`; its `capability`
must be declared in Authz. `Executor::from_services` runs after all services are
installed, so Queue never depends upward on owner modules. Missing, foreign or
unknown bindings refuse executor startup. The Web host starts the executor with
10 slots, one-second polling, 30-second leases and a 15-minute attempt timeout.
Other private hosts can configure bounded `Config` and use `run`
with a Tokio watch shutdown receiver.

A worker that must also run in tenants other than the platform operator's
contributes a `CapabilityPolicy` to `CAPABILITY_POLICIES` under its worker id
(same module): the key for a named system principal and the key for a person
in those tenants. Each attempt then decides exactly one capability, chosen
from the job's actor kind and the live operator classification
(`bilibi_authz::in_operator_tenant`): the binding's `capability` in the operator
tenant, the policy's key elsewhere. It is never chosen from arguments, never
tried as one of several, and `Execution::begin` rechecks the same key. Without
a policy the binding's `capability` decides everywhere. Schedule's
`TENANT_POLICY` is the one user of this today (per-tenant scheduled work, ADR 17).

Workers can contribute `TenantFifo` under `TENANT_FIFO` with their own worker ID and a function that derives an order key from validated arguments. A constant key orders all of that worker's jobs in a tenant. Among jobs with the same tenant, worker and key, only the oldest pending job can be claimed. Its scheduled time, lease or retry backoff leaves followers in that group waiting.

PostgreSQL `FOR UPDATE SKIP LOCKED` claims serialize across app processes.
Claims increment the durable attempt before invoking owner code. An expired
lease is recovered as retryable, or discarded at the attempt limit. Retry delay
is `min(3600, 2^attempt)` seconds for both owner failure and expired leases.
Heartbeats renew only a still-live matching token; completion, retry and cancel
are likewise fenced. A stale executor cannot overwrite a newer claim or a
cancellation. Shutdown drops in-flight futures and leaves their leases for
recovery. Handler/validator panics, timeouts and invalid results retry within
the captured attempt budget; infrastructure errors preserve durable recovery.
A handler that must wait uses `Execution::defer_until` inside the transaction
from `Execution::begin`. Queue schedules the same job under its lease fence and
restores the attempt used to claim it. After committing the deferral, the handler
returns `Outcome::Completed` to release the worker slot.
Only bounded safe failure codes are stored, never error payloads or arguments.
Every finished attempt (`completed`, `cancelled`, `retryable` or `discarded`) records one Base Audit action `queue.job.finished` in the job's tenant with `job_id`, `worker_id`, `attempt`, `state`, `result` (`succeeded`, `refused` or `failed`), and `failure_code` when present, never job arguments. Attempts are attributed to the job's re-proven principal, or to system principal `queue` when preparation never resolved an actor or when the claim reaper moves an expired lease without a worker (`failure_code = "lease_expired"`). Claims, heartbeats, deferrals (`Execution::defer_until`) and retention deletes write no audit actions.
One failed heartbeat (a database error) does not end the attempt if the next beat still falls inside its lease; otherwise the handler is dropped. A pending heartbeat (behind the row lock of an owner's fenced transaction, or waiting for a busy pool) stays in flight while the attempt runs, without a separate heartbeat timeout. An answer that the lease is gone stops the handler; the overall attempt timeout and shutdown still apply.

A slot or the endings loop that ends while the process runs, by a panic or an unexpected return, is started again after a poll interval. The log names which loop and the cause. Shutdown is not that end: the loop returns because the process is stopping, often before the supervisor notices the watch, and that return is not logged and not restarted.

A slot that ran a job claims the next at once, so a busy process is not capped at
one job a second per slot; it waits only when it claimed nothing (or hit an error). A job that failed waits in the database (`available_at`, the
retry backoff), so claiming at once never runs it early.

Idle slots do not each poll: one of them watches the queue for all, with one statement a second (`store::next_due`), and opens the claim transaction only when a job is due, a lease ran out or a waiting job came from an AI connection. When it claims a job, the next idle slot takes the watch and looks at once, so a burst still fills every slot. A committed enqueue, retry or resume wakes the watching slot in the same process at once, and a job due within the second is claimed when it is due. A job another process queued is found at the next poll.

A claim reads expired leases
(`base_queue_expired_leases`) and due ordinary jobs (`base_queue_claim_ordinary`), and seeks directly to the oldest job in each FIFO group (`base_queue_tenant_fifo`).
It considers due times only for those heads and ordinary jobs.
Both time searches compare with
`now()`, the claim transaction's start, because a volatile `clock_timestamp()`
cannot bound an index scan. Keep it that way when you change `store::claim`.

Each attempt reconstructs a current `Scope` through Tenancy Authentication and
requires the same captured identity and the exact captured desk (`work_company_id`). Every attempt and `Execution::begin` re-proves access to that desk. A removed desk refuses execution; a browser switch never changes queued work. Inactive,
deleted, changed or denied actors cancel with `actor_refused`; transient DB
failures retry. Arguments are validated again. The binding's capability is
checked before invoking the handler. Use `Execution::begin` for owner database
writes (to write another module's records, call its contract through
`bilibi_agent_api::job`, ADR 10): it opens the audited boundary, preserves the enqueue trace ID, locks the
job's live matching lease and rechecks actor eligibility and capability in that
transaction. Owners must also reauthorize each target-specific command. Keep
transactions short and do external IO outside them. Cancellation waits for any
already locked business transaction; it cannot undo a committed effect.
At-least-once delivery requires an owner idempotency key, including for external
IO and when a business commit succeeds before queue completion is recorded.
When an owner opens its own transaction, call `Execution::fence` inside that transaction before its effect. A job cannot archive the company its own fence covers: archiving waits for fenced jobs by design.

`Queue::enqueue_system_within` (and `enqueue_system_at_within`) is the same system job enqueued from inside
another actor's transaction, for a Platform delivery edge whose work is not
that actor's command (Base Events delivers a recorded event as
`domain-events`). It also works when an administrator impersonates an account:
the job and its audit row commit with the owner's writes and stay attributed to
the transaction's actor and any impersonator, while the job executes only as
the principal under the same per-attempt declaration and grant checks below.

`Queue::enqueue_system` enqueues as a named system principal (`SystemScope`,
for example Schedule's `scheduler`) instead of a user. The audit context must
already name that principal in the same tenant, and the principal must be
declared in the Authz vocabulary. A system job carries `actor_kind='system'`,
`system_principal` and no party facets. Each attempt rehydrates the principal
(`SystemScope::rehydrate`: live tenant plus current declaration) and checks the
binding's capability through `authorize_system`, which refuses a key the tenant
denied (`Grants::set_system`); a refused principal's job cancels with
`actor_refused`. `Execution::identity` says which kind of actor is running.
`Execution::scope` is `Some` for both kinds (SP1): for a system job it is the
principal's sealed scope, built on every attempt from the rehydrated principal
through `SystemAuthentication::for_system`, so the handler calls owner facades
(Settings, Company targets, Domain facades) with it and each decides by the
principal's name and grants. A handler written when a system job had no scope
may still refuse `Identity::System`. `Execution::begin` re-proves the same
identity inside the owner's transaction.

`lookup` and bounded `states` return redacted state/attempt/failure/hold facts including terminal and `held` states. Trusted owner/scheduler adapters supply a proven tenant; UI/API adapters must authorize their own reads. Workers may contribute an `OnAiTenantOff` policy under `AI_TENANT_OFF_POLICIES` (`Hold`, `Cancel` or `Finish`), defaulting safely to `Cancel` when omitted: only workers whose owner surfaces `held` and offers browser resume opt into `Hold`, all other AI-reachable workers cancel with the reason as `failure_code` (`ai_tenant_off`, or the connection's `ai_connection_revoked` or `ai_connection_off`; so `EndingBinding` or stopped state runs and nothing gets stuck), and workers that must finish once queued opt into `Finish`. `Queue::enqueue_next` carries `Execution::ai_connection` onto continuation slices so multi-slice AI work keeps its AI marker across slices. `Queue::hold_ai_for_tenant` records the tenant's active AI-off hold marker and applies each worker's policy to every non-executing AI-started job (`available`, `scheduled`, `retryable`) inside the caller's audited transaction, recording a `base/queue.job` audit change per held or cancelled job while running attempts finish their current slice; while the marker is present, continuation slices queued via `enqueue_next` record an audited `held` or `cancelled` insert, and transport-level retries, expired-lease recovery, and claim-time enforcement transition AI jobs without a user audit row. `Queue::clear_ai_hold_for_tenant` clears that marker when AI Connect turns back on without resuming already-held jobs. Held heads stay in the FIFO lane index so followers cannot leapfrog a held head. `runs_as` answers whether a job runs as the scope's own account, so an owner whose work several people manage can cancel another person's held job and queue its own instead of releasing it. `resume_for` moves a `held` job back to `available` in an audited browser-only transaction (refusing AI agent scopes), clears its `ai_connection_id` because the person takes the work over (so its continuation slices, retries and deferrals are not held again while AI Connect stays off or its connection stays revoked or switched off), and records a `base/queue.job` audit change whose old side keeps the connection ID. `cancel_for` and `retry_for` join an owner-authorized audited transaction and require matching scope/context. Cancel is idempotent for terminal jobs and also cancels `held` jobs. Explicit retry resets the attempt budget of cancelled/discarded/retryable/scheduled jobs; completed, held and executing jobs refuse replay. Whoever retries takes the work over like a resume: the job's `ai_connection_id` becomes the retrying AI connection, or none when a person retries in the browser, so a job its revoked connection cancelled is not cancelled again. User-delegated and named system-principal jobs are supported; anonymous work and uniqueness policy remain separate extensions.
User-delegated impersonation (`enqueue_for`, `cancel_for`, `retry_for`) is refused until Tenancy supplies a sealed impersonator facet;
caller-supplied audit attribution cannot create execution authority.

## When a job ends without finishing

**A worker whose owner keeps a record waiting on its job declares an `EndingBinding` under `ENDINGS`; Queue then tells the owner once when that job is cancelled or discarded.** Without one, a record waiting on a job that Queue cancelled (actor refused, arguments refused, the handler's own cancel, an owner cancel) or discarded (out of attempts) waits for ever.

| Part | Rule |
| --- | --- |
| Contribution | `Contribution::new(ENDINGS, <worker id>, provenance, &EndingBinding { service, principal, capability })` from the worker's own module |
| `service` | The owner's service, resolving to `EndingService(Arc<dyn Ending>)` |
| `principal` | A system principal the same module declares; boot refuses another module's |
| `capability` | Inside that principal's declaration; decided (`authorize_system`) in the telling transaction. The principal holds it as installed (ADR 47); a tenant's deny still wins |
| Call | `Ending::ended(tx, scope, &Ended)`: `scope` is the principal's sealed scope in the job's tenant, `Ended` has the job ID, worker, `State::Cancelled` or `State::Discarded`, failure code and validated arguments, never the actor |
| Transaction | One audited transaction per job, attributed to `System · <principal>` (action `queue.job.ended`); the owner's writes and the job's `ending='told'` commit together, so the owner is told exactly once |
| Idempotent | Level-triggered: return `Ok` when nothing waits on the job any more (the record moved on or is gone) |
| Failure | An error, panic or timeout rolls back and is tried again with the job backoff (`min(3600, 2^n)` seconds), 25 times, then `ending='failed'`, counted on System Info |
| Retry | `retry_for` makes the job alive again and clears its ending, so a second ending is told again |

- Each executor runs one endings loop beside its slots, up to 100 jobs a pass, told serially with each telling bounded at 60 seconds (or the attempt timeout, if shorter); after a full pass in which every job was told it goes straight to the next, otherwise it waits a poll; processes skip each other's rows (`FOR UPDATE SKIP LOCKED`).
- Move the waiting record to a named state through the owner's normal path (a Workflow edge for a business status), and give people a permission-gated way to run it again. `base/privacy` is the first user: a request job that ends moves the request `running → failed`, as `privacy-monitor`.

## Retention and the status line

**Finished jobs are deleted after `queue.jobs.keep_days` days (default 30) by the daily `base/schedule.queue-retention` task.**

| Part | Rule |
| --- | --- |
| Setting | `queue.jobs.keep_days`, global, 0 to 3650, on System Settings under Schedule; 0 keeps every job |
| Task | `base/schedule.queue-retention`, 03:47 UTC, forbid overlap. Schedule contributes it because Queue is upstream of Schedule (`apps/base/schedule/src/queue_retention.rs`). It deletes for good, so it waits until a person enables it or saves the keep time ([Schedule](../schedule/README.md#installed-jobs-run)). |
| Deleted | `completed`, `cancelled` and `discarded` jobs last touched before the cutoff, 10,000 per statement (`Queue::prune`) |
| Kept | Jobs that are not finished, and a cancelled or discarded job of a worker with an `EndingBinding` until its owner was told (untold and `failed` endings stay) |
| Audit | None per deleted job: housekeeping over transport state. The audit rows of the enqueue and of owner commands stay |
| Owners | `lookup` answers `NotFound` and `states` leaves out a deleted job. Record what you need from a job when it ends; do not read a job older than the retention as proof |

System Info's Queue line (`health_status`) counts waiting, retryable, discarded and unrecorded jobs from partial indexes (`base_queue_claim`, `base_queue_jobs_discarded`, `base_queue_jobs_ending_failed`), so it never reads the finished jobs. With retention on, the discarded count covers the retention period.

```sh
BILIBI_DISPOSABLE_QUEUE_DEMO=yes cargo run -p bilibi-queue --example queue-retention-walkthrough
```

On a fresh disposable database it migrates, then prints the setting's default, that 0 keeps every job, the refusal of a number of days out of range, the status line equal to a full count, which of ten seeded jobs a 30-day pass deletes and keeps, a 25,000-job pass over several batches, and the indexes.

## Running proof (no unit tests)

Use an explicitly disposable PostgreSQL database, never the normal development
database. Create it with your local PostgreSQL tools and set `DATABASE_URL` to
that database. Migrate it, then run the owner walkthrough, which installs the
walkthrough fixture accounts itself:

```sh
cargo run -p bilibi-web -- migrate
BILIBI_DISPOSABLE_QUEUE_DEMO=yes cargo run -p bilibi-queue --example queue-walkthrough
BILIBI_DISPOSABLE_QUEUE_DEMO=yes cargo run -p bilibi-queue --example queue-walkthrough -- inspect
```

The walkthrough prints external visibility before commit, atomic owner/job/audit
rollback and commit, argument refusals, and mismatched scope/context refusal.
`inspect` runs in another process and prints persisted redacted job summaries.
The two contributed workers are linked only into the example; production has no
specimen worker. An empty production worker catalog is valid.

The private executor walkthrough below also proves SP1: `enqueue-system secret`
enqueues the specimen job as the declared principal `queue-specimen`; after
`revoke` denies its two capabilities the worker cancels it with `actor_refused`,
and as installed, or after `grant` (`Grants::set_system`, step-up off for this
fixture binary), it runs as `System · queue-specimen`, reads the encrypted company setting
`queue.specimen.secret` through `Execution::scope()` (printing only that it
decrypted and its length) through the setting's principal read capability, not
its separate human editor capability, and records its effect; `revoke-secret`
keeps the job running but makes Settings refuse the secret (`secret_refused`).
The same successful job reads `queue.specimen.legacy-secret`, whose definition
has no principal read capability, through its existing editor-capability
fallback.
`inspect` prints the audit rows of the effects with their principal.

`enqueue-delayed complete 60` queues the same principal's specimen for one minute later. Run the worker immediately and inspect the job while it waits. It stays `scheduled` with no effect until its `available_at`, then runs once. A cancelled scheduled job remains cancelled after its due instant. An enqueue rolled back by its caller leaves no scheduled job.


## Private executor walkthrough

The private executable links Queue and the Platform it runs in; the fixture's
accounts sign in through Core User's verifier (the executable binds none of
its own), and `prepare` migrates the database and installs the fixture. On a
fresh disposable database, with `BILIBI_SETTINGS_KEY` set:

```sh
export BILIBI_DISPOSABLE_QUEUE_DEMO=yes
cargo run -p bilibi-queue --example execution-walkthrough -- prepare
cargo run -p bilibi-queue --example execution-walkthrough -- enqueue restart
cargo run -p bilibi-queue --example execution-walkthrough -- worker
```

In another terminal, `inspect` prints durable facts. Kill only the PID printed
by that private worker while the restart job is executing, then launch `worker`
again. With the specimen's three-second lease, the job expires, backs off and
finishes on attempt two with one effect in `queue_execution_effects`. Ctrl-C
stops the private executable gracefully. It never drives Herdr or shared app
processes. The contributed worker/handler is absent from production.

Other enqueue modes: `retry`, `discard`, `cancel`, `panic`, `invalid`,
`heartbeat`, `slow-fence` (holds the fence open `QUEUE_DEMO_HOLD` ms, 2500 by default, past two heartbeats yet inside the lease), `timeout`, `late-write`, `fenced-write`, `company-write`, `complete`, `secret`
(reads the company secret as the actor; `enqueue-system secret` as the
principal; `BILIBI_SETTINGS_KEY` must be set for `prepare` and `worker`).
`grant`, `revoke-secret` and `revoke` change the principal's grants as the
fixture administrator. `prove-human` gives the fixture manager only the
principal read capability and proves the separate editor capability still
refuses the human editor and reveal paths. `cancel JOB_ID` and
`retry JOB_ID` use the production audited owner commands. `QUEUE_DEMO_RUNTIME`
sets the private attempt timeout (seconds); `QUEUE_DEMO_LEASE` sets its lease
(three seconds by default). The heartbeat mode takes eight seconds, exceeding
the default lease without a second attempt. The effect
uses job ID as an owner idempotency key. To demonstrate current actor refusal,
set the enqueuing account's `users.status` to `suspended` after enqueue and
before starting the private worker. To demonstrate reauthorization before a
delayed write, change the specimen's `principal_capabilities` row for
`companies.update` to false while `late-write` is executing. Both refuse the
owner effect. All such manual database changes belong exclusively in the
disposable specimen DB.

`company-write` runs the owner's company checks and its company-scoped effect inside the job's fenced transaction (`Execution::begin`), then assigns the primary company, saves a field and an unchanged code through the Company facade, and shows a changed code refused at once. It proves the workplace recheck and write guard do not block each other on the job's one unit of work (ADR 38).

**A revoked or switched-off AI connection stops the jobs it started.** `Queue::hold_ai_for_connections_in(sql, connections, AiConnectionEnd::Revoked | SwitchedOff)` is the tenant shutoff for single connections: the connections' owner module (Core Agent) calls it inside the write that ends them and returns its changes from that write.

- It records one marker per connection (`base_queue_ai_connection_holds`, keyed by the connection alone because a connection can work in several tenants) and applies each worker's `OnAiTenantOff` policy to every non-executing job those connections queued, in every tenant, with one `base/queue.job` audit change per job.
- While a marker is present, inserts (`enqueue_next` slices included), retries, deferrals, expired leases and the claim itself follow the same policy, exactly as under the tenant marker. A running attempt finishes its slice.
- The reason is `AiConnectionEnd::code()`: `ai_connection_revoked` or `ai_connection_off`, as `hold_reason` on a held job and `failure_code` on a cancelled one. When the tenant marker is present too, its reason wins.
- `Queue::clear_ai_hold_for_connections_in` clears the marker when a connection is switched back on. Held jobs stay held until a person resumes or cancels them in the browser. A revoked connection's marker is never cleared.

User job scopes carry `Channel::Job` through `Execution::scope`, `Execution::identity` and live reproof. Passing a job scope directly to an owner facade keeps background restrictions, including Workflow's refusal to approve.

Queue's implementation modules are private. Import `Execution`, `Executor`, `Config`, `OnAiTenantOff`, `AI_TENANT_OFF_POLICIES`, `AiSwitchOffOutcome`, `AiConnectionEnd`, handlers, observers, endings and job-state types from `bilibi_queue`; use `Queue::enqueue_for`, `Queue::enqueue_next`, `Queue::hold_ai_for_tenant`, `Queue::clear_ai_hold_for_tenant`, `Queue::hold_ai_for_connections_in`, `Queue::clear_ai_hold_for_connections_in`, and the root `lookup`, `states`, `runs_as`, `resume_for`, `cancel_for`, `retry_for` and `validate_arguments` APIs. Their authorization and lease rules are unchanged.

## Throughput walkthrough

```sh
BILIBI_DISPOSABLE_QUEUE_DEMO=yes cargo run -p bilibi-queue --example throughput-walkthrough
```

On a fresh disposable database it runs one slot with a one-second poll interval and proves that 30 quick jobs finish in a fraction of 30 seconds, each exactly once; that an idle slot opens no claim; that a failing job still waits its backoff before its next attempt and is discarded after its last; and that 250 cancelled jobs with an ending hook are all told in less than one ten-second poll, the loop going straight from one full batch to the next. With ten slots and a five-second poll it then proves that a committed job starts at once, that ten one-second jobs run together, and that a job due in two seconds runs when it is due.
