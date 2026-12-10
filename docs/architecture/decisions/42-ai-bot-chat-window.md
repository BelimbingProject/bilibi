# ADR 42: The AI bot chat is a page in the workspace

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** grok-build/grok-4.7-high (author)
**Scope:** The chat window for a person's own AI bot, and the bot showing a page in that workspace
**Last Updated:** 2026-12-08

## Decision

Owner decision, Kiat Siong Ng, 8 Dec 2026 (fix-list item 34). The index rule marks a built decision **Accepted; implemented**.

The chat with a person's own AI bot is an ordinary Bilibi page: `/ai/chat` and `/ai/chat/{id}`. The page shows the conversation, the bot's open review cards, Show links, and the prompt for the AI bot. Whether a bot is Listening stays with the connection work, not this window. The page works opened alone, including on a phone and in a new tab.

Clicking the AI tag opens `/workspace` with the current page in the main tile and the chat page in a tile beside it. The existing tile keeps about two thirds of the width, so the chat tile is narrower and reads as a side panel. When the workspace is already open, the click adds the chat tile, or focuses the chat tile that is already there. On the chat page opened alone, and when the person cannot open AI Chat, the click still opens the AI tag panel. The prompt stays in that panel and, folded, on the chat page.

A page with unsaved field changes asks before that click leaves it. The dialog reuses **Discard changes** and **Cancel**. The shared confirm dialog is rendered open by the server, so this warning is a shell dialog the page shows only after the person clicks.

The bot shows a page with the read operation `core.agent.chat.show` (capability `agent.chat.view`, API and MCP only). It uses the same operation path as every other bot read: the capability check, the exchange log as the history, and no separate endpoint. Showing a page does not open a review card.

The operation has these guardrails, all required:

- The bot moves the main tile only when the person asked to be shown a page. `place` `main` requires `message_id`, the id of a staff chat message on this connection from the last 15 minutes, and that id is used once. The server cannot judge the sentence. The prompt tells the bot the rule. Otherwise the bot uses `place` `link` (a **Show** link in the chat) or `place` `tile` (a new tile). When the only open tile is the chat, `place` `main` opens a new tile instead of replacing the chat.
- One Back step returns the person to the previous page. The workspace pushes one address entry for the move. The frame replaces its own address, so the frame adds no history of its own. Back reconciles the tree by path and restores the previous page in the main tile.
- Each tile checks the viewer's access when it loads, and the workspace checks again when it applies the move. The operation checks the same route access first and refuses a page the person cannot open. The bot cannot show a page the person cannot open.
- The target is the workspace where the chat tile is open. When none is open, the answer is success with `shown` false and `reason` `no_chat_window`. It is not an error, and the bot does not retry in a loop.
- The path is a same-origin Bilibi page. Another site, `/workspace`, and a path that cannot be a tile are refused.

## Context

[ADR 01](./01-agent-first-operations.md) states that the harness runs the model and that Bilibi runs no model, except simple one-shot calls through configured providers ([ADR 34](./34-one-shot-model-calls-through-configured-providers.md)). Bilibi runs no AI harness of its own. People talk to their own AI bot. Bilibi offers a thin window into that bot. The bot connects through MCP.

[ADR 40](./40-ai-chat-is-transport-not-operation-contract.md) keeps chat messages as transport (`chat_next`, `chat_reply`), not as an operation contract, so a reply does not open a review card and message text stays out of Audit. Showing a page is a different act: it changes which page the person is looking at, it carries no message text, and it belongs on the operation path so the capability check and the exchange log apply. ADR 40 is amended to say so, so it is not read as forbidding this operation.

The tiled workspace already shows several pages side by side, resizes, closes, restores from the address, and on a phone shows one tile with a tab strip. The chat window uses that, instead of a second layout system.

## Consequences

- `core/agent` depends on `base/tiling`. Tiling does not depend on the agent. The show-page registry lives in tiling because the workspace page is the thing that moves.
- The registry is process-local, the same limit as other live wakes. One person has one current workspace: the latest tab that mounted `/workspace`. A workspace on another process is not a target. The answer is `no_chat_window`.
- The bot's move replaces the main tile even when that tile has unsaved field changes. The person's request to be shown the page is the confirmation. The Discard changes dialog covers only the jump into the workspace from a page that is not already a tile.
- Review cards stay on the chat page. The review route is not a tile, so the chat tile is not navigated to it.

## Rejected alternatives

- **A separate slide-in side panel.** It would duplicate tiling's resize, close, layout and phone behaviour.
- **A full chat page only.** The person cannot see their work and the chat together.
- **Not now.**

## Revisit

Revisit if adopters find the jump into the workspace confusing, or if tiling changes.
