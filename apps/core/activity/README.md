# Activities

`core/activity` keeps the events people plan and log - a task, call, meeting or note, told apart by its tags - each optionally about one record in any module (a contact, a company, an invoice, an order). It invites guests to calls and meetings, records their answers, and reminds the assignee and the guests when one is due. Why it is in Core: [ADR 24](../../../docs/architecture/decisions/24-shared-activities-in-core.md).

## What this module owns

- Activities and their guests (`core_activities`, `core_activity_guests`).
- Repeating series: the rule (`core_activity_series`) and one activity per occurrence.
- One Calendar page at `/activities`, opening on the week from the Core menu, with a list and task status tiles, one record page (`/activities/{id}`) and the Activities panel on record pages.
- The home panel **My work** (`my-work`): the [shared to-do previews](../../base/notifications/README.md#to-do-sources) link to each module’s work in bell order. Unavailable lists do not hide other work. Activities appear once, only for readers who can view them. Calendar shows open tasks (assignee only) and planned calls and meetings (assignee, or a guest who has not declined), overdue first, then today, then the next 7 days. A repeating series shows only its next open occurrence, and View all opens the same list as the bell's See all. Each row links to the activity and names the related record. See [Closing and reopening](#closing-and-reopening) for row actions.
- Reminders: the bell's To do lists an open task, call or meeting as soon as it exists. A per-tenant scheduled sweep then reminds the assignee with a new bell notification at the activity's own offsets (else the creator's default, else the tenant's) and can email that reminder ([Reminders](#reminders)). The Activities list's “My to-do activities” filter shows the same open work as the bell.
- Invitations: Send invites, the bell notice to colleagues, the invitation email worker, and the `core/activity.invitation_gates` registry a Domain contributes its contact rules to.
- The calendar feed: one read-only iCalendar link per person, and its key ([Calendar feed](#calendar-feed)).
- The `core/activity.happened` event, record kind `core.activity.activity` and the agent operations.
- Its Base Search source: an activity is found by words of its subject and by the live name of its related record for a reader who may view that record (with its subline resolving the related record per reader at render, never stored on the activity), through the same Grid table reports use, so only the activities the reader takes part in are searched.

Not here: pulling in outside calendars (Google, Outlook, iCalendar subscriptions); the feed below only publishes. Customer roll-ups, the customer timeline, lead conversion, sales cadences, telephony and routing stay in the Domain that owns them. Related records belong to their owners (`base/records`); people and accounts to `core/person` and `core/user`; delivery to `base/mail` and `base/notifications`.

## Who sees an activity

**Activity record access starts with the people taking part.** Filing company, desk and a link to a record grant no access on their own.

| Reader | Sees it |
| --- | --- |
| Creator, assignee, account guest | Always |
| Anyone who may view the related record | Only when the activity is **shared** (`shared = true`, which needs a related record) |
| Holder of `core.activity.all.view` | Every activity of the tenant (oversight; no contributed role holds it). With reach "my team's" (#683), those assigned to someone in one of the reader's Core teams; "mine" adds nothing |

- The new-activity dialog, the record's **Who can see it** choice and the agent review explain activity record access and the separate [diary audience](#diary-availability).
- The Activities panel on a record and **New** on that record's filtered list open the new-activity dialog with sharing on. The personal calendar opens it with sharing off. Removing **Related to** turns sharing off. A new note about a contact (a related person) through the agent opens as **Shared**. Other new activities through the agent open as **Private**. An explicit choice takes precedence.
- The same rule answers reads of activity records across `get`, the list, panels, the agent operations, `base/records` pills and the bell. A shared activity counts when the related record's owner answers `Readable` for the reader (`RecordOwner::authorize`). See [Diary availability](#diary-availability) for the separate scheduling check.
- The list without a record filter shows the activities you take part in. Shared activities on a record show on that record's panel and on `/activities?related=<kind>:<id>`, after `base/records.check` of the record for you.
- Reports (capability `core.activity.view`) read only the activities the reader takes part in; the shared rule needs the owner's record check, which a Grid source cannot ask. Grid table `activities` has one row per activity, with its shape and all its tag codes as one `tags` text. Grid table `activity_tags` has one row per tag of an activity (the tag code and a few of the activity's fields): use it to filter, group and count by tag. Both tag fields are marked with the tag pick-list, so a report shows each tag's Picklists label in the reader's language and filters, groups and sorts by its code.
- Changes, Mark done and Delete need `core.activity.manage` and an activity you created or are assigned; with `core.activity.all.manage` as well, any activity you can see that its reach admits (by assignee, rechecked in the write with `reach_admits`). Lists drag and edit others' rows only when it reaches all; with "my team's" each activity's own page decides.
- Both oversight keys support record reach (`with_reach`); the assignee is the owner field (`apps/base/authz/README.md`, "Record reach").
- An activity cannot be about another activity.

## Records

`core_activities`, tenant-scoped, soft-deleted, `version` for stale-save refusal. One event row plus its tag rows: nothing stores a kind. **Shape** is read from the tags - an event carries exactly one of `task`, `call`, `meeting`, `note` (a write refuses none or several; a create that names none is a note, and a tag change keeps the shape tag) - and decides only defaults and which fields the model and the form expect; the database holds every field as optional and checks only the value shapes (an ordered span, both or neither related id, `shared` needs a related record, `closed_at` exactly with a closing status).

| Field | Notes |
| --- | --- |
| `company_id` | Filing company: `core.activity.create` takes an explicit writable operating company or defaults to the creator's current desk. See [Company selection](#company-selection) for the browser defaults. It grants no access |
| tags (`core_activity_tags`) | Base Picklists codes (`core.activity.tags`). The four shape codes `call`, `meeting`, `task`, `note` are locked and name the shape, so the tag picker never offers them; every other tag is the tenant's own. A note carries no status |
| `subject` | 1–160 characters (`title` in the operations) |
| `status` | One vocabulary: `scheduled`, `held`, `not_held`, `canceled`, `not_started`, `in_progress`, `pending_input`, `completed`, `deferred`, or none. Which ones a shape offers is the model's rule: calls and meetings `scheduled`/`held`/`not_held`/`canceled`, tasks the five task statuses, notes none |
| `priority`, `direction` | Tasks (`high`, `medium`, `low`); calls (`inbound`, `outbound`) |
| `starts_at`, `ends_at` | Calls and meetings, `starts_at < ends_at`, UTC. The page requires both. `core.activity.create` of a call defaults an omitted `ends_at` to now, an omitted `starts_at` to fifteen minutes earlier, an omitted `status` to held and an omitted `direction` to outbound |
| `location`, `join_url`, `meeting_type` | Meetings only: up to 255 characters; an `https://` or `http://` link up to 2,000; plain text up to 100 |
| `due_at`, `start_at` | Tasks, optional; `start_at` not after `due_at` |
| `call_outcome`, `description`, `internal_notes` | Plain text; internal notes are never sent to guests |
| `related_kind`, `related_id` | The `base/records` reference, both or neither |
| `filed_by_principal` | The named system principal that filed it, the only one that may close it with `close_system_task`; empty for one a person made |
| `shared` | Readers of the related record see it too. Default `false`, except that `core.activity.create` of a note about a person (a contact) with no `shared` creates a shared note; private is the explicit `false`. The pages always send the creator's choice |
| `assignee_user_id` | Account ID of the [assignee](#assignment) |
| `reminded_at` | When the sweep last reminded; cleared, with the offsets already reminded at, when `starts_at`, `due_at` or the assignee changes |
| `reminder_minutes`, `reminder_email` | Its own reminders ([Reminders](#reminders)): up to five offsets in minutes before (0–10,080), `[]` for none, `NULL` for the default; whether each reminder is also emailed, `NULL` for the default |
| `series_id`, `series_index` | The repeating series it is an occurrence of, and its number there (1–200); both or neither |
| `created_by`, `created_at`, `updated_at`, `closed_at`, `deleted_at`, `version` | `closed_at` is set exactly while the status is a closing one |

`core_activity_series`: the rule a series was created with (frequency, `every`, weekly `weekdays`, monthly `month_day`, `until` or `occurrences`, the `work_calendar` whose non-working days were left out, and the `timezone` the time repeats in). It is never changed; see [Repeating series](#repeating-series).

`core_activity_guest_reminders`: one row per guest reminder email sent (guest, the time it was for, the offset), so a retried job never emails a guest twice.

`core_activity_guests`: one row per guest. A guest is an account, a Core person or an email address; `role` is `creator`, `assignee`, `related` or `invited`; `response` is `none`, `accepted`, `declined` or `tentative`. See [Invitations](#invitations) for how `invited_at`, `invite_sent_at` and `invite_sent_for_at` record requests and acceptance.

## Facade (`core/activity.activities`, `Activities`)

Every write runs in the caller's `MutationTransaction` with its sealed scope and returns one audited `Change` per activity (`core.activity.activity`) and per guest row (`core.activity.guest`). Each write has a `preview_*` twin that checks the same rules with no write.

| Method | Does |
| --- | --- |
| `create` | Creates; the creator and assignee become guests, a related person the `related` guest, and `guests` (accounts, people, addresses) are invited |
| `create_series` | Creates a repeating call, meeting or task: the rule and one activity per occurrence ([Repeating series](#repeating-series)) |
| `update_series`, `delete_series` | Change or delete one occurrence and the later ones (`Apply::Following`), or every live one (`Apply::All`) |
| `series` | The rule of the series an activity belongs to, in words and parts, and how many occurrences are live |
| `create_system_task` | A named principal with `core.activity.system.create` creates a task for an active originating account in an explicitly checked company, within the caller's transaction. The account is the creator. Supply a separate assignee when the originating account cannot take the [assignment](#assignment). |
| `create_system_event` | The same for one uniform event: its shape comes from its tags, exactly as for a person (`SystemEventInput`). |
| `create_system_call` | The same for a verified call event: it sets the locked `call` tag (removing any other shape tag), direction, outcome and times, and a held call must already have ended (`SystemCallInput`). |
| `close_system_task(id, related, reason)` | For the named principal that filed the task (`filed_by_principal`), under the same `core.activity.system.create` and in a transaction of its own, when what the task was for has passed: closes it as `deferred` (nobody did it, so it is not `completed` and records no `core/activity.happened`) and adds `reason` as the last line of its description, so the assignee sees why. The reason must be text a description may hold, and not blank. A task gone, already closed, no longer about `related`, or filed by a person or another principal is left alone (`false`) |
| `update` | Changes the fields a `Patch` names, fenced on `version`; reassigning keeps the old assignee as a guest. An open status clears `closed_at` |
| `close` | Calls and meetings to `held`, tasks to `completed` |
| `close_and_create_new` | Closes, and returns an unsaved copy with the same values and guests |
| `delete` | Soft delete, fenced on `version` |
| `delete_related(id, related)` | For the owner of `related` (Core Document's expiry reminder), after its own authorization: removes task `id` when it is still about `related`, whoever created it; a task already gone is left alone |
| `related_tasks_on(client, scope, items)` | Batch-checks linked tasks on the caller's connection for link integrity, caller visibility, current assignee, due time and whether alerts can run without disclosing private task details |
| `create_person_guest(id, guest_id, name)` | Creates a Core person from an email-address guest (`core/person` creation, under the actor's own right to create people) and makes the guest that person instead of the address, keeping their answer and invitation. Refused when a person already has the address |
| `reminder_defaults`, `set_reminder_defaults` | The reader's own default offsets and email choice ([Reminders](#reminders)) |
| `add_guest`, `remove_guest` | Invites an active account, a person the actor may view or an email address (at most 50 guests); removes anyone but the assignee (`AssigneeNotRemovable`). No version; the activity is locked |
| `respond` | Records `accepted`, `declined`, `tentative` or `none`. An account guest answers for themselves with `core.activity.view`; anyone else's answer needs the right to change the activity |
| `prepare_invites`, `send_invites`, `latest_invitation_attempts`, `invitation_send` | Prepares the exact invitation message and per-recipient fingerprints, sends selected bell notifications and queues approved email snapshots, and reads per-send/per-guest delivery attempts. See [Invitations](#invitations) |
| `availability_on(client, scope, (starts_at, ends_at), users, except, company)` | Checks [diary availability](#diary-availability) |
| `feed_key`, `feed_keys(FeedKeyQuery)`, `create_feed_key`, `revoke_feed_key`, `feed(token)` | The calendar feed key and its read ([Calendar feed](#calendar-feed)). `feed_keys` is a page of the tenant's keys for a holder of `core.activity.feed.manage`: searched by the person's name or account email (`base/principal_directory`), sorted by when each was made or last read |
| `repoint(from, to)` | Moves every live activity related to `from` onto `to`, after `base/records.check` of both; used when a record is converted into another (a lead into a person) |
| `get`, `guests`, `guest_emails`, `list(Filter)`, `for_record`, `follow_up`, `may_create`, `may_edit`, `may_edit_all` | Reads under the rule above, on the caller's unit of work (`db`). `get_on` and `may_edit_on` take the caller's connection or transaction instead, for a module reading inside its own write. `Filter::between` reads calls and meetings that overlap a range and tasks due in it (up to `CALENDAR_LIMIT`, 501, a page); `Filter::series` one series' occurrences in order; `Sort::Nearest(at)` puts the ones nearest an instant first |
| `day_counts(Filter, days, end)` | How many of the activities a filter matches fall on each day (and how many of those are overdue), for up to 366 days: one grouped read under the same rule as `list`, with no cap on how many it counts |
| `imminent_window` | The tenant's Due soon window ([Calendar](#calendar)) |
| `work_days(first, last)` | The dates as the reader's company's default work calendar resolves them; empty without one |

- A held call or meeting has ended: every write that leaves one held refuses an `ends_at` more than five minutes ahead.

Errors: `Invalid` with field errors, `Stale`, `NotFound`, `Forbidden`, `AlreadyClosed`, `AssigneeNotRemovable`.

## Repeating series

**A repeating call, meeting or task is one activity per occurrence.** Each has its own status, guests' answers and reminder, so a held Monday meeting and next Monday's planned one are two records. The rule is kept beside them.

- **Rule.** Daily, weekly (on chosen days; the start's own day when none is chosen) or monthly (the start's day of the month; a shorter month uses its last day), every 1–99 days, weeks or months. It ends on a last date or after a number of occurrences, never open-ended, and makes at most 200 (`MAX_OCCURRENCES`), all written in the creating transaction.
- **Off-pattern start.** A first date that is not on the pattern (a Tuesday for a series on Mondays) moves to the first date that is.
- **Wall-clock time.** The time repeats in the zone the creator gives (`timezone`; pages pass the reader's zone), so 09:00 stays 09:00 across a daylight-saving change.
- **Working days only.** Leaves out the dates the filing company's default work calendar (`core/work_calendar`, setting `work_calendar.default`) makes rest, off or holiday; the count counts only the dates kept. Refused without a default calendar, and it reaches at most two years ahead.
- Only a planned call or meeting and an open task with a due date repeat; a note and a held call do not. The guests, related record, assignee and sharing are the same on every occurrence.
- **One occurrence.** Every write on one occurrence (Update, Mark done, Delete, guests, Send invites) touches only it: that is how a series gets an exception. Send invites invites to that occurrence.
- **Change series** (`update_series`) copies the fields a patch names to one occurrence and the later ones, or to all. A new start, end or due time moves each open occurrence by the same wall-clock amount and gives it the same length; held and completed ones keep the times they happened at. Status changes one occurrence at a time. Each occurrence is checked first, so one refusal changes none.
- **Delete series** (`delete_series`) removes one occurrence and the later ones, or all of them, held and completed ones included. A repeating row on the Activities list has a **Delete series** action (following or all) that opens the record page's dialog and calls the same contract with the same refusals; "only this one" stays the row's own Delete on the record page. On both pages the dialog names the version the occurrence had when it opened, so an edit made while it was up refuses the delete (`Stale`); close the dialog and open it again.
- The rule itself never changes: to repeat differently, delete the later occurrences and create a new series.

## Diary availability

Diary availability requires tenant-wide Activity View (`core.activity.view`) and tenant-wide Activity Manage (`core.activity.manage`). The planning company must pass the same filing check as activity creation. Only active staff accounts in the tenant are eligible.

In **My settings › Calendar › Diary sharing**, choose what colleagues in the same company see when they check your availability. The choice applies immediately to existing and new entries. An Activity View grant is unnecessary to change your own choice. An agent acting for your signed-in account can use `core.activity.set_diary_sharing`. Impersonated sessions and service principals cannot change this setting.

| Choice | What colleagues see |
| --- | --- |
| Busy or free (`busy`) | One busy flag for the interval |
| Title and time (`title`, default) | Also the subject, start and end of each visible overlap |
| Full details (`details`) | Also the location, meeting type, call direction and up to 500 characters of the description (never join links or internal notes) |

A scheduled call or meeting makes the assignee and each account guest who has not declined busy for any positive overlap. Private activities (`shared = false`) and activities outside the planning company contribute only to the busy flag, even for people who can open the record. The busy flag also remains when a field restriction withholds the subject, start or end, or when visible overlaps exceed the response limit (up to 20 per account and 500 across the check, setting `more_entries` when further visible overlaps exist).

The reader, creator, assignee and every account guest must be active staff working in the filing company (by an explicit desk or All desks) for an entry to appear. The narrowest choice among the creator, assignee and all account guests applies, including guests who declined. The check always omits the Join link field, internal notes, related records and guest identities. Under Full details, field restrictions withhold individual detail fields without hiding allowed ones. A title containing `://` or a recognised meeting credential appears as **Scheduled activity**; a location, meeting type or description containing one is omitted. A bare meeting address alone does not trigger masking. Keep confidential information out of shared fields. Activity record access follows its own permissions.

- **On the record page**, an open call or meeting checks its eligible assignee and non-declined account guests, excluding the displayed activity. **Guests** shows availability and shared entries. The busy count links to **Guests**. If the check fails for a reason other than permission, use **Retry**. You can save with busy guests.
- **When planning with `core.activity.availability`**, give a start and a later, exclusive end with UTC offsets and up to microsecond precision. Use `company_id` to choose a writable operating company. Otherwise the check uses the filing company of the activity named by `except_id`, or your current desk when there is no exclusion. You must be able to read an activity to exclude it. The request is refused if any account is ineligible. See the [operation schema](src/agent_availability.rs) for the request and response fields.

## Calendar

**The Core menu opens Calendar on the current week** (`/activities?display=calendar`, with Calendar, List and Status tiles tabs). The address `/activities` without a display opens List. The visible hours start near the current time in the reader’s zone, or the first appointment when browsing another week. All 24 hours remain available. The calendar offers day, week, month, year and shared views of the activities the reader may see, through base/ui `Calendar`. It is the same list: search, kind, open or closed and "whose" filter both.

- Calls and meetings are drawn from start to end; a task at its due time, 30 minutes long. Notes and tasks without a due date are not on it. Colour is the kind (call, meeting, task), never a status.
- **Year.** Twelve small months; each day shows how many items it holds (`!` and red when one is overdue) and links to its day view. The numbers come from one count per day (`day_counts`), not from the items, so they are right however busy the year is.
- **Create from a free slot.** Click a free time (or drag down it; a tap on touch) and Add at this time asks for a meeting, a call or a task, then opens the same New dialog with the start and end filled in (a task falls due at the start; a call in the future is planned). A click, tap or Enter on an empty day uses 09:00 for an hour. A slot in another person's column of the shared view preselects that person. To assign the activity to yourself, select your own name in **Assigned to**. Slot actions require create permission and an available [filing company](#company-selection).
- **Overdue and soon.** An open call or meeting is **Overdue** after it ends. An open task is **Overdue** after its due time. **Due soon** marks a call or meeting that starts or a task due in the next 24 hours. The same marks show on the status tiles and the Status badge. The 24 hours is the default of the tenant setting `core.activity.imminent_hours` (**Due soon window (hours)** on Settings › Activities, 1 to 720).
- The shared view puts each assignee of the activities shown in a column, the reader first; nobody else's private activities appear.
- Non-working days of the reader's company's default work calendar are marked (rest, off, holiday and its name).
- Dragging, resizing and the Move dialog call `core.activity.update` with the version drawn, so a stale or refused move leaves the item where it was and says why. Only open activities the reader may change can be moved; moving one to another person's column is refused (change Assigned to on its page). Moving a task moves its start by the same amount.
- The day, week, month and shared views read at most 501 activities for the range and ask for a narrower filter past 500. The year view has no such limit.

The New dialog is titled for the kind (Log a call, New meeting, New task, New note) and keeps the time zone shown when you opened it, even if you change the top-bar setting before saving. Related to searches every mounted record kind except an activity, so a contact is offered with a company or an address. An archived company is not offered; one an activity is already about stays named, and saving that activity still keeps it.

The New dialog shows the time fields its kind saves: Starts and Ends for a call or meeting, Due and Start for a task, none for a note. Changing **What it is** carries times you typed across: a call or meeting's Starts and Ends become a task's Start and Due and back (a task with only one of them gives Starts that time and Ends an hour later), and a note keeps them for the next kind. Log call opens on the last 15 minutes and New meeting on the next full hour, so a subject alone saves. Those filled-in times follow **What it is** and a call's **Status**: a held call gets the last 15 minutes, a planned call or a meeting the next full hour. Change **Starts** and a pre-filled **Ends** (including one from a calendar slot, its More options or Mark done and create new) moves with it in the browser, keeping the same length, until you edit Ends yourself. **What it is** and **Status** keep times you typed, or that came from a calendar slot or Mark done and create new; a calendar slot's start is also the **Due** if you switch to a task.

A record's **Activities** panel lists every kind in one table. Use **Kind** to narrow the list. Saving an activity keeps it visible until you change the filter. The filter resets to **All kinds** if it would hide the new activity.

### Company selection

Activity create forms default to the current desk when it is writable or to the sole writable operating company. The **Company** picker is hidden when the desk is the only choice. If you have create permission and no company is writable, the page explains how to get an operating company.

### Assignment

On an editable activity, open the pencil beside **Assigned to**, search by staff name, and select an account to save the assignment.

New activities and reassignments require an active staff account in the tenant, using the same eligibility check as the staff picker. This applies to repeating activities and system-created activities too. When a create omits the assignee, the creator is used and must meet the same rule. Editing an activity can keep its current assignee even if that account is now inactive.

Preview reads current eligibility. Save rechecks it with the [transaction-held staff assignment proof](../../base/tenancy/README.md#staff-assignment-proof). If the selected account loses eligibility before save, choose another active staff account.

### Closing and reopening

**Mark done** closes a task, call or meeting from its row in the list, a record’s Activities panel or My work. The confirmation message offers **Reopen** even when the closed row leaves the current view. **Reopen** on a closed activity uses `core.activity.update` to restore its last open status, or the default open status when no usable status was recorded.

### Status tiles

`/activities?display=board`: the tasks the reader may see as tiles in a column for each status (not started, in progress, pending input, completed, deferred), through base/ui `Board`. Search and "whose" filter it; the kind and open-or-closed filters are hidden, because the tiles are tasks and closed ones have their own columns. A tile shows its subject, an Overdue or Due soon mark, the due time and the assignee. Dragging a tile (or Move…) calls `core.activity.update` with the status and the tile's version, after checking the task is still in the column it was drawn in; a stale or refused move says why and leaves the tile. It reads the first 300 open tasks (by due time) and the latest 100 closed ones, and says when there are more.

## Calendar feed

**A person can publish their own calendar as a read-only iCalendar link** and subscribe to it from Google Calendar, Outlook or Apple Calendar. The feed is one more key to the same door, not a second set of rules.

- **Address.** `GET /feeds/activities/{key}` on the public site (a [`base/public`](../../base/public/README.md) `PUBLIC_LINKS` contribution, so the host redacts the key from logs, sends no referrer and budgets each sender: 600 a minute and 10,000 an hour per address, since calendar services fetch every subscriber's feed from a few addresses). The key is the only credential, and it answers only on its own tenant's public site.
- **Key.** The public listener must be configured for the workspace. The settings page and the agent operation return its absolute feed URL. The key contains 256 random bits as 64 hex characters, one per person and tenant. Only its SHA-256 is stored (`core_activity_feed_keys`); the key is shown once, when it is made, on **My settings › Calendar** (`/settings/calendar-feed`) and in the result of `core.activity.create_feed_key`.
- **Same rule as the page and the agent API.** Each read acts as the key's owner: it proves the account live, then reads `Activities::list` for calls and meetings between 30 days ago and a year ahead, and tasks due in that range, the activities the owner takes part in (creator, assignee, or an account guest who has not declined; [Who sees an activity](#who-sees-an-activity)): theirs, never another person's, whoever holds the link. A holder of `core.activity.all.view` gets their own calendar too, not the tenant's. If the owner loses `core.activity.view` or is deactivated, the feed answers as for an unknown key.
- **What it shows.** Subject (tasks start with "Task: "), start and end, location, and the join link of a meeting. Never the description, internal notes, guests, related record, status or reminders.
- **At most 2,000 events** (`FEED_LIMIT`). The feed pages through the list 500 at a time, nearest to the moment of the read first, whether behind or ahead. Past 2,000 it leaves out the ones furthest away and says so in the calendar's description (`X-WR-CALDESC`: how many it shows and how many more it left out), which calendar apps show beside the calendar's name. Events are written earliest first.
- **Make, replace, revoke.** The person makes a key, replaces it (the old link stops working at once) or revokes it on that page, which also shows when it was made and last read (a usage stamp, at most once a minute). **Making or replacing a key asks for a fresh 2FA check every time** (a code typed for it, or one unused check from the last five minutes), on every channel and in development too (Base Step-up operation `core.activity.feed_key.create`, `.always()`): the page asks in a dialog, an agent presents a code as `step_up_code` on its commit, and a commit the check does not cover is refused with a step-up refusal. Revoking needs no code, so a leaked link can be stopped at once. The key is returned once, in that commit's result; it is never stored or audited, and the operation's output is marked `x-one-time-secret`, which keeps it out of `review_entries` (a review card would report it into model context and a stored review outcome). The operations are `core.activity.feed_key` (read), `.create_feed_key` and `.revoke_feed_key`; creating, replacing and revoking are audited (`core.activity.feed_key`, no key or hash in the audit). A holder of `core.activity.feed.manage` (granted on purpose; no contributed role has it) also sees everyone's keys on that page, as a list with search (the person's name or account email), sort (made, last read) and pages kept in the address, and revokes any (`user_id`). In a tenant where more than 10,000 people have a link the name search is refused with a notice (the directory's ceiling); sorting and paging still reach every link. Revoking deletes the row, so the link answers `404` from the next request.
- **One refusal.** An unknown, revoked, replaced or unusable key, and a request framed in an iframe, get the same bare `404`. Replies are never cached.

## Reminders

**A scheduled sweep runs every minute in each tenant where it can** (`core/activity.reminders`, `Reach::EachTenant`, ADR 17). It runs as installed ([ADR 47](../../../docs/architecture/decisions/47-an-installed-module-works.md)); the conditions are under **What must be true for a reminder to fire** below.

**Which offsets an activity reminds at**, first that is set:

1. The activity's own `reminder_minutes` (up to five offsets of 0–10,080 minutes before it starts or is due; `[]` is no reminder). Each occurrence of a series has its own; Change series copies one to the later occurrences.
2. The creator's default (`core.activity.default_reminder_minutes`, a personal setting), copied onto the activity when they create it. A person sets it with **Reminder defaults** in **My settings › Calendar**; it changes no activity they already made.
3. The tenant setting `core.activity.reminder_minutes` (default 15), one reminder, read at each sweep.

**Whether it also emails** follows the same order: the activity's `reminder_email`, the creator's default (`core.activity.default_reminder_email`), then the tenant setting `core.activity.reminder_email` (default off). A note has no reminders.

1. The sweep finds open tasks with a due date and open calls and meetings with an offset that has come due and not been reminded at (`reminders_sent`).
2. In one audited transaction per 200 it stamps `reminded_at` and the offsets, writes the assignee a new bell notification (`core.activity.reminder`, linking the activity), and rings each assignee's bell after commit (`NotificationBoundary::todos_changed_for`), and the bells of a call's or meeting's account guests who have not declined. The notification is the reminder. A run reminds at most 2,000; the next run takes the rest. An activity with several offsets due at once (the sweep was down) is reminded once.
3. When email is on for the activity, it then emails the assignee the kind, subject, time and a link to the activity. Email is off unless the activity, the creator's default or the tenant setting turns it on, or the assignee gets every notification by email ([My settings → Notifications](../user/README.md#notification-channels)); that choice is the assignee's own and emails no guest. The assignee's email is queued with the notification and retried for about an hour ([Base Notifications](../../base/notifications/README.md#channels)). It is written when the job runs, so a closed, deleted or reassigned activity sends none.
4. For a call or meeting with email on, it queues `core/activity-guest-reminders` as the assignee (else the creator), who must still hold `core.activity.manage`. It runs as that person, not as the sweep's principal, because an invitation gate is asked for a sender (their desk, their right to ask) and the guest's `Reply-To` is that person; Queue re-proves the live account, desk and capability on every attempt, so it grants nothing the assignee lacks. The job emails each guest **without an account**, **sent the invitation** (`invite_sent_at`) and **not declined**: the guest's address, or a person's email as Core Person lets the assignee read it. It skips a closed activity and one moved since the reminder was due, asks every `core/activity.invitation_gates` gate for each guest exactly as the invitation worker does (one refusal skips the guest), sends one `base/mail` message (what, when in the filing company's zone and UTC, where, the join link; `Reply-To` the assignee; never the internal notes or a link into Bilibi), and records it in `core_activity_guest_reminders`. Delivery is outside any transaction: a crash between sending and recording sends that guest's reminder once more; a relay refusal retries the unreminded guests.

**A guest reminder job that ends without finishing is recorded as not sent.** While the open activity still starts at the job's time and a guest has not had that reminder, Queue's ending hook writes an audit change on the activity (`guest_reminder: not_sent`, with the offset and the job's failure code) as `activity-mail-monitor`. The offset stays marked reminded and nothing is retried: re-arming it would ring and email the assignee again each time the job ended, every few minutes for a guest address the relay keeps refusing.

**Guest reminders are transactional mail, not marketing.** A guest receives one only about a meeting they were invited to, so Core asks no consent of its own and depends on no Domain. A Domain that keeps contact rules (a suppression, a consent) contributes an invitation gate, which then also decides these emails; with none contributed, every usable address is emailed.

**The bell's To do** lists the reader's open tasks, calls and meetings as soon as they exist, soonest first, up to five rows and a count. It does not wait for the sweep or for `reminded_at`. The reader sees work assigned to them, and calls and meetings they are an account guest of and have not declined. A repeating series shows only its next open occurrence for that reader, not every future one. A row whose start or due time has passed is marked Overdue. A row opens the related record when the reader may view it, otherwise the activity. Closing, deleting or reassigning it removes it from those people's To do and refreshes their bells at once; declining or being removed takes it off that guest's. Moving its due time or reassigning it asks the sweep to remind again. See all opens `/activities?display=list&mine=todo`.

**What must be true for a reminder to fire.** A reminder is a new notification to the assignee (the bell and any channel they turned on), plus email when it is on. The To do row needs none of this. The sweep runs as installed, so a fresh tenant needs no switch. All of the following have to hold:

1. The activity is an open task with a due time, or an open call or meeting with a start time. A note is never reminded. An activity whose own `reminder_minutes` is `[]` asks for no reminder.
2. An offset has come due and is not yet in `reminders_sent`: the activity's own offsets, or, when those are unset, the tenant lead time (`core.activity.reminder_minutes`, default 15). The creator's default is copied onto the activity when they create it.
3. The definition `core/activity.reminders` is neither disabled nor paused on System › Schedule.
4. No one has withdrawn or denied the execution principal's access on Administration › Security › Access › Automation access (`TENANT_WORK`, or `EXECUTE` in the operator tenant), nor the `scheduler`'s `EXECUTE` and tenant directory list in the operator tenant, which the fan-out needs.
5. The app process is running, so the scheduler can claim the next minute. A missed minute is caught by the next run.

Email is the extra, on the conditions in step 3 of the sweep above.

When 3 or 4 fails and the activity would otherwise be reminded, its page says: "Reminders are off for this site. Ask an owner to turn them on in Schedules." An activity set to no reminder does not say that.

`apps/web/examples/activity-todo-walkthrough.rs` proves this on a fresh disposable database (`BILIBI_DISPOSABLE_ACTIVITY_TODO=yes` and `DATABASE_URL`). It migrates that database and installs the walkthrough fixture. Do not point it at a database you keep.

There is no second reminder system for meetings. Each occurrence of a series is reminded on its own. To do shows only the next open occurrence.

## Invitations

**Send invites is available for an open call or meeting still ahead.** It lets the sender choose which guests to invite, shows the exact email content and destination address before any email leaves Bilibi, binds the commit to that reviewed snapshot, and records one persistent attempt row per guest per send (`core_activity_invitation_sends`, `core_activity_invitation_attempts`).

- **Bell-only updates skip the confirmation modal.** On `/activities/{id}`, clicking **Send invites** notifies colleagues in the bell immediately when no external email recipient is eligible. Whenever an external email guest is eligible, one review dialog opens showing each guest with a checkbox, their channel or exact email address, any excluded guests (declined, missing email, ineligible account), and the exact **Email preview** (subject, `Reply-To`, when, where, join link, description; never internal notes).
- **Default selection.** Omitting `guest_ids` selects eligible guests who have not yet been sent this exact invitation (excluding the sender, declined guests, ineligible accounts, guests without a usable email, and guests whose latest attempt is already `sent` with the same message and destination fingerprint). Passing `guest_ids` invites only those guests (including deliberate resends).
- **Review binding.** `core.activity.prepare_invites` and the preview of `core.activity.send_invites` return the exact rendered `message` and per-recipient fingerprints. `core.activity.send_invites` declares `review_binding("reviewed")`: `base/agent_api` captures the fingerprints into the review receipt and verifies them before commit, and the owner recomputes them under row lock (`FOR UPDATE`) at commit time. If the activity details, a guest's email address, or eligibility changed since review, commit refuses (`Stale`) so the sender reviews the updated details first.
- **Private snapshot and `{send_id}` job.** Commit stores the approved message snapshot in `core_activity_invitation_sends`, writes one `core_activity_invitation_attempts` row per selected guest (`sent` immediately for bell, `queued` for email), stamps `invited_at`, sends bell notices (`core.activity.invitation`), and enqueues `core/activity-invites` with only `{"send_id": send_id}` (never message text or email addresses in job arguments).
- **Truthful outcomes and recovery.** Before calling `base/mail`, the worker rechecks the sender's edit rights, that the activity is still open and ahead, that the live message and reply-to fingerprint still match the approved send, that each guest is still on the activity, not declined, and still resolves to the approved email address, and asks every contributed `InvitationGate`. Any drift persists `skipped` (`details_changed`, `address_changed`, `declined`, `contact_blocked`, `no_email`, `activity_closed`, `activity_past`, `sender_forbidden`, `guest_removed`) and sends no email.
- **Claim before I/O (at-most-once on ambiguous failure).** Before calling the mail transport, the worker transitions the attempt from `queued` to `unconfirmed` in its own transaction with a stable `Message-ID` and `X-Bilibi-Reference: activity.invitation:<attempt_id>`. On acceptance it records `sent`, `invite_sent_at`, `invite_sent_for_at`, and `invite_sent_email`. Known temporary errors (4xx / connect / DNS) reset the attempt to `queued` and retry; permanent errors (5xx / mail unconfigured) record `failed`; ambiguous errors (timeout / EOF / worker crash after claim) remain `unconfirmed` rather than blindly resending.
- **Bounces.** `core/activity` contributes a `base/mail` delivery observer (`activity.invitation`). A bounce reported through `DeliveryReports::report` marks the matching `sent`/`unconfirmed` attempt `bounced`, audits under `activity-mail-monitor`, and notifies the sender in the bell (`core.activity.invitation_bounced`).
- **Guest reminders respect the sent address.** Guest reminder emails compare a person guest's live email against `invite_sent_email` and skip if the contact's address changed since the invitation was sent.
- **Reading status.** `core.activity.get` includes `latest_invitation` on each guest, and `core.activity.invitation_send` (`send_id`) returns per-status counts and every attempt of a send. On `/activities/{id}`, each guest displays their truthful status (`Invitation email sent`, `Notified in bell`, `Email queued`, `Send unconfirmed`, `Email failed`, `Email bounced`, or `Skipped`) with inline **Retry**, **Resend**, or **Review & send** recovery actions. Earlier confirmed acceptance remains visible if a later resend is queued, cancelled, or fails.
- **Queue settlement.** When a queued invitation job is cancelled or exhausts retries, `InvitesEnded` marks any still-`queued` attempts `failed` (`job_cancelled` / `retries_exhausted`) and restores unsettled `invited_at` to `invite_sent_for_at` under `activity-mail-monitor`.

### Create a person from a guest

**An email-address guest with no Core person can become one.** On the activity page (and `core.activity.create_person_guest`) an address guest shows **Create person** when the reader may create people and no person has that address. The dialog asks the name; the person gets the address as their email. In one transaction the guest row points at the new person instead of the address, keeping its answer, invitation and reminders. Refused when a person already has the address (pick them instead) or the reader may not create people.

### Invitation gates (`core/activity.invitation_gates`)

A Domain that keeps contact rules (consent, suppressions) contributes an `InvitationGate`. Core never names the Domain. The same gates decide the guest reminder emails ([Reminders](#reminders)).

| Field | Called | Answers |
| --- | --- | --- |
| `may_ask(client, scope)` | By Send invites when anyone is to be emailed | Whether the sender may ask this gate. `false` refuses Send invites (`Forbidden`) |
| `allow(tx, scope, invitee, key)` | By the worker, as the sender, per guest | Whether `Invitee { person, email }` may be emailed now. The gate may log in `tx`. `key` is the same for every retry of one invitation to one guest. `Invalid`, `Forbidden` or `NotFound` skips the guest; any other error retries the job |

With no gate contributed, every usable address is emailed.

Invitations and reminders are required mail, so a gate that stops them at a hard bounce or a complaint asks Core Consent's `suppressed_on` (`core.consent.check`) in `allow` on `tx.sql()`, and checks that key in `may_ask`. It does not read the Suppressions list (`suppressions_on` needs the administrative `core.consent.suppressions.view`, which organizers lack) or ask `check` (which also asks purpose consent). See [Core Consent](../consent/README.md#suppression-only-check).

## Events

`core/activity.happened`, version 2, recorded in the write's transaction when a **shared** activity has happened: a held call or meeting, a completed task, a note. It is recorded once per change that makes it so: created that way, closed, or shared after it happened; and again by `repoint` for each moved one. Private activities are never announced.

Version 2 adds `tags`. It keeps `kind` and `happened` from version 1 (both now derived from the tags) until every version 1 reader has moved, so a subscriber's handler keeps working once it lists `[1, 2]`. A subscriber that lists only version 1 is refused at boot until it adds version 2 to its `On` (`apps/base/events/README.md`).

| Payload | Meaning |
| --- | --- |
| `activity` | Activity id |
| `tags` | The event's tag codes, in order (version 2) |
| `kind` | `call`, `meeting`, `task`, `note`: the shape the tags make (kept for version 1 readers) |
| `happened` | `call.logged`, `meeting.held`, `task.completed`, `note.added` (kept for version 1 readers) |
| `occurred_at` | The start of a call or meeting, when a task was completed, when a note was written (UTC, never ahead of now) |
| `related` | `{kind, id}` or `null` |
| `people` | Person ids of the person guests |
| `reason` | `happened`, or `repointed` with `from: {kind, id}` (the activity's `related` is now the target) |

The subject is `core.activity.activity:<id>` and the key `<id>:<version>`. The payload never carries the subject line or any text, because subscribers may show it to people who cannot open the activity.

## Contributions

- Step-up: `core.activity.feed_key.create`.
- Capabilities: `core.activity.view`, `core.activity.manage`, `core.activity.all.view`, `core.activity.all.manage`, `core.activity.feed.manage` (revoke anyone's feed key), `core.activity.mail.settle` (held only by the `activity-mail-monitor` principal; [Invitations](#invitations)). The `tenant_owner` and `staff` roles get `view` and `manage` only.
- Settings (Settings › Activities, tenant): `core.activity.reminder_minutes`, `core.activity.reminder_email`, `core.activity.imminent_hours`. Personal (user scope, set in My settings › Calendar): `core.activity.diary_sharing`, `core.activity.default_reminder_minutes`, `core.activity.default_reminder_email`.
- Schedule `core/activity.reminders` and its Queue worker `core/activity-reminders`; Queue workers `core/activity-invites` and `core/activity-guest-reminders`.
- Registry `core/activity.invitation_gates` (declared here; Domains contribute).
- Public link and credential path `/feeds/activities/{token}` (service `core/activity.feed`); page `/settings/calendar-feed`, a tab of My settings.
- Uses `core/work_calendar` (default calendar and resolved days) for "working days only" and the calendar's day marks.
- Record kind `core.activity.activity` (page `/activities/{id}`); holder table `activities`.
- Menu item Calendar under Core.
- Panels:

| Embed | Context | Path the host passes |
| --- | --- | --- |
| `core/activity.company` | `Record { kind: "core/company" }` | `panel`, `company_id` |
| `core/activity.person` | `Record { kind: "core/person" }`: related to the person, or where they are a guest | `panel`, `person_id` |
| `core/activity.record` | `Record { kind: "*" }`, slot `record.activities` | `panel`, and the record's `base/records` `kind` and `id` |

Web [places the generic panel](../../../docs/live-pages.md#server-declared-panels-and-background-updates) on registered Domain records. Other record pages can place `core/activity.record` with their own kind and ID. The panel checks the record with `base/records.check` before it reads.

## Agent operations

`core.activity.create` of a call (`tags: ["call"]`) takes only a title and direction: with `status` omitted it is `held`, and omitted `starts_at`/`ends_at` become the last 15 minutes (one given time anchors the other; the end defaulted from a past start is never after now). The plan and the review card fill these times, to the minute, and commit never does: send the operations the plan returned (`bilibi-axi commit <ref>` does). A planned call still gives both times. Reads `core.activity.list` (with `from` and `to` a calendar range of up to 500, with `series_id` one series) and `core.activity.get` (with guests and their ids, and the series rule). Reviewed writes `core.activity.create` (task, call, meeting or note by its tag, with an optional `repeat`), `.update`, `.close`, `.add_guest`, `.create_person_guest`, `.remove_guest`, `.respond` (declares `view`: a guest answers for themselves), `.send_invites` (optional `guest_ids`, bound by `reviewed` fingerprints), `.delete`, `.update_series` and `.delete_series` (`apply`: `following` or `all`), `.set_reminder_defaults`, `.create_feed_key` and `.revoke_feed_key`; and the reads `core.activity.prepare_invites`, `core.activity.invitation_send`, `core.activity.reminder_defaults` and `core.activity.feed_key`. Guide `core.activity`. References are `{kind, id}`; reads add `label` and `path`. Pages and panels call the same write contracts.

See [Diary availability](#diary-availability) for `core.activity.availability` and `core.activity.set_diary_sharing`.

## Migrations

`core-activity-001-activities`, `core-activity-002-invitations` (`invite_sent_at` on guests), `core-activity-003-series` (`core_activity_series`, `series_id` and `series_index`), `core-activity-004-reminders` (`reminder_minutes`, `reminder_email` and `reminders_sent` on activities, `core_activity_guest_reminders`), `core-activity-005-calendar-feeds` (`core_activity_feed_keys`, one row per person, removed with the account), `core-activity-006` to `core-activity-012`, `core-activity-013-uniform-events` (each activity's `kind` becomes its one shape tag row, then the column and its per-kind checks go; generic checks and the reminder/To do indexes replace them; a free tag already named `call`, `meeting`, `task` or `note` moves to `<code>-tag` with its label, so no row changes what it is; proven by `examples/uniform-events-migration-walkthrough.rs`), `core-activity-014-filed-by-principal` (`filed_by_principal`: the system principal that filed the activity, empty for a person's; open activities get it from the audited creation, and one whose audit rows are gone stays empty). Migration `core-activity-016-invitation-send-request` adds the request timestamp for newly recorded sends and preserves the existing acceptance and invitation times.

## How to try it

1. `./bilibi start`, sign in as `ai@agent.my`.
2. Open **Core › Calendar** and choose **New task**: pick a related record, set a due time a few minutes ahead. The bell's **To do** tab lists it at once, before any schedule has run.
3. Activity reminders run as installed. If someone disabled or paused them, enable and resume **Activity reminders** on System › Schedule; a tenant administrator can withdraw scheduled work on Administration › Security › Access › Automation access.
4. When the reminder comes due, the assignee gets a new bell notification linking the activity, and an email too if email reminders are on. The row was already in To do; it opens the related record.
5. Choose **New meeting**, set **Repeats** to **Weekly**, select two days in **On**, set **Ends** to **After a number of times**, enter 6 in **Times**, and save: the record page says how it repeats, **See all** lists the six, and **Change series** moves the later ones to another hour. The **Calendar** view shows them on the week, and dragging one moves only it.
6. For a meeting, choose **New meeting**, set a time a few minutes ahead and save. On its page add a person or an email address as a guest, then **Send invites**: the email lands in the development mailbox (`.local/mailbox`) and a colleague guest gets the invitation in the bell, answers it on the page, and sees the meeting in To do.
7. In **My settings › Calendar**, under **Reminders for new activities**, pick "1 hour and 10 minutes before" and email on, and save. A meeting you create now starts with them; on its page, **Reminders** and **Email reminders** change them in place. Add an email-address guest, **Send invites**, then **Create person** on that guest to turn the address into a person. The sweep runs as installed: the next sweep reminds the assignee and emails the guest.

## Follow-up operations offered by record owners

`FollowUp` is the shared reviewed handler for a Domain's source-bound follow-up task operation. The Domain fixes its record kind and supplies `FollowUpCheck`, which authorizes the source read and follow-up capability, locks its writable company before its record, checks the expected revision and permits only the intended source status. Register the handler as an operation owned by that Domain, with `FollowUp::input` as its closed schema; its Watchers `Action` declares `approval_capabilities: &[bilibi_activity::MANAGE]` so a human cannot approve or re-enable task creation they could not perform themselves; Watchers binds `record_id` and `expected_revision`, and an approved watcher fixes `assignee_user_id` and `title`. The assignee must work in the record’s company, by a desk there or by All desks. Never pass the event publisher's account as authority. The handler is eligible for watcher scripts because it creates only a private task and disables email reminders. The mounted Commerce walkthrough exercises both a direct watcher and a scripted watcher against this handler.

Core proves the recipient is a live staff account working in the source company (by an explicit desk or All desks), on the caller's connection. For a person, the source must be their selected workplace and `core.activity.manage` applies. For a named principal, `core.activity.system.create` applies and `create_system_task` (or `create_system_event`/`create_system_call` for another shape) creates a private activity for the configured recipient. The audit actor remains the principal; the recipient is the activity's creator and assignee. Core offers the system-create key to `watchers` as a bound, never as a role. The principal holds it as installed, and a tenant can deny it on Automation access.

The task contains only the approved title and a fixed-kind source reference; it copies no source facts, adds no guests, shares with nobody else and sends no email. A recipient who cannot read the source cannot use its link to gain access. The existing Activities list, record page, history and deletion handle the task.

Source events may have one part per line. Within a tenant, a SHA-256 `followup_watcher_key` binds a task to the opaque `Watchers::action_identity`, source kind and source ID. The [Watchers identity contract](../../base/watchers/README.md#offering-a-trigger-and-an-action) defines the identity and multipart trigger binding. Parts of the same logical source event share a task for that action, including replay after deletion. Distinct watchers, action positions and logical events create independent tasks. The live source revision is checked only as a write fence; a header amendment between parts does not create another task. Manual requests always create a new task, including after deletion. The source owner's locks serialize creation and the database unique key is the backstop.
