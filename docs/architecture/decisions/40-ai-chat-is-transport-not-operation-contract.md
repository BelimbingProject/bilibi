# ADR 40: AI chat is transport, not an operation contract

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** antigravity/gemini-4-neon-medium (author), grok/4.7 (revision), antigravity/gemini-4-neon-high (push delivery and page context amendment), claude-code/claude-fable-5-2 (who sets the push address)
**Scope:** AI Connect Phase 2 staff-to-AI chat (`chat_next`, `chat_reply`, optional signed push webhooks, `core.agent.chat.current_page`, `/ai/chat`)
**Last Updated:** 2026-12-30

## Decision

Staff chat with connected AI apps uses `chat_next` and `chat_reply` on `/mcp` and `/api/v1`. These calls handle message delivery. Proposed changes follow the [editable review contract](../../../apps/base/agent_api/README.md#editable-write-reviews). The thinking stays in the person's AI bot. See [ADR 41](./41-in-app-ai-chat-is-a-thin-interface.md).

- Staff start conversations and send plain-text messages (up to 4,000 characters) from `/ai/chat` addressing one of their own switched-on AI apps by `@handle`, or omitting `@` to follow up with the app that last replied. AI apps cannot start conversations.
- Connections may optionally configure a signed push webhook URL sealed with `BILIBI_SETTINGS_KEY`. The person enters the address, and the optional app link, under Chat delivery on `/settings/ai-connections`: sending chat messages outside Bilibi is theirs to decide. Through `core.agent.connection.set_chat_push` the connection itself keeps the stored address, rotates its secret or clears either, and is sent to that page for a new one. When configured, sending a staff message enqueues a durable `core/agent-chat-push` job that resolves and pins the host through `base/integration`'s `ConnectorPolicy`, stamps `push_dispatched_at` before releasing the database connection (so an immediate synchronous `chat_reply` is accepted without `409 undelivered_message`), and POSTs raw signed JSON bytes (`Bilibi-Event: chat.message`, `Bilibi-Delivery: <message_id>`, `Bilibi-Timestamp`, `Bilibi-Signature: v1=<HMAC-SHA256>`) with `retain_payload: false` so message text and page context never enter `base_integration_exchanges`. Transient errors (408, 429, 5xx, timeout, connect) retry with the same `message_id`; a refused address, redirect or exhausted retry ends the message as `Not delivered`, except that a saved request's message stays queued for collection via `chat_next`. Loss of access still ends delivery.
- Connections without a push address collect messages over outbound HTTPS by calling `chat_next` (which waits up to 25 seconds on a PostgreSQL `LISTEN/NOTIFY` channel while holding no pooled database connection, delivers at least once with stable IDs, and accepts `ack`) and answer one delivered message with `chat_reply`. Laptop and NAT-hosted apps keep working without opening an inbound port.
- A saved request uses the same transport as a staff message. The clock never moves a connection or attaches a page. Both delivery methods identify scheduled messages. The app can prepare a review for the person, who decides whether to save or send.
- Interactive staff messages capture sanitized, route-authorized `page_context` (`path`, `pathname`, `record_kind`, `record_id`, bounded query `filters`, `in_workspace`, and `open_tiles`) from the person's active workspace or standalone tab (never untrusted DOM text or record body), re-checked via `admit_page` against the bot's live `Scope` on both push delivery and `chat_next`. The read operation `core.agent.chat.current_page` returns the same route-authorized current-page context when a person messages their AI from outside Bilibi.
- A message is about the record on that page (`about_kind`, `about_id`), and so is each reply to it. The composer names the record before sending, and the person can leave it out, which sends the message without its page. `/ai/chat?about=<kind>:<id>` narrows the thread to that record. Names come from `base/records` with the reader's own permissions, so a record they cannot open is not named.
- Every business read or write the app performs in response to a chat message still goes through the existing `read`, `plan`, `commit`, `review_entries`, role caps and 2FA confirmation contracts (ADR 01, ADR 21, ADR 37). An `@handle` mention grants no authority. Showing the person a page in the workspace is not a chat message: it is the read `core.agent.chat.show` ([ADR 42](./42-ai-bot-chat-window.md)).
- Messages are bound to the tenant in which they were written. Sending to one of the person's portable apps that works in another of their tenants moves it into the tenant the message is written in, in the same transaction, so the person never switches it by hand; `chat_next` answers and push events name that tenant (`tenant_id`, `tenant_name`). Every delivery rechecks the tenant AI Connect switch, the connection's live and switched-on state, owner identity, and working tenant; later calls carrying a message ID are refused with `tenant_moved` if the connection now works elsewhere.
- Message text and `page_context` stay out of Audit and the API exchange log. Messages live in `core_agent_chat_messages` as a registered personal-data store (`core/agent.chat`) subject to legal holds, erasure (clearing `body`, `page_context` and the record link; messages about the person and their replies are found by that link, others by email or phone), and a per-tenant retention setting (`agent_chat.retention_days`, default 90 days).

## Context

Under ADR 01, business writes go through operation contracts so every caller gets dry-run previews, editable review cards (`review_entries`), and uniform audit records. Applying that contract to chat messages would break both usability and privacy:

- At **Ask before saving** (the default permission level for every new connection), making `chat_reply` a reviewed operation would require the staff member to open and approve a review card just to read an AI app's reply.
- Operation contracts record planned and committed inputs in review drafts and Audit, whereas chat text is conversational personal data that must stay out of Audit and exchange logs and expire under retention.
- Long-polling for incoming messages (`chat_next`) is a transport wait like `review_status`, not a business read over a Grid table.

## Consequences

- `base/agent_api` defines the `ChatTransport` boundary and lists `chat_next` and `chat_reply` in `GENERIC_TOOLS`, keeping `base/agent_api` free of any dependency on `core/agent`.
- `core/agent` owns connection handles, chat storage, shutoff cancellation, rate/queue limits, personal-data handling, and retention.
- Turning off a connection, revoking it, ending its browser session, moving it to another tenant, or turning off tenant AI Connect marks queued and delivered-but-unacknowledged messages `Not delivered` with a reason and wakes waiting `chat_next` calls immediately via PostgreSQL `NOTIFY`. Acknowledged messages stay.
- Chat remains thin and transport-only: WebSockets can be added later as a faster delivery channel without changing addressing, tenant binding, or security boundaries.

## Rejected alternatives

- **Modeling `chat_reply` as a `SafeWrite` operation contract:** unusable at Ask before saving because every reply would trigger a review card, and would leak message text into review receipts and Audit.
- **Requiring webhooks for every AI app:** breaks laptop and NAT-hosted apps (such as Claude Code and Codex), so push webhooks are strictly optional per connection while `chat_next` polling stays the fallback and SSRF is bounded by `base/integration`'s `ConnectorPolicy` and pinned delivery with redirects disabled.
- **Reusing `base/visitor`:** `base/visitor` serves unauthenticated website visitors for Domains, not authenticated staff talking to their own OAuth AI connections.
