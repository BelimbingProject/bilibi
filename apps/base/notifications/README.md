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

The bell keeps actionable work separate from unread notifications. `core.user.todo.list` gives an AI connection the same lists, so a registered source reaches both.

An owner installs a `TodoSource` through `NotificationBoundary::register_todos` in its service factory. Its `label` names the list even when the read fails. Its `read` receives the signed-in person's sealed scope and returns a bounded `TodoList`: a label, live-authorized items, their count, whether that count is a lower bound, and an optional same-origin `see_all` link. The bell never reads an owner's tables or decides its permissions. A source counts up to 99 and sets `more` when the count is a lower bound; its link opens the same eligible work. Each source must recheck its own view permission and record eligibility; a denied source returns an empty list without a link.

Workflow supplies approvals with one read of the same worklist as `/workflow/approvals`, so a bell render costs the same however many approvals wait. The read advances past hidden candidates until the list ends, 100 eligible requests have been found or its candidate budget is spent. The bell displays five rows, counts up to 99 and shows `N+` when the read stopped before the end; hidden candidates never contribute. The full page retains its cursor for later requests.

A to-do has no read flag. Opening the bell, visiting a row and marking notifications read do not complete it; only the owner's normal action can remove it. The bell refreshes when opened, when switching tabs and on notification delivery. Approval rows open their request details, where the owner's normal decision is available. A source supplies a link to its filtered list when available; the bell shows it only when the count confirms more items than the preview displays. A source that fails or returns a link that is not same-origin is logged and skipped, so the other sources and the notifications still show. `todos` returns the skipped sources' labels beside the lists, and `core.user.todo.list` reports them as `incomplete`. A completed decision calls `todos_changed` inside its transaction to refresh the acting person's bell after commit, without creating a notification. Work that adds to or removes from other people's to-dos (Core Activity creating, closing, deleting or reassigning an open activity, changing its guests, and its reminder sweep) calls `todos_changed_for(tx, recipients)` to refresh those people's bells after commit, again without a notification. A to-do item may set `overdue` so the bell can mark work that is already late.
