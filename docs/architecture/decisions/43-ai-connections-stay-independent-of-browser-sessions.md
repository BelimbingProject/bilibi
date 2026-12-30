# AI connections stay independent of browser sessions

**Document Type:** Architecture decision record
**Status:** Accepted; implemented
**Agents:** antigravity/gemini-4-neon-medium (author), codex/gpt-daybreak-blue-high (amendment), claude-code/claude-fable-5-2 (a replacement keeps the lowered permission; an ended connection stops its jobs)
**Scope:** OAuth agent connections, token renewal and browser sessions
**Last Updated:** 2026-12-30

## Context

[ADR 21](./21-ai-connections-need-live-session-switch.md) chained every AI connection to the exact browser session that approved it (`enabled_session_id`) without counting AI activity as browser activity. In addition, access tokens expired every hour and single-use refresh token rotation permanently revoked the whole connection (`security_event`) if a refresh token was presented again more than 10 seconds later.

In real adopter onboarding, both rules caused constant re-authentication loops across AI providers: working in an AI client without clicking in Bilibi let the browser session idle out (`403 ai_session_ended`), and normal multi-worker or retried renewals tripped refresh-token revocation. Both blocks created severe friction without stopping a real security risk that explicit switches, revocation, tenant shutoff, permission levels and 2FA do not already cover.

## Decision

1. **Decouple AI connections from browser sessions.** Approving an AI connection turns it on (`enabled = true`). It remains active until the owner switches it off, revokes it, turns off tenant AI Connect, resets their password, or has their account disabled. Browser idle expiry, signing out of a browser tab, or switching devices does not interrupt AI connections, and `403 ai_session_ended` is retired. Tenant-bound and tenant-SSO connections remain strictly bound to their approving tenant and are never upgraded to portable authority after the browser session ends. A connection keeps the company account link the person was signed in with when they approved it (`sign_in_link_id`), so a company that requires its own sign-in holds the connection to it without the browser session.
2. **Make token renewal resilient across all AI providers.** Access tokens last 24 hours (`ACCESS_TOKEN_SECONDS = 86_400`), and refresh tokens use bounded idempotent rotation with a one-minute grace window (`REFRESH_REUSE_GRACE_SECONDS = 60`): the first refresh rotates the token and seals the successor pair for one minute so retries or concurrent worker renewals return the same successor pair idempotently, while replays after one minute revoke the connection (`security_event`). A copy replayed by the same party gains nothing the first renewal did not already give that party. A different party holding a copy receives the same successor pair.
3. **Default new connections to `Full access` (up to the user's role cap) and make `STEP_UP_PERMISSION` opt-in (`.off_by_default()`).** The user's own RBAC/authorization, Bilibi's 2FA requirements on sensitive actions, full audit trails, and bulk undo still apply. Users or tenant administrators who want per-write browser reviews can still lower a connection or cap a role to `Ask before saving` without trapping new adopters in constant approval prompts. A connection approved to replace existing ones starts at the lowest permission of those it replaces: connecting again is no way to raise what the person lowered ([ADR 37](./37-save-without-asking-on-ai-connections.md)), and the consent page states that permission.
4. **Keep real guardrails.** Per-connection On/Off switches, Revoke, per-tenant AI Connect switch (`agent_access.enabled`), role permission caps, bounded refresh-token rotation with replay revocation, tenant-SSO isolation, and 2FA step-up for sensitive actions remain enforced. Switching a connection off or revoking it stops the background jobs it started as the tenant switch does for a tenant: each worker's `OnAiTenantOff` policy holds or cancels them, in every tenant the connection worked in, and a person resumes held work in the browser ([Queue](../../../apps/base/queue/README.md)).

## Rejected alternatives

- **Chaining AI connections to a live browser session (ADR 21):** Rejected because it punishes users for actually working in their AI client instead of keeping a browser tab active, and mobile/desktop browsers routinely drop sessions.
- **Hair-trigger refresh-token replay revocation (10-second grace window):** Rejected because cloud AI worker pools, local multi-process clients and normal network retries can exceed 10 seconds and permanently break healthy connections. A one-minute window (`60` seconds) keeps token rotation and replay detection intact while covering measured concurrent renewals.
- **Infinite static refresh tokens:** Rejected because a copied refresh token would never rotate away and late replay would not trigger a security event.
- **Provider-specific auth workarounds:** Rejected because Bilibi must work reliably with all leading providers (OpenAI, Anthropic, Google, Meta, Grok and local LLMs) through one standard, resilient OAuth/MCP contract.

## Consequences

- AI sessions no longer break mid-work due to browser idle timeouts or refresh retries.
- Do not re-couple AI connections to browser cookie sessions.
- The setup prompt in `apps/core/agent` drops `ai_session_ended` and refresh-revocation recovery boilerplate.

## Revisit when

A concrete threat model or incident shows that explicit per-connection switches, revocation, tenant shutoff, password-reset revocation and 2FA step-up are insufficient without browser-session coupling.
