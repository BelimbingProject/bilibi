# ADR 24: Shared activities in Core, private by default, reminded in the same module

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** claude-code/opus-5.5-high (author)
**Scope:** Tasks, calls, meetings, notes, guests, invitations and reminders in `apps/core/activity`; customer workflows stay in CX
**Last Updated:** 2026-12-29 (full diary details without join links)

## Context

**An invoice collector and a purchasing officer both need "call this person by Friday".** Finance, People, Supply Chain, Commerce and Factory all plan and log follow-ups about their own records. The activity record was built in CX (`cx/activities`), so any other Domain would need CX installed, a forbidden Domain-to-Domain edge, or a second activity table.

The CX version had two problems for shared use. Everyone in the filing company could read every activity, so a private HR note about an employee was visible company-wide. And it called `cx/timeline` directly in every write, so it could not move to Core as it was.

## Decision

**Use `apps/core/activity`, owner `core/activity`, Rust crate `bilibi-activity`, menu label "Activities" under Core.** The singular noun matches `company`, `person`, `document` and `product`.

### Core facts

| Fact | Why every installation needs it |
| --- | --- |
| Task, call, meeting or note, with subject, status, times, priority, direction and outcome | Plan or log a follow-up in the same shape everywhere |
| One related record through `base/records` | Find the follow-up from the invoice, order or person it is about |
| Assignee and guests (accounts, people, addresses) | Say who does it and who takes part |
| Shared flag | Let readers of the related record see it, by choice |
| Reminder state | Tell the assignee when it is due |

Core supplies one list, one record page, panels on the company and person pages, a generic panel any record page can place, and one set of operations. Meetings, guests' answers and invitations use the same record (see "Meetings and invitations" below), and so do repeating series and the calendar (see "Repeating series and the calendar").

### Private by default

The module's [visibility contract](../../../apps/core/activity/README.md#who-sees-an-activity) governs activity records across all entry points.

### Diary sharing

Knowing when a conflicting meeting ends and what it is about helps colleagues coordinate without a second conversation. Each person chooses `busy` (busy or free), `title` (title and time, default) or `details` (full details: also location, meeting type, call direction and a bounded description), and the narrowest choice among all participants applies. Join links, internal notes, related records and guest identities never cross the diary boundary, and any title or detail field containing an explicit-scheme link or recognised meeting credential is masked or omitted. Each visible activity is projected once and per-account entries are bounded so broad checks stay small without losing busy time. See the [diary availability contract](../../../apps/core/activity/README.md#diary-availability) for the default, the personal choice and the audience.

Calendar and the availability query use the same registered default. Impersonation follows the platform rule. The operator acts as the person whose grants they cover, including that person’s workplace eligibility for diary reads.

Guessing which bare addresses are links hides ordinary filenames and makes disclosure depend on the meeting provider.

### Reminders in the same module

**The scheduled job lives with the record.** `core/activity` contributes an each-tenant schedule (ADR 17) that marks due activities reminded and sends the assignee a bell notification (`base/notifications`) at each reminder offset; email (`base/mail`) is an extra, off until switched on. The bell's To do lists an open task, call or meeting for its assignee as soon as it exists, through a To do source (`base/notifications`); it does not wait for that job. The To do row opens the related record. Base gained one small call, `NotificationBoundary::todos_changed_for`, to wake other people's bells after commit.

### Core never calls CX

Core records `core/activity.happened` (`base/events`) when a shared activity has happened, or when `repoint` moves one. CX's customer timeline subscribes and projects its own lines. Private activities are never announced, so a timeline cannot reveal them.

| Owner | Responsibility |
| --- | --- |
| Core Activity | Records, visibility, list, record page, panels, reminders, operations, the event |
| Base | Records references, events, schedule and queue, notifications, mail |
| CX | Customer roll-ups, the customer timeline projection, lead conversion (it calls `repoint`), sales cadences, telephony, routing |
| Other Domains | Their own state machines (approvals, production operations, training obligations). A follow-up may point at them; it does not replace them |

### Meetings and invitations

**Meetings, guests' answers and Send invites are Core too**, added 2026-11-05 when CX's meeting slice was folded in: a purchasing officer meets a supplier as a sales rep meets a customer. See [Invitations](../../../apps/core/activity/README.md#invitations) for eligibility and delivery.

**Core never asks a Domain directly whether it may email someone.** It declares a registry, `core/activity.invitation_gates`; a Domain that keeps contact rules contributes a gate (CX asks its consent register). Every gate must allow an address before it is emailed. With no gate, Core emails any usable address.

**One reminder per activity, as before.** An open call or meeting is on its account guests' To do as soon as they are guests, unless they declined. The sweep does not keep a second list. There is no second reminder table.

### Repeating series and the calendar

**A repeating call, meeting or task is one activity per occurrence, plus the rule it was made by** (`core_activity_series`), added 2026-11-06. Every occurrence keeps its own status, answers and reminder, so the reminder sweep, the bell, the panels and the event need nothing new. Editing or deleting one occurrence is the series' exception; Change series and Delete series reach the later ones or all. "Working days only" asks `core/work_calendar` which dates the filing company works.

**The calendar is the Activities list drawn by base/ui `Calendar`**, with the same filters and the same visibility rule, not a second page. A drag calls `core.activity.update` like any other door.

### Uniform events with tags

**A task, call, meeting and note are one event with tags**, added 2026-12-11 for CX #514. `core_activities` holds the event and `core_activity_tags` its Base Picklists tags; no kind column remains, and the per-kind CHECKs are gone (one ordered span, both or neither related id, `shared` needs a related record, `closed_at` exactly with a closing status stay in the database). The four shape codes `call`, `meeting`, `task` and `note` are locked pick-list values, because module code reads them: an event carries exactly one of them (a write refuses none or several), and that shape decides only defaults and which fields the model and the form expect. One create contract, `core.activity.create`, takes every field; the four per-kind operations (`create_task`, `log_call`, `create_meeting`, `create_note`) and their Rust constructors are removed, with no wrappers. Migration 013 keeps a free tag that was already named like a shape code by moving it to `<code>-tag` with its label.

The migration keeps production data: each row's kind becomes a tag row before the column is dropped. The `core/activity.happened` payload moves to v2 (tags instead of kind) in a later slice. A subscriber lists `[1, 2]` in its `On` until it moves, because only v2 is recorded.

## Rejected alternatives

- **Activities in CX:** every other Domain would need CX, or its own activity table.
- **Activities in Base:** a business record with its own screens is not a mechanism.
- **Keep company-wide visibility:** a link to an employee or a shared filing company would expose private staff work.
- **A reminder service in Base:** the sweep needs the activity's own rules (due time, assignee, closed state); one owner keeps them together. Base already gives the schedule, queue, bell and mail.
- **Core calls the timeline through a port:** the projection can wait, so an event is the right seam, and it keeps Core free of any Domain.
- **Move the CX module unchanged:** it carried timeline subjects and the company-wide rule.
- **Meetings and invitations in CX on top of Core:** two reminder sweeps and two guest tables for one record.
- **Core calls `cx/consent` through a port:** a port is named in its provider's namespace, so Core would name CX. A registry Core declares keeps the Domain unnamed.
- **A series stored as one rule expanded when read:** every reader (reminders, panels, the bell, Reports, the timeline event) would need the expansion, and an exception would need its own table. Up to 200 stored occurrences is small.
- **A calendar page of its own:** a second page for the same record; the list's display switch keeps one door.
- **Several reminders per activity with their own offsets:** a second reminder system beside the tenant's lead time; it can come later on the same `reminded_at` model if people need it.

## Consequences

`cx/activities` hands over the records, pages, panels, operations and capabilities; it keeps the timeline projection as a `core/activity.happened` subscriber. Capability, operation, route, table and record-kind names change from `cx.activities.*` to `core.activity.*` in the same change, with no aliases. A new migration converts the rows an installed site holds in the CX table before dropping it.

The bell lists open work without waiting for the sweep. Reminders, in the bell and by email, depend on Activity reminders not being switched off and on each tenant not withdrawing the scheduler's consent (Automation access) ([ADR 47](./47-an-installed-module-works.md)). When either is off, the activity page says reminders are off, and nobody is reminded.

## Prior art

The 2026-11-05 CX promotion scout compared Salesforce, Dynamics 365, Odoo, SAP and HubSpot: each shares one activity record across business objects (Salesforce tasks and events, Dataverse activity tables, Odoo `mail.activity.mixin`) while customer journeys and contact-centre work stay in their own products.
