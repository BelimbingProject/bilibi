# Workflow status kernel

**Use it for:** record statuses and their allowed moves, status history, approvals (approvers, rules, cover, reasons, history), long-running process runs and process steps a tenant edits.

**Not for:** an approvals table, status-history table, state machine or step editor of your own.

Workflow owns status configuration, edges, subject bindings, append-only
history, and immutable versioned process runs with their lifecycle and
worker leases. Its facade accepts a sealed
`bilibi_tenancy::Scope`, a subject kind (public key or alias) and the owner's
record ID. It never queries an owner's table: the owner proves identity, tenant
and current status through its `SubjectAdapter`. Committed transitions are
sent through the durable outbox described below.

## Contributions

An owner declares `base/workflow` as a module dependency and submits immutable
`bilibi_workflow::Contribution` values to the `CONTRIBUTIONS` consumer through
`bilibi_module_registry::Contribution::new` with source provenance:

- `Subject { key, aliases, adapter }`: one per owned record type.
- `Guard { key, aliases, adapter }` and `Action { key, aliases, adapter }`:
  owner hooks, referenced by key or alias from an edge.
- `Flow(Flow { code, label, subject, active, statuses, edges })`: default
  statuses and edges. Each edge may name a capability, guard and action.
- `HumanAction(HumanAction { key, label, subject, capability, executor,
  handler })`: an action a signed-in person performs on an owned subject (see
  Human actions).

Boot rejects a contributor that does not depend on `base/workflow`, invalid or
duplicate keys (lowercase dotted segments, at most 255 bytes), duplicate aliases,
a flow whose subject belongs to another module, two flows on one subject, edges
whose statuses are missing, whose `settings`/`metadata` are not JSON objects,
whose capability is not in the Authz vocabulary, or whose guard/action is not
owned by the same module. A human action must have a valid key unique per
subject, a label, a vocabulary capability and a subject its own module owns.
Contributions perform no I/O.

## Versioned processes

`Process { key, version, subject, adapter, steps }` contributes a durable run
graph for one registered subject type. Versions are positive integers, step
keys are unique, dependencies must name a step in the same graph, and cycles
are rejected at registry build time. Each process key keeps one owner and
subject across its installed versions.

The registry compiles every contribution into an immutable definition and a
SHA-256 fingerprint over its key, version and ordered step contracts. Step
field order is fixed, object keys in input and metadata are sorted recursively,
and array order is preserved. Floating-point values are rejected so a
serializer change cannot silently alter the fingerprint. Change the version
when changing any step contract, and retain old versions while their runs need
them.

The first authorized start inserts the key/version fingerprint into
`base_workflow_process_versions`; a database trigger refuses updates and
deletes. `Engine::start_run` and `start_run_in` ask both the subject adapter
and process adapter to authorize `StartRun` inside the audited transaction.
They namespace the caller's idempotency key by tenant and definition, create
the run, materialize its complete graph and append its initial events
atomically. Repeating a start returns the same run and work-item IDs when the
subject, version, fingerprint, input, priority and correlation key match; a
changed request conflicts.

`Engine::get_run` and `run_events` re-authenticate the scope, prove the live
subject, ask both adapters to authorize `ReadRun`, then check the saved
fingerprint and every persisted step and dependency before returning anything.
Reads take no row locks and graph reads are bounded by the installed definition
size. A changed contribution under a saved version conflicts; a malformed
saved graph is refused.

## Tenant definitions

A tenant edits and publishes its own process definitions, and a new run uses the newest published version ([ADR 44](../../../docs/architecture/decisions/44-workflow-definitions-are-tenant-configuration.md)).

**Use it for:** steps a customer changes without a release. A process only your code may change stays a `Process`.

| Term | Meaning |
|---|---|
| Definition | One tenant's process for a key and a subject. |
| Draft | The one editable copy. Each save names the draft it replaces, so two editors cannot overwrite each other. |
| Version | A published, immutable copy with a SHA-256 fingerprint. A run pins the version it started on. |
| Code default | A `Process` whose every step maps to a step kind by its executor key. A tenant copies it to a draft. |

### Let tenants edit your processes

Contribute two things for a subject your module owns:

- `Contribution::StepKind(&StepKind)`: one per kind of step. `fields` drive the editor form, the agent schema and the checks; `rules` (a `StepRules`) add your own checks and name the outcomes paths leave by (`Plain` has one outcome, `Terminal` none). Set `sensitive` when the step sends to many people or calls out, so publishing asks for 2FA.
- `Contribution::ProcessOwner(&ProcessOwner)`: the step limit, rules for the whole definition, the records a picker offers, what happens on publication, and the run policy for keys with no code default.

A module that keeps a definition per record creates it with `Engine::ensure_definition_in` when the record is created. Its key starts with the module ID, dots for slashes.

Do not build a step list, step form or path renumbering of your own. The editor at `/workflow/definitions/{id}` edits every contributed kind.

### Doors

- Page: `/workflow/definitions` under Administration.
- Agent operations: `base.workflow.definitions.{list,versions,get,validate,diff,draft.save,draft.discard,publish,restore,copy}`.
- History: the changes to `base/workflow.definition`, on the editor's title row for whoever may edit it. **Approval rules** shows the changes to the policies a person may manage; a change saved before a policy's audit values named its company shows to the audit permission only.

Capabilities `workflow.definition.view`, `.manage` and `.publish` are held by Tenant Owner and Tenant Admin. Adding or changing a step also needs that kind's capability.

`examples/definitions.rs` runs copy, edit, publish, run and restore against a disposable database, and `examples/reference/catalogue.rs` is the specimen catalogue.

## Run lifecycle

`Engine::update_run(scope, run_id, command)` applies one `RunCommand`;
`update_run_in(&mut MutationTransaction, ...)` commits it with the owner's
other business writes, and a refusal poisons that whole transaction. Each
command re-authenticates the scope, locks the subject, then the run, then its
work items, and asks both adapters to authorize its own operation
(`ReconcileRun`, `CompleteWork`, `SignalRun`, `PauseRun`, `ResumeRun`,
`SupersedeRun`, `WaiveWork`, `BlockWork`). `ReadRun` never grants any of them.

- `Complete { step_key, completion }` finishes an `available`, due item of a
  running run. `completion.expected_version` and `executor_key` must match the
  item, so a stale or misrouted completion conflicts. The outcome, output and
  `result_ref` are saved once; a completed item never changes again.
- A dependency accepts the outcomes it lists (default `completed`). An `All`
  step needs every dependency accepted; an `Any` step needs one. When no
  acceptable outcome can still arrive, the step is blocked with an event, and
  that block propagates downstream.
- `Signal { name, payload, idempotency_key }` marks every unfinished item that
  requires `name`. Repeating the same key and payload is a no-op; the same key
  with another signal or payload conflicts. Signals need a running run.
- A released step starts its timer at the later of the run's `available_at`
  and now, plus `delay_seconds`, and becomes `available` once due. `Reconcile`
  expires dead leases (see below) and releases due timers; the periodic
  every-tenant sweep is W6, so until then a claim or `Reconcile` does it.
- `Pause { reason }` and `Resume` toggle a running run; repeating either is a
  no-op. A paused run refuses completion and signals, and resuming re-settles
  the graph from its saved facts.
- `Supersede { reason }` blocks every unfinished item with cause
  `process_superseded`, keeps terminal work as recorded, and finishes the run.
  A live worker lease refuses it; a finished run returns unchanged.
- `Waive { step_key, reason, outcome }` and `Block { step_key, reason }` are
  the owner or operator path: they finish one unfinished item (pending,
  available or leased, even under a live lease) with the reason as its error,
  then settle the graph. Terminal work returns unchanged.

Every write appends to the run's event log with a contiguous per-run
`sequence`, and the run finishes as `failed`, `blocked` or `completed` (in
that precedence) once every item is terminal.

## Worker leases

`Engine::claim_work(scope, worker, ClaimOptions { lease_seconds, definition_key,
executor_keys, run_ids })` leases one due item to `worker` and returns
`Claimed { run, work_item, claim }`, or `None`. Candidates are chosen without
row locks from running runs saved under an installed key/version/fingerprint,
ordered by run priority, work priority, availability and ID; the chosen run is
then locked in the kernel order and both adapters authorize `ClaimWork`. The
locked run is settled first, so due pending work and expired leases are
candidates too. A candidate refused under its lock is skipped and the claim
examines at most eight candidates in total per call. `approval.wait` items are excluded from candidate selection, including unfiltered claims.
An empty `executor_keys` or `run_ids` claims nothing. Each claim increments
`attempts` and appends `work.claimed` with the worker and attempt.

`Claim { run_id, work_item_id, lease_token }` is the worker's durable
credential: keep it with the in-flight work so a restarted worker can still
finish it. Run and work facts, audit changes and events never carry the token,
and `Claim`'s `Debug` hides it. `Engine::update_work(scope, &claim, command)`
and `update_work_in(&mut MutationTransaction, ...)` apply one `WorkCommand`;
use the `_in` form to commit the owner's business writes with the completion.

- `Heartbeat { lease_seconds }` (`HeartbeatWork`) extends a live lease to now plus `lease_seconds`. It updates the work row and Audit without appending a process event.
- `Complete { outcome, output, result_ref }` (`CompleteWork`) finishes the item
  as `completed`; it is allowed on a paused run, which then stays paused.
- `Fail { error, retryable, category, retry_at }` (`FailWork`) returns
  retryable work with attempts left to `pending` at `retry_at` (UTC whole
  seconds, the caller's backoff; `None` is now) with `work.retry_scheduled`;
  otherwise the item fails with output `{"failure": {retryable, category}}`.
- `Block { reason, output, result_ref }` (`BlockClaimedWork`) finishes it as
  `blocked`.

Each command needs the item to be `leased` under the same token, compared in
constant time, with an unexpired lease; anything else conflicts. Complete,
Fail and Block on an item that is already terminal return it unchanged, so a
worker may repeat its last call; Heartbeat always needs the live lease.

Expiry is fenced on the saved rows, so it survives any restart. Whenever a
running run is settled (any lifecycle command or claim), a lease whose expiry
has passed loses its owner and token and its `version` increments: the final
attempt fails the item (`work.lease_expired_failed`), otherwise it returns to
the queue at once (`work.lease_expired_requeued`). The old worker's token and
any `Complete` read before expiry then conflict. A paused run keeps its
leases until resumed. A live lease is never touched.

`Engine::initialize` is the explicit insert-only seed for flows, statuses and
edges, run by a trusted admin or seed adapter holding
`admin.workflow.definition.manage`. Existing operator configuration always
wins, including inactive flags; boot never calls it and a changed contribution
never overwrites rows.

A production owner seeds its own flow instead of waiting for an operator to run
`initialize`: contribute a versioned production `Seed` whose action is
`SeedAction::Service { service: bilibi_workflow::FLOW_SEEDS, operation: "<flow
code>" }`, from a module that depends on `base/workflow`. The host's explicit
`seed` command inserts that one flow with the same insert-only rule, once per
seed version; give a new flow its own version. An unknown flow code refuses
the seed. Seed inserts are not audit rows, like every production seed. The
`owner` example's `seed` command shows it on a migrated disposable database.

## Human actions

Read available actions through `Engine::available_actions` and have the write contract call the Workflow gate. The gate makes a double-click, a retry and a stale page safe. See the [reference page](#reference-page-and-owner-integration) for the browser and AI Connect integration.

`available_actions(scope, kind, id)` returns the subject version and every contributed action whose capability the signed-in actor holds. An action with an `executor` appears once per due, `available` work item of that executor key in a running run of the subject, carrying the run, item and work version. The reviewed write checks the owner's rules during preview and checks again under lock when it executes.

The write contract passes an `ActionRequest` and takes the actor and tenant from the live scope. Build the request from the offered action and subject version with `ActionRequest::new(...).for_entry(&entry)`. The payload is a JSON object or array without floats, and the request is at most 65,536 encoded bytes. A work-bound action needs the run, work item and work version. Other actions refuse a work binding.

`execute_action(scope, kind, id, request)`, or `execute_action_in(&mut
MutationTransaction, ...)` inside the owner's transaction, re-authenticates
the scope, locks the subject under the owner's `ExecuteAction` policy and
checks the capability. It then locks the tenant/idempotency-key row:

- A saved key replays the first result (`replayed: true`) without running
  anything and before any version check, because the first execution
  legitimately changed the subject. The SHA-256 intent digest over subject,
  actor, action, work binding and canonical payload must match, compared in
  constant time; another subject, actor, action or payload under the same key
  conflicts.
- A new key compares `expected_subject_version`, proves the bound run belongs
  to this subject and locks it with its graph, and checks the item is due,
  `available`, of the action's executor and at `expected_work_version`. It
  then inserts the request row, runs `HumanActionHandler::handle`, completes
  the bound item with the handler's `HumanOutcome` (the `work.completed` event
  names the request and actor) and saves the result.

Everything commits in one audited transaction, so a committed request always
carries its result and any refusal, handler error or cancellation rolls back
the owner write, request row and work completion together. Concurrent
duplicates serialize on the subject lock: one executes and the other replays.
The same key raced on two subjects of a tenant serializes on the key's unique
constraint, and the loser conflicts. The handler must take the actor from the
scope, never from the payload, and must perform database effects only.

## Owner contract

All callbacks receive the kernel's `tokio_postgres::Transaction`. They must not
open or commit another transaction and must perform database effects only.

- `SubjectAdapter::load(tx, scope, id, Load::Read | Load::Lock)` scopes the
  query by tenant and, for `Lock`, locks and rereads the row with `FOR UPDATE`.
  It returns a `Subject` holding only proven id, tenant, status, version and
  plain JSON facts.
- `SubjectAdapter::authorize(tx, scope, subject, operation)` enforces owner
  policy for `Read`, `Transition`, `RecordInitial`, `RecordComment`, `Adopt`
  and `ExecuteAction`, even on edges without a capability.
- `SubjectAdapter::persist(tx, scope, subject, to, request)` writes the proven
  status from the locked status, increments the version and returns every
  change for audit capture. The kernel rereads the row and refuses a persist
  that left a different status or an unchanged version.
- `Guard::check` runs before persist; `Action::execute` runs after it with the
  new status. Any error or cancellation rolls back status, hook effects,
  binding, history and the audit facts together.

Use `Engine::transition(scope, kind, id, to, request)` for a standalone
transition, or `transition_in(&mut MutationTransaction, ...)` when the owner's
other business writes must commit with the transition. The engine runs inside
the owner's audited `mutate`, so a guard denial after an earlier owner write
poisons the whole transaction and the outer commit fails.

A queued or scheduled job, or an owner write made without a signed-in person (such as a public form creating a record), may transition or adopt a subject and may start or drive a process run with the named system principal from its sealed `Scope`. The owner declares the principal and the capabilities it may use; it holds them in the tenant unless an administrator denies one. Workflow rechecks the owner policy for every operation: `Transition` or `Adopt` for status writes, and both the subject and process adapters for each run write. A transition also rechecks its edge capability and every guard. The mutation context must name the same tenant and exact principal, with no impersonator or agent. Audit, and a transition's history fact, then name `System · <principal>`. Explicit reconciliation, comments, recorded facts, approval actions and human actions still require a person.

A transition is refused while an operator views as someone else (Administration › View as), before anything is written: `Error::Refused("Not while viewing as someone else.")`. View as is for seeing what someone sees, not for doing their work. Pages and AI Connect show the reason as it stands. An owner's preview of a write that transitions (a review or confirm step) calls `Engine::preview_transition(scope)` so it refuses the same way. `available` still lists the edges, and recorded facts and comments are not refused for this reason.

Lock order is owner row, then flow and status definitions (`FOR SHARE`), then the subject binding (`FOR UPDATE`).

`Request` accepts `expected_version`, `comment` (≤ 16,000 bytes),
`comment_tag` (≤ 255 bytes), JSON arrays `assignees`/`attachments`, and JSON
objects `metadata`/`input`, at most 65,536 encoded bytes in total. `metadata`
reserves `_workflow` for sealed provenance. A mismatched `expected_version`
conflicts before any hook runs.

`available(scope, kind, id)` lists active edges between active statuses whose
capability the actor holds; guards run only during execution, so availability is
not authorization. `record(scope, kind, id, Operation::RecordInitial, request)`
refuses a subject that already has history; `RecordComment` appends a
same-status fact and requires a non-empty comment. `adopt(scope, kind, id)` locks
the subject under the owner's `Adopt` policy and binds it to its flow, inactive
flows included, without rewriting history; `adopt_in` does the same inside the
owner's create transaction. Rebinding a subject to another tenant
or owner conflicts.

History rows are append-only (a trigger refuses UPDATE and DELETE). A transition
fact's `tat` is the whole seconds since the subject's latest earlier fact that is
not a `record_comment`; it is null on a first transition and on recorded
facts. `history(scope, kind, id, after, limit)` returns a keyset page ordered by
id with `limit` in 1..=500 and `next_cursor` when more rows exist; each fact's
`transitioned_at` is RFC 3339 UTC, so a page renders it through its display
context without depending on a session time zone. `history_on(tx, scope, kind, id, after, limit)` is the same read inside a caller's transaction, with the same limit, live-scope, owner `Read` and tenant checks and no connection of its own. A read handler that holds its door's transaction (`requires_transaction`, or one gathered by `Registry::call_in` / `call_on`) calls it with `client.transaction()`, because `history` needs the unit's `&mut Db`, which a handler holding the connection does not have.

`pending_work(scope, &PendingQuery)` is the bounded worklist: at most `limit` (1..=500) due `available` items of
running runs in the actor's tenant, narrowed by `subject(kind, id)`, `run_id`,
`definition_key` or `executor_keys` (an empty set lists nothing), ordered by
priority, availability and id with a keyset `next_cursor`. Candidates are chosen
without locks and each run is then read through its owner proof, so owner policy
may hide some of a page while the cursor still advances; it is a worklist, not an
owner workbench count, and execution repeats every check.

## Running proof (no unit tests)

Use an explicitly disposable PostgreSQL database, never the normal development
database. Migrate it, then run the private owner example, which installs the
walkthrough fixture accounts itself.
It links a reference subject, guard, action and flow that production never
contributes (`examples/reference/mod.rs`, shared with the Web fixture
executable `apps/web/examples/w7-workflow-reference.rs`).

```sh
export DATABASE_URL='postgres://.../disposable'
export BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes
cargo run -p bilibi-web -- migrate
cargo run -p bilibi-workflow --example owner -- init
cargo run -p bilibi-workflow --example owner -- available 4 1
cargo run -p bilibi-workflow --example owner -- approve 4 1
cargo run -p bilibi-workflow --example owner -- history 4 1
cargo run -p bilibi-workflow --example owner -- history-registry 4 1
cargo run -p bilibi-workflow --example owner -- proof-viewing-as 4/impersonator/1 21
```

`proof-viewing-as` checks that account 4 viewed as by operator 1 is refused with "Not while viewing as someone else." in `preview_transition` and in the transition of record 21, that nothing is written (status, version, history, outbox and delivery jobs), and that account 4's own transition of the record then goes through.

To prove an unattended transition, use the reference principal from this disposable fixture:

```sh
cargo run -p bilibi-workflow --example owner -- init 4 1
cargo run -p bilibi-workflow --example owner -- approve system/reference-workflow 1
cargo run -p bilibi-workflow --example owner -- attribution system/reference-workflow 1
```

The transition passes the same `companies.update` owner and edge checks as the person-driven command. `attribution` prints `system` and `reference-workflow` for Workflow history, and prints the same principal with actor ID `0` for the mutation audit. The fixture's reference-only principal declares `companies.update`, which it holds as installed; production owners declare their principal, and a tenant administrator can deny a key in each tenant.

To prove an adoption without a person, as an owner's create transaction would make it:

```sh
cargo run -p bilibi-workflow --example owner -- adopt system/reference-workflow 5
cargo run -p bilibi-workflow --example owner -- adopt-attribution system/reference-workflow 5
cargo run -p bilibi-workflow --example owner -- adopt-borrowed system/reference-workflow 7
```

The adoption passes the owner's `Adopt` policy (`companies.update` in the reference) and writes no history. `adopt-attribution` prints the binding's audit actor as `system` with principal `reference-workflow`. `adopt-borrowed` opens the transaction as the person and adopts with the principal's scope, and is refused `Forbidden`, as is an adoption after an explicit deny of `companies.update` to the principal.

To demonstrate versioned starts and reads in the same fresh disposable
database, run the process commands in order:

```sh
cargo run -p bilibi-workflow --example owner -- init
cargo run -p bilibi-workflow --example owner -- start-v1 4 1
cargo run -p bilibi-workflow --example owner -- start-v1 4 1
cargo run -p bilibi-workflow --example owner -- drift 4 1
cargo run -p bilibi-workflow --example owner -- run-drift 4 1
cargo run -p bilibi-workflow --example owner -- start 4 1
cargo run -p bilibi-workflow --example owner -- start-changed 4 1
cargo run -p bilibi-workflow --example owner -- run 4 3
cargo run -p bilibi-workflow --example owner -- events 4 3
```

The first repeated v1 start returns the same run and work IDs. `drift` and
`run-drift` refuse the changed graph under saved v1, and `start-changed`
refuses a changed input under the v2 idempotency key. A fresh database assigns
the v1 and v2 run IDs `1` and `3` in this sequence because the replay consumes
an unused database sequence value; use IDs printed by `start` if other runs
already exist.

To prove a named system principal can start and drive runs while keeping its exact attribution and owner checks:

```sh
cargo run -p bilibi-workflow --example owner -- start-worker system/reference-workflow 8
cargo run -p bilibi-workflow --example owner -- claim system/reference-workflow <run> 30 worker-a reference.fetch
cargo run -p bilibi-workflow --example owner -- complete-claimed system/reference-workflow '<claim>'
cargo run -p bilibi-workflow --example owner -- run-attribution system/reference-workflow <run>
cargo run -p bilibi-workflow --example owner -- start-lifecycle system/reference-workflow 9
cargo run -p bilibi-workflow --example owner -- pause system/reference-workflow <run> "Principal pause"
cargo run -p bilibi-workflow --example owner -- resume system/reference-workflow <run>
cargo run -p bilibi-workflow --example owner -- run-attribution system/reference-workflow <run>
cargo run -p bilibi-workflow --example owner -- start-deny system/reference-workflow 10
cargo run -p bilibi-workflow --example owner -- start-borrowed system/reference-workflow 11
```

The start, claim, lease completion, pause and resume pass the subject and process adapters for the reference principal. `run-attribution` prints audit rows for the selected run, its command receipts, work items, events and dependencies. The rows from these commands show actor type `system`, actor ID `0`, principal `reference-workflow` and no impersonator. `start-deny` proves the process adapter can still refuse the principal, while `start-borrowed` opens the transaction as a person for the principal's scope and is refused `Forbidden` before any run is written.

To demonstrate the run lifecycle, start the six-step `reference.lifecycle`
graph and drive it (on a fresh database the run ID is `1`; use the ID `start`
prints otherwise):

```sh
cargo run -p bilibi-workflow --example owner -- start-lifecycle 4 1
cargo run -p bilibi-workflow --example owner -- complete 4 1 first accepted
cargo run -p bilibi-workflow --example owner -- pause 4 1 "Operator review"
cargo run -p bilibi-workflow --example owner -- complete 4 1 second
cargo run -p bilibi-workflow --example owner -- resume 4 1
cargo run -p bilibi-workflow --example owner -- complete 4 1 second
cargo run -p bilibi-workflow --example owner -- complete 4 1 any
cargo run -p bilibi-workflow --example owner -- complete 4 1 all
cargo run -p bilibi-workflow --example owner -- signal 4 1 review.approved
cargo run -p bilibi-workflow --example owner -- complete 4 1 signal
cargo run -p bilibi-workflow --example owner -- reconcile 4 1
cargo run -p bilibi-workflow --example owner -- events 4 1
```

Completing `first` releases `any` while `all` waits for `second`. The paused
run refuses `second`, and after `resume` the completed `first` keeps its
outcome and output. `signal` releases the approval step; repeating it is a
no-op and a different payload under the same key (`signal 4 1 review.approved
'{"approved":false}' approval:1`) conflicts. Completing `signal` starts the
two-second timer on `delayed`; `reconcile` releases it once due, after which
`complete 4 1 delayed` finishes the run. `complete-stale` and
`complete-executor-mismatch` conflict. On a second record, `complete 4 <run>
first rejected` blocks `all`, `signal` and `delayed`; `complete-outer-fail
4 <run> second` completes inside an owner transaction that rolls back, leaving
`second` available; `supersede 4 <run>` blocks the remaining work.

To demonstrate worker leases and their recovery after a crash, start the
four-step `reference.worker` graph (`fetch` allows two attempts; `render`,
then `publish`, depend on it; `notify` is independent). `claim` prints the
claim JSON and exits, which is the crash: its process ends holding a two-second
lease. Pass that JSON back in the record-ID position of a worker command.

```sh
cargo run -p bilibi-workflow --example owner -- start-worker 4 1
cargo run -p bilibi-workflow --example owner -- claim-race 4 1
sleep 3
cargo run -p bilibi-workflow --example owner -- complete-claimed 4 '<fetch claim>'
cargo run -p bilibi-workflow --example owner -- reconcile 4 1
cargo run -p bilibi-workflow --example owner -- claim 4 1
sleep 3
cargo run -p bilibi-workflow --example owner -- claim 4 1
cargo run -p bilibi-workflow --example owner -- events 4 1
```

`claim-race` claims concurrently as two workers, which lease different items.
After the leases expire the old claim conflicts; `reconcile` requeues `fetch`
(version 2) and fails `notify` on its final attempt. The second `claim` leases
`fetch` attempt 2; once that expires too, the next worker's claim fails it,
blocks `render` and `publish`, finishes the run `failed` and finds nothing
claimable.

On a second record, `claim 4 <run> 30 worker-a reference.fetch` (lease
seconds, worker, executor filter) and then `fail 4 '<claim>'` requeue `fetch`
for its second attempt (`fail 4 '<claim>' final` fails it instead).
`heartbeat 4 '<claim>' 120` extends a lease and `complete-claimed` finishes it;
repeating `complete-claimed` returns the same item while `heartbeat` conflicts.
`waive 4 <run> render "Rendered by hand"` releases `publish`, and
`block-claimed 4 '<claim>' "reason"` blocks a leased item. With `notify` leased,
`supersede` conflicts, `block 4 <run> notify "reason"` finishes it anyway, and
the leaseholder's `complete-claimed` then returns the blocked item.

To demonstrate human actions in a fresh disposable database after `init`:

```sh
cargo run -p bilibi-workflow --example owner -- actions 4 1
cargo run -p bilibi-workflow --example owner -- act 4 1
cargo run -p bilibi-workflow --example owner -- act 4 1
cargo run -p bilibi-workflow --example owner -- act 4 1 reference.acknowledge ack:1 '{"note":"x"}'
cargo run -p bilibi-workflow --example owner -- act-stale 4 1 reference.acknowledge ack:2
cargo run -p bilibi-workflow --example owner -- act-outer-fail 4 1 reference.acknowledge ack:3
cargo run -p bilibi-workflow --example owner -- act-race 4 1 reference.acknowledge race:1 '{"handler_wait":true}'
cargo run -p bilibi-workflow --example owner -- act-race-cross 4 1 2 cross:1
cargo run -p bilibi-workflow --example owner -- start-human 4 3
cargo run -p bilibi-workflow --example owner -- actions 4 3
cargo run -p bilibi-workflow --example owner -- act-work-stale 4 3 reference.review.submit review:stale
cargo run -p bilibi-workflow --example owner -- act-race 4 3 reference.review.submit review:1 '{"handler_wait":true}'
cargo run -p bilibi-workflow --example owner -- events 4 <run>
cargo run -p bilibi-workflow --example owner -- actions 2 1
```

The `act` commands build their request from `actions`, as a page would, then
take an action key, idempotency key and optional payload. The second `act`
replays request 1 although the subject version moved; a changed payload under
`ack:1` conflicts, as do a stale subject version and a stale work version.
`act-outer-fail` executes inside an owner transaction that rolls back, leaving
the record version and request table unchanged (`show 4 1`). `act-race`
submits the same request on two connections while the handler sleeps: one
executes and the other replays the same request ID, and `action_count` rises
once. `act-race-cross` races one key on records 1 and 2; record 2 conflicts.
On record 3, `reference.review.submit` is offered for the `review` item of the
`reference.human` run; the raced submission completes it once, releases
`publish` and the action is no longer offered. The viewer (user 2) is offered
nothing. `{"handler_fail":true}` as the payload makes the handler refuse.

Arguments are `command [user-id] [record-id]`; user 4 is the fixture admin.
For `run`, `run-drift`, `events` and the lifecycle commands, the record-ID
position takes a process run ID. Lifecycle commands then take a step key,
signal name or reason; `complete` also takes an optional outcome.
`init` first marks tenant 1 as the platform operator in that disposable
database, because `Engine::initialize` requires the platform capability
`admin.workflow.definition.manage`; production marks the operator through `bilibi-web platform-provision` or `seed`.
Other commands: `show`, `initial`, `comment`, `adopt`, `adopt-attribution`, `adopt-borrowed`, `run-attribution`, `start-borrowed`, `guard-deny`,
`action-fail`, `bad-persist` (persist wrote the wrong status), `stale`
(expected version mismatch), `outer-fail` (owner facade write, then a failing
transition in the same transaction; the outer commit is refused and the facade
write rolls back) and `cancel` (the transition future is dropped mid-action and
the outer commit is refused). Repeat `show` and `history` after each refusal to
confirm nothing was written. Running `init` again changes nothing.


## Reference page and owner integration

`/workflow/reference/{id}` (`src/web.rs`, `templates/reference.html`) is the
generic action, pending-work and history adapter, and the pattern an owner screen follows:

- Read through the facade only: `available_actions` (the subject version and
  the offered entries), `history` and `pending_work` narrowed to the subject.
  The page never queries the owner table, Workflow tables or the request log.
- Render each action as a form with a signed offer. The offer binds the browser session, record, action, idempotency key, subject version and any run, work item and work version. The server verifies the offer when the form is submitted.
- Submit through `base.workflow.reference.execute` and reload from the facade on success. The page and AI Connect call the same Workflow owner and check reference approval again after locking the record. An invalid offer shows “That action is no longer available. Refresh the page.” A stale version shows “This record changed. Refresh the page and try again.” A missing permission shows “Your role does not allow this action.” A missing record shows “This record is not available.” Only `Unauthorized` propagates to the host, which clears the page.
- A signed offer carries the original versions across a reconnect. Resending a completed action with the same offer returns the saved result, including after completed work leaves the action list. The owner applies the action only once.
- Pending work uses `ListColumns` and `FlexTable`.
- **Status history** counts transitions that changed the status. Open the shared [History fold](../ui/README.md#history) to see the full timeline.

The disposable fixtures register the reference route and the AI Connect operations together with the `reference.record` subject. The route and both operations require `admin.reference.record.approve`. The fixture admin holds it through grant-all.

In AI Connect, read `base.workflow.reference.actions` for the current subject version and available actions. Use the returned run, work item and work version for a work-bound action. Use `describe` for the input schema for the reviewed `base.workflow.reference.execute` write. Keep reference actions in their own plan. Use the same idempotency key to retry the same submission. Preview marks a retry with `replay: true` and commit returns the saved result.

Run `BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes cargo run -p bilibi-web --example workflow-parity --locked` on a disposable database to compare the page and AI results, audit history, retries and a permission refusal.

To run the page against the disposable reference owner, in a fresh disposable
database after `init` (and optionally `start-human 4 1` for a work-bound
entry), serve the fixture executable and sign in as the fixture admin:

```sh
export BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes
cargo run -p bilibi-workflow --example owner -- init
cargo run -p bilibi-workflow --example owner -- start-human 4 1
APP_ORIGIN='http://127.0.0.1:4317' BIND_ADDR='127.0.0.1:4317' \
cargo run -p bilibi-web --example w7-workflow-reference
```

`/workflow/reference/1` offers Acknowledge and, for the `review` item, Submit
review; `/workflow/reference/0` and a missing id answer the address/record copy.
A viewer (user 2, no route capability) gets 403. Executing in one tab and then
submitting the same entry in a second tab answers "This record changed"; a
direct denial of `companies.update` for the admin answers "Your role does not
allow this action." while the page stays usable; two rapid submissions of one
rendering raise `action_count` once (`show 4 1`) and one request row.

## Committed transition delivery

Contribute `Contribution::Listener(outbox::Listener { key, subjects, adapter })`
using stable listener and canonical subject keys. Boot rejects duplicate keys,
unknown subjects and contributors that do not depend on Workflow. Listeners
run in key order after the transition commits, under the binding tenant's live
anonymous `SystemScope`. The historical actor is data, never authority.

Use `outbox::TransitionListener::handle` for database effects in the supplied
transaction and return all `Change` values for audit. The kernel commits a
listener receipt with those effects and audit evidence; a subsequent listener
failure cannot repeat an earlier successful effect. A refusal, panic, cancellation
or audit failure rolls back that listener's effects. A restarted worker skips
committed receipts. Perform external IO through an owner's durable outbox,
using `TransitionEvent::event_key` for remote idempotency.

A transition atomically writes owner effects, history, one
`base_workflow_transition_outbox` row keyed by history ID and an immediate
`base/workflow-transition-delivery` queue job. The job is Platform delivery,
not the transition author's command, so it is enqueued as the
`workflow-delivery` system principal (which holds
`workflow.transition.deliver`), from a job-scoped transaction too. Initial records and comments
produce no transition event. Event facts contain the stored edge and immutable
history, including status, version, attribution, comments and time. Delivery
resolves tenant, subject, flow and owner through history's proven binding;
queue arguments carry only a history ID. No actor is re-created from history.

Each delivery claims a five-minute database lease with a fresh token. Successful listener effects are fenced by that token and a row lock; an expired worker cannot overwrite a newer attempt. Failures retain a bounded error code and retry after `2^min(attempt,10)` seconds (maximum 1,024 seconds). An unsuccessful tenth delivery attempt makes the row terminal: `failed_at` records failure, `last_error` retains the bounded error code, and neither maintenance nor direct delivery retries them. An expired final lease also becomes failed. Failed rows and their receipts are retained. Inspect `failed_at` and `last_error` in `base_workflow_transition_outbox`; there is no operator outbox page. Maintenance recovers earlier attempts even if their immediate queue job exhausts retries or its original user is no longer eligible.

The immediate job completes when the event is delivered and cancels when delivery fails terminally. When another
attempt still holds the lease (a process that stopped mid-delivery leaves it
for up to five minutes) or the event is not due yet, the job retries with
`transition_delivery_deferred` instead of completing. It has ten attempts,
which Queue spreads over about 17 minutes, so a retry arrives after the lease
has run out.
The immediate job needs `workflow.transition.deliver`. It runs as
`workflow-delivery`, which holds it as installed so no tenant has to
switch delivery on; a tenant's deny still wins, and the maintenance pass
delivers the event anyway.

`base/workflow-maintenance` appears on `/system/schedule` with a once-per-minute
UTC recurrence, coalesced downtime and forbidden overlap. It runs as installed
until an operator disables or pauses it. The handler uses Schedule's
execution metadata gate; it does not accept unscheduled arguments.
An operator may also call `Engine::maintain_workflows(scope, batch_size,
keep_days)` using `admin.system.schedule.execute`.

Maintenance repairs running process leases and timers using the saved graph and
fingerprint. Owners implement `SubjectAdapter::maintenance_load` to tenant-scope,
lock and prove the owner row under a system identity; the default defers that
owner's runs. It must only load/lock, never apply business policy or effects.
The worker preserves owner → run → work lock order and executes no process,
guard, action or human handler. Missing owners/definitions, changed fingerprints,
inactive tenants and invalid graphs are skipped without changing their runs.
Completed facts remain intact and paused runs remain paused.

A pass is bounded. The scheduled pass visits at most 1,000 running runs, in id
order across all tenants, and continues after the last run of the previous
pass (saved in `base_workflow_process_maintenance`), so unavailable early runs
cannot starve later ones and every running run is visited once per lap: one
minute per thousand running runs. `Engine::maintain_workflows` visits at most
`batch_size` runs. A run with nothing to repair is rolled back and leaves no
Audit row; a repaired run records `workflow.process_maintenance` with its
changes.

Before the sweeps, each pass delivers up to 100 due events and removes
up to 100 delivered rows older than `workflow.outbox.keep_days` (global integer,
1–3,650, default 30), so delivery does not wait for the sweeps or depend on
them finishing. Receipts are removed only with their delivered event.
Pending/leased/failed events, status history, process events and human-action replay
records are retained. Retention never reconstructs or replays old events.

The disposable `owner` example adds these commands (the final ID is a history
ID for delivery commands):

```sh
cargo run -p bilibi-workflow --example owner -- init
cargo run -p bilibi-workflow --example owner -- approve 4 1
cargo run -p bilibi-workflow --example owner -- outbox
cargo run -p bilibi-workflow --example owner -- delivery 4 1
cargo run -p bilibi-workflow --example owner -- outbox
cargo run -p bilibi-workflow --example owner -- listeners-ready
# After the printed available time, retry on two connections:
cargo run -p bilibi-workflow --example owner -- delivery-race 4 1
cargo run -p bilibi-workflow --example owner -- outbox
cargo run -p bilibi-workflow --example owner -- maintenance
```

Initially the second listener inserts an effect and refuses: its insert rolls
back, while the first effect and receipt remain. After `listeners-ready`, the
second effect commits and each listener's count is one. Repeating delivery
skips the delivered event. `execute-queue` runs the real queue executor for four
seconds; `listeners-fail` restores refusal, and `listeners-wait` delays the second
listener for 30 seconds so the operator can stop that example process and
observe lease recovery on restart. `maintenance` also repairs expired work
created by `start-worker`/`claim-race` and releases due timers without executing
the work. These are real database/app commands, with no unit-test runner.

Three commands check the bounds and exit 1 when one is broken
(`scripts/run-walkthroughs.sh` runs them after `init`):

```sh
cargo run -p bilibi-workflow --example owner -- proof-delivery 4 2
cargo run -p bilibi-workflow --example owner -- proof-maintenance 4
cargo run -p bilibi-workflow --example owner -- approval-init 4
cargo run -p bilibi-workflow --example owner -- proof-bell 4
```

- `proof-delivery` approves record 2, leaves its event leased as a stopped process would, and runs the real Queue executor: the job stays retryable while the lease lasts and delivers once it has run out.
- `proof-maintenance` starts three runs: two passes over unchanged runs add no Audit row, a pass that requeues one expired lease adds one, and passes bounded to one run visit the running runs in turn and start again from the first.
- `proof-bell` submits twelve approvals and checks that inbox pages return five, five and two distinct requests, with no cursor after the last page. The bell counts twelve, totals each currency and lists five. After one vote, another reviewer sees the remaining seat with the exact stage deadline. The preparer sees their other requests only while policy lets them decide. The closed bell counts them all, `since` follows the current stage, and the reviewer uses the proposed operation so the item leaves the list. AI reviews stay listed for another connection, without a next step. It also checks that the indexes of migration 008 exist.

## Shared approvals

Workflow gives owners one approval list, company rules, temporary cover, reasons and history. [ADR 15](../../../docs/architecture/decisions/15-shared-approval-cases-in-workflow.md) records the architectural choice and the later owner migrations.

For example, a request can need a manager, then Finance and a technical reviewer together, then a director above an amount. Workflow records those decisions. The owner still posts the journal, books the leave or starts its controlled work. **Approval grants permission to proceed; it does not replace the owner's business checks.**

Existing Finance, People and Supply Chain approval methods remain authoritative until their coordinated conversion. For the production erasure case, see [Privacy requests](../privacy/README.md#requests).

### Owner declaration

Contribute an `ApprovalCase` for an owned subject using `declare_approval_case!`. The declaration emits its fixed wait process, unbound human actions, static operation contracts and shared-page bindings with the owner's provenance. `examples/reference/mod.rs` is the executable declaration and adapter example; it is linked only by disposable reference executables.

| Declaration | Meaning |
| --- | --- |
| `decisions` | Static action, operation contract and business capability for each kind of decision |
| `default_policy` | Pure owner defaults, validated at boot and published only by an explicit action |
| `facts` | The typed routing facts the owner proves: Boolean, Code, Identifier, exact Decimal or Money with a currency |
| `required_capabilities` | Approval permissions every unconditional base policy must require |
| Safety floors | Independence, distinct people across steps, required approval reasons, impersonation restrictions, cover and Step-up |
| Management contracts | Separate permissions and static contracts for rules, recall, cover and exception review |

During its service factory, the owner binds one `ApprovalAdapter` with `Engine::bind_approval_case`, then binds the macro's generated contracts. Duplicate, foreign, late and missing adapters refuse startup. Contributions perform no I/O. Boot creates neither policies nor requests.

The adapter proves company reach and subject visibility, returns the immutable revision, facts and complete preparer and beneficiary identities, resolves declared reporting relationships and rechecks saved decisions against live hard floors. Its `candidate` read must prove another account's company reach and subject visibility before routing or notification; names are not permission. Its `cover_candidate` read also proves the proposed cover account reaches the company before arranging cover. Its `maintenance` method supplies only safe routing facts to the named maintenance principal.

Leave out what the case does not use. These defaults refuse:

| Method | Without your own | Write your own when the case |
| --- | --- | --- |
| `cover_candidate` | nobody may cover | declares `delegation: true` |
| `relationship` | every key is invalid | declares `relationships` |
| `authorize_control` | no control may be overridden | lets a person record a control exception |

- **`candidate_scope`** gives the other account's own live scope for `candidate` and `cover_candidate`, or `None` when it cannot sign in now.
- **`approval_warning`** says, beside Approve on the approval page, what approving does that cannot be taken back. By default nothing is said.
- **`permanent_deletion`** is for a case whose approval deletes something nothing can bring back. It returns how to name what goes, and every approving decision then [needs a person to type that name](#approving-a-permanent-deletion). Leave it out when the deletion can be undone. By default no phrase is asked.
- **`approval_blocked`** says why this person cannot give the approval although they may decide it, for example because the work it starts could not finish as them. Its `ApprovalBlock` holds one sentence for the reason, the next step in a few words, and the page to take it on when this person can use it. It is asked only for the final vote, the one that approves the request: an earlier step or seat is never blocked. For that vote the approval page shows it in place of Approve, the decision is refused with it before a phrase or 2FA code is checked, and they can still reject. By default nothing stands in the way.
- **`deletion_progress`** says where that deletion stands once it is approved: started, finished or stopped, in one short line that also says where to see more. Read it from your own record. Without it the page says only "Approved".
- **`approval_page_facts`** adds facts after the summary on the approval page only. Agent reads, decision previews and stored reviews do not carry them, so put free personal text here rather than in the summary. By default there are none.
- **`approval_page_sections`** adds labelled facts and small tables after `approval_page_facts`, in order, on the approval page only. A table (`ApprovalPageSection::Table(ApprovalTable { label, columns, rows })`) compares offers, lines or amounts. Each column is `ApprovalTableColumn::text(label)` or `ApprovalTableColumn::figure(label)`: figure columns are right-aligned with tabular numerals on the desktop table, and on a phone every row stacks as labelled values with the column label above each value. A table must have at least one column and one row, and every row must have one value per column; a malformed table refuses the page with `Invalid`. Return only values the viewer may see: the adapter's `inspect` and `authorize_company` read that admitted the page is the only permission check, exactly as for the summary and `approval_page_facts`. Agent reads, decision previews and stored reviews do not carry these sections. By default there are none.

  ```rust
  fn approval_page_sections<'a>(
      &'a self,
      sql: &'a Transaction<'_>,
      scope: &'a Scope,
      subject: &'a Subject,
  ) -> OwnerFuture<'a, Vec<ApprovalPageSection>> {
      Box::pin(async move {
          Ok(vec![
              ApprovalPageSection::Fact(ApprovalSummary {
                  label: "Customer".into(),
                  value: "Example Sdn Bhd".into(),
              }),
              ApprovalPageSection::Table(ApprovalTable {
                  label: "Offers".into(),
                  columns: vec![
                      ApprovalTableColumn::text("Offer"),
                      ApprovalTableColumn::figure("Amount"),
                      ApprovalTableColumn::text("Lead time"),
                  ],
                  rows: vec![
                      vec!["A".into(), "12500.00 MYR".into(), "5 working days".into()],
                      vec!["B".into(), "11900.00 MYR".into(), "8 working days".into()],
                  ],
              }),
          ])
      })
  }
  ```
- **The approval page** is headed by the subject's `label` and, while the request waits, says next to the decision buttons how many approvals it needs.
- **`ApprovalPolicy::one_seat`** builds a `default_policy` with one step and one approver, who is never the person that prepared the record.

`apply_in` receives the current `MutationTransaction`. Call the owner's existing `_in` methods there. Capture every owner change once, open no inner transaction and perform no external I/O. Approval, rejection and recall all call this adapter before the request becomes terminal, so reservations and final effects cannot be lost.

### Company rules

**Approval rules** (`/workflow/approval-rules`) publishes immutable policy versions after showing their plain explanation and collecting a reason. Settings holds only the current policy ID; Workflow owns the snapshot, digest, publisher and reason. Initialize a policy explicitly through the owner's reviewed contract or an installation operation.

Policies contain ordered All/Any steps. All needs every seat, each filled by a different accountable person; Any needs one. Each seat can select permission holders, effective role members, a named account or an owner-proved reporting relationship. The selected person still needs the seat's business capability and company reach. Rules may add steps for typed conditions; they cannot remove the owner's minimum controls.

Money comparisons are exact and name the currency. A policy using amount thresholds must cover the submitted currency. A different currency never falls through by numerical comparison or an implicit exchange rate. Missing facts and unavailable routing refuse execution.

New requests use the published routing. Pending requests keep their routing snapshot, votes and original owner safety floors. Current owner floors also apply. Pending requests in mandatory cases also pick up stronger controls from the current publication. In optional cases, stricter rules on preparer approval, distinct people across steps and required approval reasons carry forward from every later publication, including after withdrawal or republication. An incompatible owner declaration refuses the round until recall and fresh submission. A change to the owner's revision needs a fresh, linked request and fresh decisions. Submitting it supersedes older waiting revisions and completes their wait runs without invoking the owner effect; recall refuses a request whose revision or company no longer matches the locked owner.

### Optional approval

An owner can let a company complete new work without a published rule by returning `true` from `ApprovalAdapter::optional_approval` for the case key. Only opt in when a person with submission rights may finish new work without a second decision.

1. Lock the owner record, authorise the action and check that this is new work. Resume an existing request by its saved ID. Never take the direct path for a pending request or repeat a completed effect.
2. Call `Engine::optional_approval_submission_policy_on(tx.sql(), scope, case, company)` on that transaction. It checks the live user account (including a job acting for that user, never a system principal) and company submission permission, and holds the shared lock through commit.
3. On `Some((id, policy))`, submit through `submit_approval_in` (which still requires a person, not a job). On `None`, finish through the owner's normal mutation, recording who finished from the sealed scope. Return an audited owner change. No approval or vote took place.
4. Propagate every error, including `NotFound`. Only an absent setting returns `None`. A broken or misdirected reference fails closed. The mandatory lookup still requires a published rule.

In **Approval rules**, select the company and approval type. Turn off **Require approval for new requests**, give a reason and choose **Turn off approval** to withdraw the published rule. While approval is off, open **Edit default rules** to adjust the draft if needed. Turn the switch on to review it, then give a reason and choose **Publish** to create a new version.

To withdraw through the case policy operation, send `company`, `reason`, `withdraw: true` and the current publication ID in `expected`. Omit `policy` for withdrawal and omit `withdraw` when publishing. The operation rechecks the management permission, company and version under the publication lock. Audit records the person and reason.

### Upgrading an existing approval

In the owner's cutover migration, select each distinct tenant and company that already uses approval from the owner's records. Call the following function in the same transaction, before the optional path can run.

```sql
SELECT base_workflow_install_approval_policy(
    tenant_id, company_id, 'reference.approval', 'companies.update',
    'Preserve independent review at upgrade', true
) FROM companies_with_prior_approval;
```

Supply the case key, its required decision permission and the upgrade reason. Pass `true` to require a decision reason or `false` to make it optional. Use this only for an equivalent one-step rule with an independent permission holder and no cover. The first version has a null publisher. If any version already exists for the company and case, the helper preserves the company's choice, including an earlier withdrawal. The owner retains its earlier evidence and must account for pending work in its migration.

### Submission and decisions

An owner calls `submit_approval_in` in its submission transaction with an idempotency key and optional previous request. The stored participant rows retain the complete historical account and Person sets; impersonators and agents remain attributable. Resubmission never reopens an old request or carries its decisions forward.

Every decision enters through `execute_action` or `execute_action_in`, using the contributed action and its capability. The typed continuation uses the same human-action idempotency namespace, then checks the subject, request, step, seat and routing versions. Intermediate decisions leave the aggregate work waiting. A valid rejection ends the whole request and requires a trimmed reason. The owner's reason limits distinguish characters from bytes.

The final vote and the owner's effect commit together with decisions, exceptions, run completion, audit and notification or queue intents. An owner failure leaves that vote unaccepted and preserves earlier committed steps. A retry of a committed action replays its result. Generic signals, worker completion, waivers and operator commands cannot supply approval proof.

Lock order is owner locks, live policy pointer, human-action idempotency, approval request, aggregate run/work, then decision requirements. Policy publication and withdrawal take the corresponding exclusive pointer lock. Cover changes use that same policy lock. The database boundary's `coordinate` continuation prevents commit after an owner error or cancellation, including a caught error after an earlier successful owner write.

**Approval history** counts events other than submission and routing. Open the shared [History fold](../ui/README.md#history) to see those events alongside decisions.

### Telling the requester

Workflow sends the initiating account one **Approved** or **Rejected** notice with a link to the owner record when the final decision commits. Intermediate votes, recall, supersession and replay send none. A closed account is skipped. If the owner already tells this requester in `apply_in`, return true from `ApprovalAdapter::already_notifies_requester` for that recipient only. Knowledge does this for the article author. If a requester can lose access to the record, return false from `ApprovalAdapter::may_tell_requester` and no notice carries its name to them.

- Keep `ApprovalSubject::label` suitable for the requester's notice and approver email. Keep the reason and private details on the authorised record.
- For the live bell and waiting list, supply a short masked `ApprovalAdapter::waiting_label` such as “Petrol” and a `todo_amount` with the currency and display precision. Workflow adds the requester's name and falls back to the subject label if no description is supplied. Never expose a private routing fact just because the policy uses it.
- When the owner records payment, call `Engine::notify_requester_paid_in(tx, scope, requester, label, url)` once in that transition. Read the recipient and local link from the locked record. This also works for a direct submission without an approval round.
- Return `bilibi_database::Error::refused` with a short action the person can take when the owner cannot apply a decision. The dialog shows that text and keeps the reason.

### Independence and cover

A decision's identity is its person's sealed scope, with any impersonator and represented Person. An agent connection is evidence about that person, never a second approver. System principals and queued jobs cannot vote. Distinct-seat checks include cover grantors, so one person cannot fill two seats through different accounts, impersonation or several cover arrangements.

Strict separation is the default. A case may explicitly permit an operator to allow preparer overlap. Each accepted overlapping decision records an exception tied to the immutable policy change and its reason. A current beneficiary never gains approval authority through that exception.

Cover has an inclusive start, exclusive end, scope, reason and revocation history. It is one hop only. A delegate needs its own business permission and company reach, and the grantor must remain eligible. Expiry and revocation affect future decisions; completed decisions retain who covered for whom.

On **Approval cover**, enter **From** and **Until** in the zone shown on those fields. The page takes that zone from the top-bar setting when the form first becomes available and keeps it while you stay on the page. In Local mode, the form appears once the browser reports its zone.

When no active approval type allows cover, the page shows no form, only an empty state saying cover is not available.

Recall is available only while waiting, to the initiating account when the owner permits it. An owner that verifies current ownership under lock can opt into `ApprovalAdapter::recall_by_person`. A replacement account must represent the sole initiating person recorded at submission. Impersonation and missing or ambiguous identities never qualify for this exception. It calls the owner's close handler in the same transaction. Correct a completed effect through the owner's reversal or cancellation operation.

### Deciding with 2FA

One entry decides. The dialog on `/workflow/approvals/{id}` takes the reason, the choice and, when the case asks for 2FA, the code in one form, and one submit sends them together. The decision is never held for later: each submit rechecks the versions, eligibility and `require` in the decision's own transaction.

- **Wrong or missing code:** nothing is recorded; the dialog stays open with the reason and the choice, and only the code is asked again.
- **Ask every time:** the code covers that one decision, so the next request asks again.
- **No 2FA yet:** **Set up 2FA** leaves the page and returns to the same dialog, with the reason still filled. The address carries only `decide`, `seat` and `version`, never the reason. It opens the dialog and decides nothing. A request that changed meanwhile opens no dialog and says so.
- **An authenticator and company sign-in:** the dialog takes the authenticator code and does not offer company sign-in, whose proof does not fit the six boxes.
- **Company sign-in only:** its proof does not fit the six boxes, so the dialog shows none and the submit goes to the 2FA prompt. The return opens the same dialog. The approval dialog opts in to keeping the reason and the typed phrase in the browser tab (`sessionStorage`) for the same person at the same address, used once. Signing out or switching tenant deletes it.

`cargo run -p bilibi-web --example approval-step-up-walkthrough` (run `seed` first) proves the server side of these on a disposable database: what each submit decides, when the dialog asks for a code or goes to the 2FA prompt, and what the address reopens. It runs no browser code.

### Approving a permanent deletion

**A person types "permanently delete <name>" in the approval dialog.** Privacy's erasure is the running case.

- **Where it is checked:** in the decision's own transaction, before the 2FA check, on every approving vote of every step. The page's own check is only a help. Rejecting and recalling ask for no phrase.
- **What matches:** letter case and spacing make no difference. A missing or different phrase is refused, spends no code, and keeps the reason and what was typed. A mistyped 2FA code keeps them too.
- **An AI connection cannot type it or approve,** at any permission level and through any door. Its plan, commit and review card are refused with the link to the approval page, and its To do list offers no step for it. It may still reject or recall.
- **After the approval** the page says what happened to the deletion, above the record: started, finished or stopped, as the owner's `deletion_progress` reads it each time the page opens.
- **The phrase is not kept.** It travels on the request's scope (`Scope::presenting_deletion_phrase`), never in the vote, so no record, receipt or log holds it.

`cargo run -p bilibi-web --example erasure-needs-person-walkthrough` (run `seed` first) proves it over `/mcp`, `/api/v1` and a review card on a disposable database.

### Waiting list and exceptions

**Waiting for me** (`/workflow/approvals`) is reached from See all in the bell's **To do** tab, not a sidebar menu item. Workflow supplies the bell through the [to-do source boundary](../notifications/README.md); read state never completes an approval. The bell counts up to 99 eligible requests and marks partial counts with `+`. Opening it shows the first five by deadline. The reader’s own submissions appear only where policy lets them decide. The proposed vote uses the same versioned input as the decision dialog. The subject label and [owner's amount](#telling-the-requester) appear in the decision dialog. The waiting list, bell and agent list load awaiting requests and prior votes in one query per nonempty page of owner-visible work candidates. Deadlines use the stage activation time from that same read. They evaluate candidates in order and apply owner visibility, capability, selector and independence checks before including a request. Filters and cursors stay in `ListState`. Returned counts describe eligible rows on the page; hidden candidates do not contribute a total. Capability removal hides the request on the next read and refuses an already-open decision. `approval_detail` and `approval_detail_on` return `Conflict` for a request that is no longer `awaiting`, so closed requests offer no decision controls. An approved or rejected request page still shows the owner's summary under **Current record** even when the decision changed the record's revision, unless a later request exists for another revision of the same subject. A replaced request says its revision was replaced, links to the replacing request, shows who rejected it and why at the top when it was rejected, and omits the **Current record** summary. `approval_history` and `approval_history_on` return a summary only while the revision matches. A request that does not exist shows a plain not-found message with a link back to the waiting list.

The shared read contracts are `base.workflow.approvals.list`, `.history`, `.delegations` and `.exceptions`. Their read permission admits the projection only, and the five approval pages require the same `workflow.approvals.view` (held by the `tenant_owner` and `staff` roles) in addition to the owner's checks. Decision and management writes use static per-case contracts; there is no permission to approve everything. The shared page opts into owner-contributed bindings through Agent API's page-family contract, without a host list or module endpoint.

**Approval exceptions** (`/workflow/approval-exceptions`) records permitted separation exceptions and owner-authorized control overrides. `record_control_exception_in` records evidence of an override the owner already authorized; it never fabricates a second person's prior approval. Reviews require the owner's live review permission and visibility, and independence from every preparer and deciding identity. The register skips a row whose owner can no longer prove its facts or visibility, while a review of that row still fails closed. A request's exception can be reviewed only after its round is terminal. One append-only review acknowledges inspection and performs no business effect.

Approval reasons and cover notes can contain personal data. Keep labels and notifications minimal. Future Privacy integration must include these stores and their free text under its retention, holds and audited erasure contracts; immutable evidence has no Workflow-specific erasure bypass.

### Reminders

The existing Workflow maintenance schedule sweeps saved UTC stage deadlines through Queue. Its durable execution lease and per-tenant keyset cursor bound recovery passes and keep unavailable owners from starving later requests. It can remind or reassign, and **never approves because time elapsed**. Notice receipts and notification intents share one transaction; retries do not repeat a saved notice. Escalation changes responsibility and routing versions while preserving the original activation time and history. A seat that has already decided leaving the routed set is not a reassignment. Maintenance resolves recipients only when a reminder or escalation is due and unrecorded; submission and voting still route immediate stage notices. Named-person routing retains the capability-holder walk, including live capability, independence and eligible-cover checks. An unchanged maintenance cursor produces no mutation or audit change after its initial creation.

Reminders work as installed: `base/workflow-maintenance` runs and the named principal `workflow-approval-maintenance` holds `workflow.approvals.maintain` in each tenant until someone switches either off. Missing owners, routing or grants defer that request while later rows remain reachable. Review maintenance logs when work is late.

### Email approval notifications

Assigned approvers can also be notified by email through `base/mail` when a stage activates, approval responsibility changes, or a maintenance reminder or escalation fires.

- **Configuration and preferences:** `workflow.approvals.email_notifications` (`EMAIL_NOTIFICATIONS`, boolean, default `false`, scopes `Global`, `Tenant`, `User`) controls whether approval emails are sent. Platform operators can set the global default or their own tenant default on **System Settings**, tenant administrators can manage the workspace default through the delegated [tenant setting operations](../settings_editor/README.md#tenant-agent-operations) (`TENANT_ADMIN`), and each signed-in approver can override it for their own account (`default`, `on`, `off`) on **Waiting for me** (`/workflow/approvals`) or through the AI Connect operations `base.workflow.approvals.email_preference.read` and `base.workflow.approvals.email_preference.set` (requiring `workflow.approvals.view`; system principals are refused, and impersonators and jobs cannot change preferences). An approver who set nothing here and gets every notification by email ([My settings → Notifications](../../core/user/README.md#notification-channels)) is emailed whatever the workspace default is.
- **Wording and delivery:** Email wording uses the editable `base/templates` template `base.workflow.approval_requested` (`EMAIL_TEMPLATE`, staff audience, company and recipient locale resolved). Each notice carries its email (`Notice::email`, [Base Notifications](../notifications/README.md#channels)): it is queued in the approval transaction, retried for about an hour, and written when the job runs, only while the approver can sign in, still wants it and the request still waits for them. Sending releases the database connection before talking to the mail transport (ADR 38), respects tenant `mail.sender_name` and `MAIL_HOST` / development mailbox settings, and never rolls back committed workflow state on failure.
- **Direct link and preserved guards:** Every email links directly to `{APP_ORIGIN}/workflow/approvals/{id}` (no unauthenticated one-click decision token). Clicking the link while signed out redirects to `/login` and returns straight to `/workflow/approvals/{id}` after sign-in. Decisions on `/workflow/approvals/{id}` go through the owner's static approval contract, preserving authenticated approver identity, step-up 2FA when configured, self-approval refusal, single-step-per-person enforcement, required rejection reasons, and the full audit trail.

### Reference proof

After `init` on a fresh disposable database, run `cargo run -p bilibi-workflow --example owner -- proof-optional 4` once before `approval-init`. It checks that a job sees the same rule as the person who started it and can finish new work after withdrawal. It verifies that jobs cannot submit through a rule, recall a request or vote. The walkthrough also checks submission permission, system principals, removed accounts, a dangling reference and a mandatory case.

Use the disposable setup described above, then initialize and submit the approval reference:

```sh
cargo run -p bilibi-workflow --example owner -- approval-init 4
cargo run -p bilibi-workflow --example owner -- approval-submit 1 1
cargo run -p bilibi-workflow --example owner -- approval-inbox 4
cargo run -p bilibi-workflow --example owner -- proof-email 4
```

`proof-bell` checks the requester name, owner description, currency totals, approval notice and payment rollback. `proof-email` (run with `MAIL_HOST` unset, as `scripts/run-walkthroughs.sh` does for `workflow-owner`) verifies default-off suppression, tenant opt-in delivery with `mail.sender_name` and the `{APP_ORIGIN}/workflow/approvals/{id}` link in both plain text and HTML, per-account opt-out and impersonation refusal via the agent/page contracts, and preserved approval guards (self-approval refusal, blank rejection reason refusal, and audited rejection). Replaying a rejection leaves one notice for the requester.

To check revision fencing, submit a request, change its reference fact `revision` in the disposable database, then attempt `approval-recall` with the old request ID and version. It must return `Conflict` without changing the owner. Submit the new revision with a fresh idempotency suffix and the old request ID as `prior`; the old request must be `superseded` with a completed run, and the new request must be `awaiting`.

The reference adds no real owner. Its facts and failure controls live in `workflow_reference_approval_facts`; use them only in the disposable database. Run `apps/web/examples/w7-workflow-reference.rs` at a private `BIND_ADDR` and matching `APP_ORIGIN` to exercise the shared pages in a browser — including starting signed out, following the exact `/workflow/approvals/{id}` link from the development mailbox, signing in to land directly on the request, changing the email preference on `/workflow/approvals`, and deciding the request.

### Upgrade notes for agents

`ApprovalAdapter` gains `approval_page_sections`, which defaults to none. Existing owners need no change. A module that returns a table supplies `ApprovalPageSection::Table(ApprovalTable { .. })`; every value must already be permitted for the viewer.

A job acting for a named user can now read the company’s submission rule with `optional_approval_submission_policy_on` or `approval_submission_policy_on`. No caller changes are required. Keep the owner’s submission checks and finish directly only when the optional lookup returns `None`. A published rule still requires a person to submit. Jobs cannot approve, reject or recall a request.

Workflow's implementation modules are private. Move type imports under `definitions`, `engine`, `pending`, `process` and `runs` to their existing `bilibi_workflow` crate-root exports. Import the remaining public types directly: `outbox::{Listener, TransitionListener, TransitionEvent, DeliveryOutcome, DeliverySummary}` moves to the crate root, `history::Fact` becomes `HistoryFact`, and `history::Page` becomes `HistoryPage`. Existing root imports remain unchanged. `OwnedSubject`, `DependencyDefinition` and `MaintenanceSummary` are root public types. Use `SERVICE` for the Engine service ID. No existing business owner is converted to shared approval by this change.

Use `ApprovalPolicyChange` for a reviewed publication and `ApprovalCover` for a temporary arrangement. The reference CLI also supports `approval-policy`, `approval-recall`, `approval-history`, `approval-exception` and `approval-review`; its actor argument accepts `4/agent/CONNECTION`, `4/impersonator/1` or `4/job` for disposable identity checks. The protected reference case demonstrates required reasons, independent people across steps, no cover and 2FA.

Owners whose business contracts already hold a transaction use `approval_detail_on` for live eligibility and version fences, and `approval_history_on` for an authorized read before recall. Before a new subject exists, `approval_submission_policy_on` reads and locks the published policy under the owner’s submission permission so a reviewed submission includes its rule version. These methods borrow the existing `Transaction`; they make the same checks as reads on the caller's unit of work.

Exception lists use the owner's read authorization. The separate review permission and independence checks determine whether a row can be reviewed; reading a row never grants that action.

`DeliveryOutcome` adds `Failed`, and `DeliverySummary` adds `failed`; exhaustive matches and struct literals must include them.
