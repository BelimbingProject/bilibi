# ADR 50: People choose where their notifications reach them, and any module can add a way

**Document Type:** Architecture Decision Record
**Status:** Accepted and built: the channel contract, the email channel, the settings page and alerts from an AI bot.
**Agents:** claude-code/opus-5.6 (author)
**Scope:** How a notification leaves Bilibi, who decides that, and what a module that adds a messaging app must provide
**Last Updated:** 2026-12-25

## Context

A notification reached the bell and nothing else, so a person had to be in Bilibi to learn that something needed them. Approvals, activity reminders and 2FA notices each sent their own email under their own setting, and everything else sent none. People work in different places: email, WhatsApp, Telegram, a company's own app, an AI bot. We cannot name them all in advance, and adding each one to Core would tie Bilibi to vendors.

## Decision

**The person chooses. The bell always has everything; each channel they turn on gets the title and a link too.**

| Question | Answer |
| --- | --- |
| What is a channel? | A `Channel` in `base/notifications`: a key, a name, where it reaches this person (`reach`), and handing over one message (`send`). |
| Who provides one? | Any module, from its service factory (`NotificationBoundary::register_channel`). Core User provides email. A messaging app is an Extension. |
| Who decides? | Each person, for each channel, on **My settings → Notifications** or through their AI bot. One, several or none. Nobody chooses for them, and an administrator acting as them cannot. |
| What if they choose nothing? | Nothing changes. |
| What does a channel receive? | The title, a full link and a key that is the same on every attempt. Never the body: other services and lock screens are not Bilibi. |
| When is it sent? | One queued job for each person and channel, in the transaction that records the notification. It retries for about an hour, and holds only ids and a short kind. |
| What stops it? | The notification was read, the channel was turned off, the account can no longer sign in, or the module is not installed. An owner's own email also goes to someone who read the notification. A 2FA reset is a security email: it also goes to an account that can no longer sign in, unless that account was erased. |
| What if it cannot arrive? | The person's settings say so until one arrives. The bell has the notification either way. |
| Who does the work run as? | The system principal `notification-delivery`. An Extension offers it the one capability that reads its own token. |
| What does a tenant's deny stop? | Denying it `core.user.notification.deliver` stops only the channels people turned on. Approval, reminder and security emails run on `core.user.notice-email.deliver` and still go. Nothing is queued for what is denied. |

**Nobody gets two emails about one thing, and an owner's email is as reliable as a channel's.** A module with a fuller message of its own marks the notice `email(kind, record)` and registers the writer of that kind (`NotificationBoundary::register_email`). Its job takes the place of the email channel's: it is queued and retried the same way, and reports a failure on the settings page of a person who turned email on. The writer reads the record again when the job runs, so nothing is sent about something no longer open or theirs. When the email is optional, the writer also sends it to a person who turned email on (`NotificationBoundary::chose`). Approvals, activity reminders and 2FA notices do this.

**The contract fits WhatsApp and Telegram without a change.** Both need the person to connect first (`Reach::SetUp` with the Extension's own page), an operator's token (an encrypted setting offered to the principal), an HTTP call (`base/integration`), waiting when the service limits calls (`Delivery::Retry`), and stopping when the person blocks the sender (`Delivery::Refused`). A title and a link also fit a pre-approved WhatsApp template. The walkthrough `notification-channels-walkthrough` runs a stand-in Extension through all of this.

**An AI bot sends an alert through the same channels.** An alert is an ordinary notification, so the recipient's choices decide where it goes and the bot never learns them.

| Question | Answer |
| --- | --- |
| To its own person? | Any AI connection may, with no approval at any level. It is telling its person something, not acting on anyone else, and waiting for that person's approval would hold back the alert meant to reach them while they are away. |
| To a colleague? | With `core.user.notification.send`. The Staff role holds it, because telling a colleague something is everyday work; an administrator can deny it to a person. The title starts with the sender's name, so nobody can pose as someone else. |
| How many? | A tenant setting, 60 an hour for each sender by default, so a bot in a loop cannot flood anyone. |
| Whose data is a sent alert? | A sent alert is the recipient's record, so it is exported, kept and erased with the recipient's notifications, not the sender's. |
| What can an AI read? | Its own person's notifications. A title and link are given only for one about a record the connection may open, checked by the record's owner. The longer message stays on the page, as it does for every channel. |

## Rejected alternatives

- **One alert operation for both.** Its permission would depend on what is sent, so an AI could not tell beforehand whether it may.
- **WhatsApp and Telegram in Core.** Each vendor's rules and prices change, and most installations need neither.
- **Base Events as the way out.** An event is a business fact with subscribers per tenant. Where one person wants to be told is that person's setting.
- **A channel chosen for each kind of notification.** More to decide before anything works. The table can gain a kind later without a new contract.
- **An administrator's default channel.** It would send people's notifications to a place they did not choose.
- **The body in the message.** It can hold names, amounts and reasons that belong behind a sign-in.
- **Sending inside the transaction, or in memory after it.** The first makes a business write wait for a mail server. The second loses the message on a restart.
- **Folding the approval and reminder emails into the email channel.** They say more, a tenant can edit their wording, and people already have settings for them. Only their sending is shared.

## Consequences

- A module that calls `notify` needs no change to reach every channel, now and later.
- A message can arrive twice when a process stops between sending and recording. The key lets a service drop the second.
- A notice for the installation owner in another tenant (a 2FA reset request) stays on the bell and its own email, because a job belongs to one tenant. That one email is sent once after the write, without retries or a failure on the settings page. So is a 2FA reset email where no job could run: the tenant is suspended or denied the delivery principal `core.user.notice-email.deliver`.
- Customers read their notifications on the portal and have no channels yet.
- A notification that opens no record page, such as a finished import or an alert with no path, reaches an AI connection with no title.
- While a company is left out of a connection for its own sign-in, it gets no title or link at all. Record owners' read checks do not ask for that sign-in, so access to a record cannot be shown.

## Revisit when

- People ask to send only some kinds of notifications to a channel, or to be left alone at certain hours.
- A channel needs answers to come back, such as approving from a chat.
- Customers ask for channels on the portal.
