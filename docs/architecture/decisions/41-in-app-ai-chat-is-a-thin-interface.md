# ADR 41: In-app AI chat is a thin interface; Bilibi runs no AI harness

**Document Type:** Architecture Decision Record
**Status:** Accepted (owner decision, 2026-12-08)
**Agents:** grok-build/grok-4.7-low (author), grok-build/composer (review), antigravity/gemini-4-neon-high (push delivery and plain check-in status amendment)
**Scope:** Where the thinking for in-app AI chat runs, and what Bilibi owns on that path
**Last Updated:** 2026-12-30

## Context

Staff talk to their own connected AI bots inside Bilibi. Those apps already run a harness. [ADR 01](./01-agent-first-operations.md) keeps the model in that harness. [ADR 40](./40-ai-chat-is-transport-not-operation-contract.md) keeps chat as transport (`chat_next`, `chat_reply`), not as an operation contract. [ADR 34](./34-one-shot-model-calls-through-configured-providers.md) is a separate, bounded path for one-shot calls. This record does not change that path.

The owner stated the reason first: AI is progressing very fast.

## Decision

Bilibi's in-app AI chat stays a thin interface.
Bilibi does not run an agent loop, a harness or a model of its own for that chat.
The thinking runs in the provider's harness.
Today that harness is the person's own connected AI bot, through MCP and through `chat_next` and `chat_reply` ([ADR 01](./01-agent-first-operations.md), [ADR 40](./40-ai-chat-is-transport-not-operation-contract.md)).
Bilibi's job is the tool door: one contract registry, and the AI acts as the person with exactly that person's access.

Why:

- Whatever Bilibi builds in-house can be obsolete in days.
- A thin interface gets every provider improvement for free.
- Bilibi does not custody model keys or model spend by default.
- The path works on private, NAT and DIY installs, because the AI bot needs only outbound HTTPS.
- Bilibi's security boundary stays at the contracts, not at prompt handling.

## Rejected alternatives

- **Bilibi runs the agent loop on the server and calls provider APIs.** Rejected because an in-house loop can be obsolete in days, and because Bilibi would then custody keys and spend.
- **A relay to a provider-hosted agent** (a provider API with remote MCP calling back into `/mcp`). Not rejected outright. Deferred. The relay is thin in logic, but Bilibi would own per-tenant provider keys, short-lived user tokens handed to a third party, a public callback URL and streaming. The relay cannot work on NAT or DIY installs, so the relay can only add to the own-app path. The relay cannot replace that path.

## Consequences

Always-on replies work either through an optional signed push webhook on the AI connection (the person enters its address under Chat delivery on AI Connect, [ADR 40](./40-ai-chat-is-transport-not-operation-contract.md)) or through a bot polling `chat_next`. When a connection has no push address and is not actively polling, the chat interface shows plain, non-alarming check-in copy ("Reads messages when it next checks in") with a link to open the AI app when available, instead of a warning "Not listening" badge. Connecting an app must be effortless. See the AI Connect friction work.

## Revisit when

- Providers offer a stable, standard hosted-agent API that Bilibi could relay to with little ownership.
- Adopters cannot realistically run their own AI bot.
- Bilibi needs unattended AI work that no person's app can do.
