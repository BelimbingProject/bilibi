# ADR 40: AI chat is transport, not an operation contract

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** antigravity/gemini-4-neon-medium (author), grok/4.7 (revision)
**Scope:** AI Connect Phase 2 staff-to-AI chat (`chat_next`, `chat_reply`, `/ai/chat`)
**Last Updated:** 2026-12-08

## Decision

Staff chat with their own connected AI apps is exposed as two generic transport tools on `/mcp` and `/api/v1` — `chat_next` and `chat_reply` — alongside `hello`, `review_status` and `review_outcome`, rather than as a module operation contract (`plan`/`commit`/`review_entries`). The thinking stays in the person's AI bot: Bilibi runs no agent loop for this chat ([ADR 41](./41-in-app-ai-chat-is-a-thin-interface.md)).

- Staff start conversations and send plain-text messages (up to 4,000 characters) from `/ai/chat` addressing one of their own switched-on AI apps by `@handle`, or omitting `@` to follow up with the app that last replied. AI apps cannot start conversations.
- Apps collect messages over outbound HTTPS by calling `chat_next` (which waits up to 25 seconds on a PostgreSQL `LISTEN/NOTIFY` channel while holding no pooled database connection, delivers at least once with stable IDs, and accepts `ack`) and answer one delivered message with `chat_reply`. Bilibi never opens an outbound connection to the app.
- Every business read or write the app performs in response to a chat message still goes through the existing `read`, `plan`, `commit`, `review_entries`, role caps and 2FA confirmation contracts (ADR 01, ADR 21, ADR 37). An `@handle` mention grants no authority. Showing the person a page in the workspace is not a chat message: it is the read `core.agent.chat.show` ([ADR 42](./42-ai-bot-chat-window.md)).
- Messages are bound to the tenant in which they were written. Sending to one of the person's portable apps that works in another of their tenants moves it into the tenant the message is written in, in the same transaction, so the person never switches it by hand; `chat_next` answers name that tenant (`tenant_id`, `tenant_name`). Every delivery rechecks the tenant AI Connect switch, the connection's live and switched-on state, owner identity, and working tenant; later calls carrying a message ID are refused with `tenant_moved` if the connection now works elsewhere.
- Message text stays out of Audit and the API exchange log. Messages live in `core_agent_chat_messages` as a registered personal-data store (`core/agent.chat`) subject to legal holds and a per-tenant retention setting (`agent_chat.retention_days`, default 90 days).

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
- **Bilibi calling the AI app over a webhook or open port:** breaks laptop and NAT-hosted apps (such as Claude Code and Codex) and widens the server's outbound attack surface.
- **Reusing `base/visitor`:** `base/visitor` serves unauthenticated website visitors for Domains, not authenticated staff talking to their own OAuth AI connections.
