# ADR 46: An unmatched event subscription outside the subscriber's dependencies is switched off, not refused

**Document Type:** Architecture Decision Record
**Status:** Accepted
**Agents:** pi/subq-savant-1.4 (author)
**Scope:** Boot checks for event subscriptions between modules in different shipping units (`apps/base/events/src/catalog.rs`), the Events page and replay
**Last Updated:** 2026-12-17

## Context

**One part of the system must not break strictly on something in another part it does not depend on.** Domains and Extensions never depend on each other: an event is how one reacts to another without naming it, and each ships from its own repository on its own release. A publisher declares an event type and a version; a subscriber lists the event name and the versions it reads. Either end can be upgraded first, and an installation mounts whichever releases it chose.

The Platform is different. Base and Core ship together in the Platform and depend on each other's releases, so a mismatch between them is a real incompatibility of one release. A Domain or Extension is built against a Platform release and declares which versions it needs (`docs/versions.md`), so it depends on that release too.

Today boot refuses the whole server when a mounted publisher does not declare an event a subscriber lists, or records a version the subscriber does not read, in every one of those cases. Between two Domains that have no release relationship, one routine upgrade then stops every application that mounts both, for a link that can safely wait. The event is still recorded; only its delivery is in question.

## Decision

**Boot never refuses for a subscription that does not match when the subscriber does not depend on the publisher's release. That subscription is switched off and the server starts.**

- **The boundary is a release dependency, not a container.** Base and Core are separate containers but one shipping unit, so a subscription among them stays strict. A Domain or Extension depends on the Platform it is built against, so its subscriptions to Base and Core events stay strict as well. The relaxation covers the parts that ship separately and do not depend on each other: a Domain or Extension towards another Domain or Extension, and Base or Core towards a Domain or Extension, which the Platform does not depend on.
- **Switched off** means it gets no new deliveries and runs nothing, it does not stop boot, and it stays listed and replayable. It is not removed from the routing table: a replay to a subscriber the table does not hold is refused with `NotFound`, and retention stops keeping the events it reads.
- **No "optional" marker.** Every subscription outside those dependencies is treated alike, expected skew or not.
- **The Events page names each switched-off subscription and why:** the mounted publisher does not declare the event it lists, or it records a version the subscription does not read.
- **Once both ends are current, a replay hands over what was missed.** Checked against `apps/base/events`: it holds when the subscriber reads the event's version, since the gap and the replay batch match events by name and delivery accepts by name and version. It does not hold for a version mismatch as the code stands: the gap and the replay match by name only, while delivery refuses an unlisted version with `unsupported_event_version`. A replay before the subscriber reads the new version creates deliveries that stay pending and failing, so the events are not handed over; the replay after it reads that version delivers them.

## Rejected alternatives

- **Keep the strict check.** It makes one part break strictly on another part it does not depend on: a Domain upgrade becomes a lockstep release across every repository, and an installation that mounts both sides does not boot until all of them ship together.
- **An "optional" marker on the subscription or the event.** Each author would have to predict which link may skew; a forgotten marker brings the refusal back, and marking everything makes it meaningless. It also says nothing about what happens when the marked link does not match, so every declaration restates the policy.
- **Merge-order discipline (upgrade the publisher first).** Boot would depend on the order repositories merge and installations upgrade, and an installation mounts whichever releases it chooses; nothing enforces the order.
- **A release-time check of subscriptions against declarations across the official Domains.** YAGNI and counter-productive: it would make one part break strictly on something in another part it does not depend on, only earlier and outside the running system. A misspelled or renamed event is better fixed where it is seen.

## Consequences

- A switched-off link can stay off unnoticed, for example after a misspelled event name; the Events page's reason is what shows it, with no admin notification or alert.
- A renamed event never enters the subscriber's gap, since the gap matches by name: a replay fills the history under the names it lists but cannot restore that link.
- The switched-off subscription keeps its history from retention while it stays in the routing table; removed, the events a later replay needs would be deleted after the keep time.
- A version mismatch surfaces as a failing delivery (`unsupported_event_version`) if a replay creates deliveries the subscriber cannot read, instead of stopping boot.
- Boot no longer catches a misspelled event name between parts that do not depend on each other, which is the price of never breaking on another part.
- The Events page needs a switched-off state with its reason, not only today's statuses derived from deliveries; otherwise a replayed subscription reads "Up to date" while it is off.

## Revisit when

- The gap and the replay narrow to the versions a subscriber reads, which removes the version-mismatch caveat.
