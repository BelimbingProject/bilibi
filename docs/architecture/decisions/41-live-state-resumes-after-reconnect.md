# ADR 41: A reconnect resumes the live state its page mounted

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** pi/subq-savant-1.4-high (author)
**Scope:** Live page state across a dropped socket (`apps/web/src/live.rs`, `apps/base/ui/assets/live.js`)
**Last Updated:** 2026-12-09

## Context

A live page keeps its state on the server: which dialog is open, the values typed into it, a list's columns, a panel's draft. The browser held that state only as rendered HTML. A dropped socket remounted the page's address on a new socket, and a fresh mount began with empty state, so an event-opened dialog vanished and its typed input was lost; keeping the dialog in the browser alone (tried in #1233) left the server state not knowing it was open, so saving discarded the input, while dialogs the page had closed stayed open.

## Decision

**The server keeps the mounted page state for a short while and a reconnect resumes it.**

1. The browser names its page instance (`resume`) on each mount intent. The name is random and lives only in that page's memory, so a reload starts fresh and two tabs never share one.
2. When a socket ends, Web stores the page, its panels, its address and its dialog/draft state under the session's stored id and that name, unless the session ended, the page was cleared, or a step-up prompt was mounted. The store is bounded (32 pages, two minutes) and is forgotten when the session ends.
3. A mount resumes a kept page only when its path, browser address, identity (tenant, company, account, impersonation and CSRF proof) and framing all match. A mismatch mounts normally. Taking an entry removes it, so one socket resumes it.
4. Each mount carries a sequence. A newer socket claims the page instance: it asks the older socket to hand over and waits (briefly) for its final save, so a socket that has not noticed its drop cannot save late over newer state. A save older than the newest claim is refused.
5. The page state is authoritative after the resume: a dialog the page closed stays closed, and one it kept comes back with its values. The browser holds the open dialogs' typed values by target while the mount reply patches the page, then sends them once that target's reply is in and only into a dialog the server kept open, so a change that was in flight at the drop also reaches the server state.

## Consequences

- Owners need no new code: an open dialog and its draft are ordinary mounted state and come back with it.
- Resumable uploads keep their staging files and entries across the reconnect, and their existing re-announcement continues from the staged bytes.
- The handover wait is bounded (two seconds) and runs on the reconnect only; a stuck older socket is superseded rather than resumed.
- Subscriptions are aborted with the old socket and created again on the resumed one.
- State is held in memory after the person's last action, so the bound is deliberately small and short; a page larger than the upload budget's share is not kept.

## Rejected alternatives

- **Keep dialogs only in the browser DOM (the #1233 attempt):** the server state does not know a dialog is open, so a save discards the input, and a dialog the page closed stays open.
- **Put the dialog and its values in the address:** typed text would enter history, logs and shared links, and could exceed the address limit.
- **Persist the state in PostgreSQL or on disk:** a dialog draft is transport state of one open page, not a record; it would need retention, personal-data handling and cleanup for a two-minute life.
