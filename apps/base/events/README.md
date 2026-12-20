# bilibi-events

**Use it for:** reacting, later and in your own transaction, to something another Domain or Extension did.

**Not for:** asking another module a question now (use `base/ports`), or calling or reading another Domain directly.

Events (`base/events`) let a module react to something that happened in another Domain or Extension, without either module knowing the other exists.

## What is an event?

An event is a fact a module records about its own work. Any module can publish one, whether it lives in a Domain, in Core or in an Extension. (Domain-Driven Design calls this a *domain event*, where "domain" means the business, not Bilibi's Domain layer.) Two examples: "goods were received" and "an order was sent". Other modules can react to that fact later, in their own transaction.

Here is the whole idea in one example. Supply Chain receives goods, and Finance Payables wants to know so it can match the receipt against a bill:

1. Supply Chain saves the goods receipt, and in the same transaction it records `supply_chain/receiving.goods_received`.
2. Finance Payables has said it reads that event. Supply Chain doesn't know or care.
3. After Supply Chain commits, a background job hands the event to Finance Payables.
4. Finance Payables saves its own copy of what it needs for matching.

Notice what is **not** there:

- Neither crate depends on the other.
- Neither module descriptor names the other.
- Neither reads the other's tables.

Each Domain composes and boots on its own. That is the point of events: Domains and Extensions stay apart, yet they can still work together.

You may already have questions: what if Finance isn't mounted, what if it fails, what if the same receipt arrives twice? Don't worry, we cover each of these below.

## Events or ports: which to choose?

Bilibi has two ways for one Domain or Extension to use another without depending on it. Events are one; ports (`apps/base/ports/README.md`) are the other.

**Use an event when the reaction can happen later.** The publisher records the fact and moves on. It never waits for subscribers, and a subscriber can't refuse it. A subscriber that is unmounted, failing or brand new doesn't hold the publisher back. Typical reactions are copying a receipt, opening a payable or starting a workflow.

**Use a port when you need an answer now.** The caller asks inside its own transaction and gets a reply straight away. The module behind the port may be unmounted, so the caller handles `Unavailable`. A typical case is Payables reading a purchase order line to show a three-way match.

| | Event | Port |
| --- | --- | --- |
| Timing | After the publisher commits | Now, inside the caller's transaction |
| Can the other side refuse? | No | Yes |
| Other side unmounted | Publisher carries on | Caller gets `Unavailable` |

> [!WARNING]
> Never link Domains or Extensions any other way: no Cargo dependency, no descriptor edge, no SQL on another one's tables. Inside one Domain or Extension (or within Base, or within Core), call the neighbouring module directly. Boot refuses a subscriber to events from its own Domain or Extension.

## Publishing an event

A module that records an event is called the **publisher**. Publishing takes two steps: declare the event type once, then record each event as it happens.

### Declaring the event type

The publisher depends on `base/events` and declares each event type in its own namespace. The name has the form `<module ID>.<snake_case name>`:

```rust
inventory::submit! { Contribution::new(EVENTS, "supply_chain/receiving.goods_received", provenance!(), &EventType { version: 1 }) }
```

### Recording an event

Record the event in the same `MutationTransaction` as the write it describes:

```rust
let events = services.get::<Events>(bilibi_events::SERVICE)?;
events.record(&mut tx, NewEvent {
    name: "supply_chain/receiving.goods_received",
    subject: &format!("goods_receipt:{id}"),
    key: &format!("received:{receipt_number}"),
    payload: json!({"receipt": receipt_number, "supplier": supplier, "quantity": quantity}),
}).await?;
tx.commit().await?;
```

Notice that nothing is sent here. The call writes rows in your transaction, and they commit or roll back with your own writes:

- the event;
- one pending delivery for each mounted subscriber;
- an audit row (without the payload);
- the job that will deliver it.

If `record` refuses, your whole transaction fails.

> [!NOTE]
> Events are never broadcast in memory, and `after_commit` is not a way to deliver them. The stored rows are the source of truth, so a crash between commit and delivery loses nothing.

### The four parts of an event

Each event carries a subject, a key, a version and a payload. Here is what each one is for.

**Subject** is the record the event is about, such as `goods_receipt:42`. We deliver one subject's events in the order they were recorded. So record them while you hold the owner's lock on that record.

**Key** is your idempotency key for the event. It is unique per publisher and tenant:

- Recording the same event again answers `Recorded::Existing` and writes nothing.
- A different event under a key you already used is a `Conflict`.
- Subscribers receive the key and can use it as their own.

**Version** (`EventType::version`) is the version of the payload you record now. Raise it when the payload changes in a way older readers can't handle. Keep the older versions documented while any subscriber still reads them.

**Payload** carries references and the facts subscribers need, and never secrets. It follows the queue's JSON limits:

- the root is an object;
- it nests at most 8 levels deep;
- it is at most 64 KiB encoded.

> [!TIP]
> Document every event name, version and payload in your module's README. That documented shape is the whole contract: subscribers rely on nothing else.

## Subscribing to an event

A module that reacts to an event is called a **subscriber**. It depends on `base/events`, never on the publisher.

### Declaring what you read

Contribute a subscriber under a key in your own namespace. List every event name you read and the versions you understand:

```rust
inventory::submit! { Contribution::new(SUBSCRIBERS, "finance/payables.goods_receipts", provenance!(), &Subscriber {
    events: &[On { event: "supply_chain/receiving.goods_received", versions: &[1] }],
    handler: &GoodsReceipts,
}) }
```

### Handling an event

We call your `Subscribe::handle` with three things:

- the delivery transaction;
- the `domain-events` system scope for the event's tenant;
- the `Event`.

Write only in that transaction, and return every `Change`. Your effects, the record that the delivery is done, and their audit all commit together.

To refuse an event, return an error. Your effects roll back, and we try the delivery again later.

You might be wondering why the handler doesn't get the publisher's user. **An event is a fact, not authority**, so the publisher's actor isn't carried across.

> [!WARNING]
> A handler must never open or commit another transaction, and must never do network or file IO. If you need either, put the work in your own outbox and key it by `Event::key`.

### Reading events another catalog names

A Base subscriber that reacts to whatever owners offer it (Base Watchers' `base/watchers.triggers`) lists no events itself: its handler's `Subscribe::reads(catalog)` returns `Some` of the `On`s its own catalog holds (each owner's `Trigger`). They join `Subscriber::events` at boot and pass the same checks below. While its catalog names nothing (no owner mounted), it reads nothing and gets no deliveries.

### Handing work to your own worker

A handler that must do more than write its copy (run as its own principal, take its own transaction) returns a `Handoff` from `Subscribe::handoff(event, changes)`: a worker of the subscriber's own module, a principal and arguments. Events enqueues it in the delivery transaction (`Queue::enqueue_system_within`), so the job commits with the receipt or not at all, and runs after that commit under the principal's own grants. A worker or principal another module owns is refused.

### The cause of an event

`Event::cause` says what a Platform edge named as the cause of the transaction that recorded the event, or `None` for an ordinary write. Base Watchers names its run (`Events::cause(tx, "base/watchers.run:42")`) before an action's commit, so the next run knows its chain; the cause lasts until that transaction ends (column `cause`, migration `base-events-005-cause`). It is evidence, never authority.

### What boot checks

Boot refuses to start when:

- a subscriber or event type has a key outside the contributing module;
- an event name isn't `<name>/<module>.<snake_case name>` (`<name>` is the publisher's Domain or Extension, or `base` or `core`);
- a module subscribes to an event from its own Domain or Extension;
- a subscriber lists no event and reads none through its catalog (`Subscribe::reads` answers `None`);
- a contributor doesn't depend on `base/events`;
- a subscriber reads from a mounted publisher that doesn't declare that event, or doesn't record a version the subscriber reads, when the two are in one release or the subscriber depends on the publisher's release: within Base and Core, and from a Domain or Extension to Base or Core.

Between parts that ship separately and do not depend on each other - a Domain or Extension towards another Domain or Extension, and Base or Core towards either - that mismatch does not stop boot: the subscription is **switched off** ([ADR 46](../../../docs/architecture/decisions/46-unmatched-subscriptions-outside-dependencies-are-switched-off.md)). It stays in the routing table, so it is still listed, and it can be replayed once it is switched back on. Meanwhile it gets no new deliveries and runs nothing, and the Events page names each event it cannot be served and why (the mounted publisher does not declare it, or records a version it does not read). The switch-off is per subscriber: when one event it reads cannot be served, the whole subscriber is switched off, so its handler never runs with part of what it reads. Once both ends are current, a replay hands over what was missed. There is no "optional" marker: every subscription outside those dependencies is treated alike.

An unmounted publisher is not an error. Its subscribers simply receive nothing.

## How delivery works

Now that you've seen both sides, let's follow an event after the publisher commits.

Each recorded event that has subscribers enqueues one `base/events-delivery` job on `base/queue`. The job runs as the `domain-events` system principal. For each mounted subscriber still pending on the event, the job delivers that subscriber's pending events for the same subject, oldest first, up to this one. Each event gets its own transaction:

1. lock the delivery row;
2. run your handler;
3. mark the delivery done;
4. write the audit.

### What you can rely on

**At least once.** If your handler refuses, panics or loses its lease, its effects roll back. The delivery records a short failure code, such as `subscriber_conflict` or `unsupported_event_version`, and the job retries.

**In order, per subject.** A later event for the same subject waits behind a refused one. Other subscribers and other subjects carry on.

**Never twice.** Once delivered, an event is never handed to that subscriber again. Overlapping jobs take turns on the row lock, and a replay skips delivered rows.

Retries follow the queue's backoff: `min(3600, 2^attempt)` seconds between tries, up to 100 attempts.

### Why an event might not arrive

There are two common reasons. Both leave the event safely recorded, and both are fixed the same way, with a replay.

**The tenant explicitly paused delivery.** `domain-events` holds `events.delivery.deliver` in every live tenant as installed ([ADR 47](../../../docs/architecture/decisions/47-an-installed-module-works.md)), so cross-domain event delivery between mounted Domains works without an opt-in step. A tenant administrator may pause or restore event delivery on Administration → Security → Access → **Automation access** (`/authz/automation`), or through `base.authz_agent.automation_consent.set` (which writes an explicit deny `Grants::set_system(..., Some(false))` to pause). While paused, delivery jobs are cancelled with `actor_refused`, and Queue's `EndingBinding` (`events-monitor`, capability `events.delivery.fail`) records `actor_refused` and `failed_at` on the waiting deliveries so `/system/events` and the agent operations surface them clearly instead of leaving them silently pending at 0 attempts. Once access is restored, a replay delivers the waiting events.

**Held pre-upgrade deliveries.** Migration `base-events-007-default-delivery-upgrade` preserves any tenant whose latest audited `authz.system_principal` change for `domain-events` / `events.delivery.deliver` was a withdrawal by writing an explicit deny (`is_allowed = false`), and stamps `held_at` on pre-upgrade pending deliveries for tenants that did not hold an explicit allow grant at upgrade time. Delivery skips held rows so new events on the same subject flow normally; an operator or agent releases and delivers held rows explicitly through a replay.

**The subscriber wasn't mounted.** We create deliveries only for the subscribers mounted when an event is recorded. So an event recorded while a subscriber was unmounted, or before it was ever mounted, has no delivery for it. The pending rows of an unmounted subscriber wait without holding the job up.

> [!NOTE]
> Nothing is replayed automatically. The gap shows on the Events page, and an operator or agent closes it with a replay, described next.

## Closing a gap with a replay

A **gap** is the set of events a subscriber reads but has no delivery for. It usually appears after a subscriber is remounted. A **replay** closes it in two ways:

- it creates a delivery for each missed event;
- it puts the subscriber's pending deliveries back on the queue.

Delivery then runs as usual.

We compute the gap when the page or an operation asks for it, so a remount shows its gap at once. Boot writes nothing.

### Choosing where to start

Start from an event with `ReplayFrom::Event(id)`, or from a time with `ReplayFrom::Time(instant)`. A time starts at the first event recorded at or after it. Starting earlier than you need is safe, as the next part explains.

### Why replaying is safe

A replay creates a delivery only where the subscriber has none (`ON CONFLICT DO NOTHING`). It never hands over a delivered event again. It creates none for an event a personal-data erasure changed (`erased_at`, ADR 05): that payload no longer holds the facts the subscriber reads, so the replay counts it as `erased` instead, and it is not part of a gap. An erasure waits for every pending delivery of an event first, so no subscriber that was due an event receives it erased. A replay with nothing to create or requeue writes nothing, not even audit, and asks for no step-up.

### Limits and records

- **Batches.** One replay looks at no more than `limit` events (1 to 1,000). `next` tells you where the following batch starts.
- **Audit.** Each replay writes one `base/events.replay` change, attributed to the operator. It names the subscriber, the first and last event, the deliveries created and the deliveries pending. Each delivery then audits as `domain-events`.
- **Step-up.** The `base.events.replay` step-up is off by default, because a replay only hands over recorded facts, and never twice. A tenant can turn it on at Administration › Security › Access › Step-up 2FA.
- **Mounted subscribers only.** A replay to an unmounted subscriber is refused with `NotFound`, and one to a switched-off subscriber is refused with `InvalidInput` until both ends are upgraded: it stays in the routing table for the replay after that. Its pending rows wait for the remount or the replay.

### Replaying from code

The `Events` facade offers four calls:

| Call | Answers | Needs |
| --- | --- | --- |
| `delivery_allowed(client, scope)` | Whether `domain-events` is currently allowed in this tenant | `admin.events.view` |
| `subscriber_states(client, scope)` | Each subscriber's state (see the list below) | `admin.events.view` |
| `deliveries(client, scope, from_event, pending_only, limit)` | The tenant's deliveries (1 to 500 rows), with attempts and the last failure code | `admin.events.view` |
| `replay_review(client, scope, subscriber, from, limit)` | What a replay would do, writing nothing | `admin.events.replay` |
| `replay(scope, subscriber, from, limit)` / `replay_in(tx, …)` | The replay, in its own transaction or the caller's | `admin.events.replay`, step-up `base.events.replay` |

For each subscriber, `subscriber_states` reports:

- whether it is mounted, and the events it reads;
- its last delivered event;
- its pending, held and failing deliveries, and the bounded failure code of the earliest failing delivery (`last_error`, such as `actor_refused` or `subscriber_conflict`);
- its missed events (those with no delivery at all);
- `gap_from`, where the gap starts.

`subscriber_states` takes a `&mut tokio_postgres::Client` and reads in a transaction of its own. It never reads the tenant's whole event history without a bound:

- **Pending and failing** come from the pending rows only (the partial index `base_events_pending`). So a subscriber that is not mounted is listed only while it has pending deliveries.
- **Last delivered** is one newest-first read per subscriber (index `base_events_delivered`, migration 003).
- **Missed** is counted from the subscriber's watermark on (see below), 2,000 events a statement, until the newest event. The count stops early at `MISSED_CAP` (10,000) missed events or at the time limit; `missed_more` is then true: there are at least that many. The first missed event is always found, because it is the first event after the watermark.
- **Time limit.** Each statement may run five seconds. A last-delivered read that runs longer is left out instead of failing the page: `last_delivered` is `None`. After ten seconds of these reads, the remaining last-delivered reads are left out and the missed counts stop early.

### The watermark

**Each subscriber has a watermark in each tenant: it has a delivery for every event it reads up to that event.** The delivery may be done or still pending; an erased event counts too, since a replay never hands it over.

- Each delivery moves the watermark forward, in the same transaction as its receipt.
- The watermark stops before the first missed event. So it is not the last delivered event: a newer delivery never hides an older gap.
- A replay creates the missing deliveries, and the next delivery carries the watermark past them.

The missed count starts at the watermark, so it never reads the events before it. The rows are in `base_events_watermarks` (migration 004).

### Replaying from the page

Open **Administration › System › Events** (`/system/events`, which needs `admin.events.view`). When event delivery is paused for the organisation, a warning banner at the top explains why events are waiting and links to **Automation access** for administrators who can restore it. Each subscriber gets one row:

- its status: Up to date, Gap, Held (when only pre-upgrade deliveries held for review remain), Failing, Paused, Blocked (when paused with waiting deliveries or refused with `actor_refused`), Switched off (when a mounted publisher does not offer an event it reads as it reads it; the row names each event and why), Not mounted, or Not checked when the missed count stopped early before it found anything;
- the events it reads;
- its last delivered event, and when it was delivered;
- its pending deliveries, how many are failing or blocked, and the earliest failure code;
- its missed events, and which event they start from ("or more" when the count stopped early).

A row with a gap shows a Replay button, for people with `admin.events.replay`. It asks for confirmation through `ConfirmDialog`. It then calls the `base.events.replay` contract from `gap_from` (`PageContracts::submit`, ADR 01). The owner rechecks the capability and the step-up policy. If a step-up is needed, the browser goes to the check and comes back.

### Replaying from an agent

| Key | Kind | Capability |
| --- | --- | --- |
| `base.events.subscriber.list` | Read | `admin.events.view` |
| `base.events.delivery.list` | Read (`from_event`, `pending_only`, `limit`) | `admin.events.view` |
| `base.events.replay` | Reviewed write (`subscriber`, exactly one of `from_event` or `from_time`, `limit`) | `admin.events.replay`, step-up `base.events.replay` |

The guide `base.events` walks an agent through finding a gap and closing it.

## Retention

**A daily job deletes an event, with its deliveries, once it is older than the tenant's keep time and nothing is owed for it.**

The keep time is the setting `events.retention_days`: 90 days by default, from 7 to 3,650. A tenant's own value wins over the global one. Change it on the System Settings page (`/system/settings`), group Events, under Global or This tenant (the field needs `admin.events.replay`).

An event older than the keep time is deleted when both of these are true:

- none of its deliveries is pending or failing, for any subscriber, mounted or not;
- every mounted subscriber that reads its name has a delivery for it.

So nothing a subscriber is still owed is lost. Here is what that means case by case:

| Event older than the keep time | What happens |
| --- | --- |
| Delivered to every mounted subscriber that reads it | Deleted |
| No mounted subscriber reads its name | Deleted |
| A delivery is pending or failing | Kept until it is delivered |
| A mounted subscriber missed it (no delivery at all) | Kept until a replay delivers it |
| Erased by a personal-data request | Deleted: a replay never hands it over |
| Named by a legal hold | Kept while the hold lasts |

> [!WARNING]
> A subscriber mounted later can replay only the events still kept. An event deleted before the subscriber was mounted is gone for it. Mount a new subscriber and replay within the keep time if it needs the history.

How the job runs:

- **Schedule.** The definition `base/events-retention` runs daily at 03:47 UTC. It deletes for good, so it waits until a person enables it or saves the keep time ([Schedule](../schedule/README.md#installed-jobs-run)). A tenant is pruned once the job is enabled or a keep time is saved for it or the installation.
- **Batches.** It visits each active tenant and reads its old events oldest first, 500 at a time (index `base_events_recorded`, migration 004). A kept event is passed, not read again in the same run.
- **Safe beside a replay.** Each batch locks its events and tests them again before deleting, so a replay running at the same moment never loses a delivery.
- **Audit.** Each batch writes one `base/events.retention` change as the `scheduler` principal, with the number deleted, the first and last event, and the keep time.
- **From code.** The job calls `Events::prune(client, now)`, which answers how many events it deleted. A second call finds nothing.

## Personal data

**A publisher may declare where an event type's payload names the person and which fields are personal; any other match is only a candidate for the operator to confirm.** Store `base/events.payloads` under [`base/personal_data`](../personal_data/README.md), [ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md).

```rust,ignore
inventory::submit! { Contribution::new(PERSONAL_EVENTS, "supply_chain/receiving.goods_received", provenance!(),
    &PersonalEvent { person: Some("/received_by_person"), fields: &["/received_by_name"] }) }
```

- Linked by the person pointer: found, exported and erased field by field (`[erased]`).
- Found only by an email, or a phone's digits however formatted: listed as a candidate; erased only when confirmed. A confirmed event of an undeclared type has its whole payload replaced.
- Either way an event is erased only once every subscriber has it: the erasure locks its pending deliveries (waiting for one in flight) and, while any remains, the store is retried. An erased event is stamped `erased_at`, and a replay creates no delivery for it.
- Subscribers keep their own copies and answer for them through their own stores.

## Tables

This module owns `base_events`, `base_events_deliveries` and `base_events_watermarks`.

## Seeing it work

The example `apps/web/examples/events-reference.rs` runs everything above on a fresh disposable database, migrated and seeded first (`bilibi-web migrate`, then `BILIBI_ENV=development bilibi-web seed-production`, which stores the Dev instance role; its grant steps otherwise fail with `StepUpRequired { reason: "not_enrolled" }`). Its header lists four compositions to run in order. It uses two reference Domains: the publisher `fixtures/containers/event_publisher` and the subscriber `fixtures/containers/event_subscriber`. They are never mounted in the Platform and never name each other.

Here is what you'll see:

- **Nothing mounted:** the publisher's command is unknown.
- **Publisher alone:** an event is recorded, with no deliveries.
- **Both mounted:** the subscriber is new, so the earlier event isn't delivered to it.
- **An unknown supplier:** a receipt from a supplier the subscriber hasn't onboarded is refused and retried, and the return of that receipt waits behind it. Once the supplier exists, both are delivered in order.
- **The same receipt twice:** one event is recorded.
- **Replay:** a replay from the first event delivers the earlier receipt, and a second replay finds nothing pending.
- **Subscriber alone:** it boots, and nothing new is recorded.

Every composition also shows boot refusing a subscriber in the same Domain as the publisher and a malformed event name.

The remount case also runs on the real Domains:

1. Mount `bilibi-dom-supply-chain` and `bilibi-dom-finance`.
2. Send an order while Finance is unmounted.
3. Remount Finance. The Events page shows `finance/payables.purchase_orders` with a gap.
4. Replay it. A bill naming that order line is now accepted and posts.

Retention and the watermark have their own example, `apps/web/examples/events-retention.rs`. It mounts no Domain: it contributes a reference event type and subscriber of its own. You'll see an event deleted one second past the keep time and one kept one second inside it, a failing delivery and a missed event kept well past the keep time, a second run that deletes nothing, the tenant's own keep time used, and the missed count read from the watermark before and after a replay.

## Where to go next

- **Asking another Domain for an answer now:** see ports in `apps/base/ports/README.md`.
- **Writes, transactions and `Change`:** see `apps/base/database/README.md` and `apps/base/audit/README.md`.
- **Jobs, leases and backoff:** see `apps/base/queue/README.md`.
- **Page contracts and step-up:** see `docs/architecture/decisions/01-agent-first-operations.md`.
