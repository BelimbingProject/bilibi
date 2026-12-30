# Notifications and to-dos

**Use it for:** telling people something happened (the bell, and the email or messaging app they chose) and putting work on their To do list.

**Not for:** a notifications table, inbox or bell of your own, or a message to a person's email or messaging app sent past their own choice.

Other modules send notifications through `NotificationBoundary`; Core User stores and delivers them after commit.

Call `notify` inside the owner's mutation transaction with a validated `Notice` and explicit recipients. The boundary records each recipient once and wakes them only after commit. Core binds the persistence adapter through `bind` at boot.

A recipient may be a customer account: the customer reads the notice on the portal's Notifications page ([Portal](../../core/portal/README.md#notifications)). Give such a notice a portal address (`/portal/...`) as its link.

`record` tells the acting account about its own write. For a named system principal it validates the title and records no self-notification, because that identity has no account or bell. Ordinary account writes retain their transactional self-notification. A system worker can still call `notify` for explicit people; empty, non-positive and ineligible recipients remain refused.

Use `NotificationBoundary::installation_owner` inside the mutation transaction when an installation-wide notice belongs in the active owner’s bell. Core User resolves the bootstrap account and checks its current standing.

## Channels

**A person can also get their notifications by email or a messaging app; a module adds a way by registering a `Channel`.** People turn channels on under **My settings → Notifications** ([Core User](../../core/user/README.md#notification-channels)). The bell always has every notification. A caller of `notify` does nothing for this. The decision is [ADR 50](../../../docs/architecture/decisions/50-people-choose-where-notifications-reach-them.md).

| `Channel` method | What it does |
| --- | --- |
| `key` | A stable, unique key such as `telegram`. People's choices are kept under it. |
| `label` | The name on the settings page. |
| `reach` | Where this reaches the person: `Ready` with the address they know, `SetUp` with a button to your own page, or `Unavailable` with a reason. Database reads only, because the page asks each time it is drawn. |
| `send` | Hands over one `Alert`: title, full link, and a key that stays the same on every attempt. Answers `Delivered`, `Retry` or `Refused`. |

- Register it in your service factory: `services.get::<NotificationBoundary>("base/notifications.sink")?.register_channel(channel)?`. Boot refuses a malformed key and a second channel under the same key.
- Keep who connected which account in your own table, on your own settings page. `send` runs as the system principal `bilibi_user::NOTIFICATION_DELIVERY`, so its scope is that principal's; `Recipient::user` is the person.
- Keep a service's token in an encrypted setting with `principal_read("your.capability")`, and offer that capability to the principal (`bilibi_authz::OfferedCapabilities`).
- Call the service through [`base/integration`](../integration/README.md), after `db.release()`.
- `Retry` when the service is busy, limiting or unreachable. `Refused` when trying again cannot help, such as a person who blocked the sender.

`apps/core/user/examples/notification-channels-walkthrough.rs` holds a complete stand-in messaging Extension to copy from.

**When you send your own email about the same thing,** do not send it yourself. Mark the notice `Notice::email(kind, record)` and register an `EmailWriter` for `kind` in your service factory (`NotificationBoundary::register_email`). Core User queues it in place of the email channel's message, so nobody gets two, and retries and reports it the same way.

- The job holds only the recipient, `kind` and `record`: never a title, name, address, body or secret. A `kind` is a key such as `activity_reminder`; `record` is a positive id.
- `write` reads the record again and returns the `Letter`, or `None` when the recipient no longer wants it or the thing is no longer open or theirs. An account that can no longer sign in is stopped before it, except for Core User's 2FA reset emails.
- If your email is optional, also write it for a person who turned email on: ask `NotificationBoundary::chose(client, tenant, user, EMAIL)`.
- A recipient in another tenant than the write gets no job.

## To-do sources

**Register one source per kind of work.** The bell, My work and `core.user.todo.list` call `NotificationBoundary::todos`. The owner reads live work, decides who may see it and supplies the next action. Opening the bell and marking a notification read never complete work.

In the service factory call `NotificationBoundary::register_todos` with a `TodoSource`. Give it a unique stable `key` such as `core.activity`, a short `label` and one `role`.

| Role | What belongs here | Example |
| --- | --- | --- |
| `Decide` | A decision this reader may make now | [Workflow approvals](../workflow/src/approval_reads.rs) |
| `Do` | The reader's own work | [Activities](../../core/activity/src/reminders.rs) |

### Read the work

`TodoSource::read` receives the request's database unit, sealed scope and `TodoQuery`. Return a [TodoBatch](src/todos.rs).

- Recheck the caller's permissions and record eligibility. Apply `company_id` and `since` (inclusive UTC instant: an approval's current stage started, or other work was created) before counting or limiting. A company filter excludes account-wide work. The boundary selects sources by role.
- Return an empty batch for no work, `Error::Forbidden` for no access and an error if the read fails. The AI read names denied and incomplete lists separately. The bell offers a retry for failed lists. Invalid links fail that source alone.
- For `counts_only` return just the count and `more` as cheaply as eligibility allows. Count up to 99 and set `more` whenever the scan stops early. Zero with `more` means the result is unknown.
- For the full read, give each item a title, a local record link, the record kind and ID, company if applicable, a short reason, when it began, any deadline and amount, and the proposed operation and input. Never put secrets or unmasked policy facts in the result. The operation still enforces all decisions, permissions and 2FA.
- Return the counted rows for automatic totals by currency and the earliest deadline. A list shows totals only when every item was counted and has an amount. For a larger list, return the first five in due order and set `oldest_due` yourself. With `more`, the earliest deadline describes only the rows counted.
- The boundary ranks groups by late decisions, late personal work, upcoming deadlines and undated work. Within a group, earliest deadlines come first and undated items keep the source's order (AI reviews give the newest first). The preview links to `see_all`, where the source has one, when there is more work. A source may supply `next_operation` to open its full list for an AI caller.

### Refresh after a change

Call `todos_changed` for the actor or `todos_changed_for(tx, recipients)` for other affected accounts in the owner's transaction. The bell refreshes after commit without a new notification. For a source change already committed outside that mutation boundary, call `todos_changed_now(tenant, recipients)` after commit. Opening the bell and switching tabs also refresh the list.

### Upgrade an existing source

Add `key` and `role`, accept `TodoQuery` in `read` and return `TodoBatch` in place of `TodoList`. Move the label to the source. Replace the old `overdue` flag with `due_at` and supply the record, company, reason, amount, `since` and `next` fields. Pass a query to `todos`. Use `TodoQuery::default()` for all work.
