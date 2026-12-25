# ADR 50: People choose where their notifications reach them, and any module can add a way

**Document Type:** Architecture Decision Record
**Status:** Accepted; the channel contract, the email channel and the settings page are built. Sending an alert from an AI bot is not.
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
| When is it sent? | One queued job for each person and channel, in the transaction that records the notification. It retries for about an hour. |
| What stops it? | The notification was read, the channel was turned off, the account can no longer sign in, or the module is not installed. |
| What if it cannot arrive? | The person's settings say so until one arrives. The bell has the notification either way. |
| Who does the work run as? | The system principal `notification-delivery`. An Extension offers it the one capability that reads its own token. |

**Nobody gets two emails about one thing.** A module that sends its own fuller message marks the notice `settled("email")`. When that message is optional, the module also sends it to a person who turned email on (`NotificationBoundary::chose`). Approvals and activity reminders do this.

**The contract fits WhatsApp and Telegram without a change.** Both need the person to connect first (`Reach::SetUp` with the Extension's own page), an operator's token (an encrypted setting offered to the principal), an HTTP call (`base/integration`), waiting when the service limits calls (`Delivery::Retry`), and stopping when the person blocks the sender (`Delivery::Refused`). A title and a link also fit a pre-approved WhatsApp template. The walkthrough `notification-channels-walkthrough` runs a stand-in Extension through all of this.

## Rejected alternatives

- **WhatsApp and Telegram in Core.** Each vendor's rules and prices change, and most installations need neither.
- **Base Events as the way out.** An event is a business fact with subscribers per tenant. Where one person wants to be told is that person's setting.
- **A channel chosen for each kind of notification.** More to decide before anything works. The table can gain a kind later without a new contract.
- **An administrator's default channel.** It would send people's notifications to a place they did not choose.
- **The body in the message.** It can hold names, amounts and reasons that belong behind a sign-in.
- **Sending inside the transaction, or in memory after it.** The first makes a business write wait for a mail server. The second loses the message on a restart.
- **Folding the approval and reminder emails into the email channel.** They say more, a tenant can edit their wording, and people already have settings for them.

## Consequences

- A module that calls `notify` needs no change to reach every channel, now and later.
- A message can arrive twice when a process stops between sending and recording. The key lets a service drop the second.
- A notice for the installation owner in another tenant (a 2FA reset request) stays on the bell and its own email, because a job belongs to one tenant.
- Customers read their notifications on the portal and have no channels yet.
- An AI bot can already read notifications and to-dos and message its person outside Bilibi. An operation that lets it send an alert through these channels comes next.

## Revisit when

- People ask to send only some kinds of notifications to a channel, or to be left alone at certain hours.
- A channel needs answers to come back, such as approving from a chat.
- Customers ask for channels on the portal.
