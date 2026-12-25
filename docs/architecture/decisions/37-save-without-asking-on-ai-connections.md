# ADR 37: Per-connection AI Connect permissions and browser 2FA links

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** antigravity/gemini-4-neon-high (author), antigravity/claude-opus-5.5-medium (author, live proof fixes), Codex/gpt-daybreak-blue-latest/high (permissions revision), claude-code/claude-sonnet-5-5 (ADR 43 amendment)
**Scope:** AI Connect write review, AI-specific 2FA, confirmation links and audit attribution
**Last Updated:** 2026-12-14

## Decision

Each live AI Connect app has one permission level:

| Level | What it does |
| --- | --- |
| **Ask before saving** | Opens a review for each write, except one whose owner declares it needs none |
| **Save without asking** | Saves a valid plan directly after the AI reports what it will do |
| **Full access** | Also skips 2FA checks that exist only because the work came through AI Connect |

A write needs no approval only when its owner declares so with the reason (`WriteHandler::without_approval`), and a plan only when every step does. `describe`, `search` and `plan` report it as `without_approval`, no review card opens for it, and Audit records a send made at **Ask before saving** with that level and that it needed no approval. Today that is `core.user.notification.alert_me` ([ADR 50](./50-people-choose-where-notifications-reach-them.md)).

Actions that always need 2FA still ask for it. The third level does not bypass an operation's ordinary browser 2FA policy.

New connections start at **Full access**, limited by the role cap ([ADR 43](./43-ai-connections-stay-independent-of-browser-sessions.md)). Switching tenants keeps the connection’s permission level, subject to the destination tenant’s role limits. Switching to another tenant or returning home cancels pending confirmations. Revoking a connection also resets the level and cancels pending confirmations.

Switching the app off or temporarily unavailable membership stops the AI from acting but preserves the stored level. Signing out of the browser and session expiry change nothing ([ADR 43](./43-ai-connections-stay-independent-of-browser-sessions.md)). The person can still see and lower that level. If the same connection becomes available again, the stored level applies unless the person lowered it. Switching the app off or transferring it to another browser session cancels pending confirmations; a pending, unexpired confirmation submitted while its working membership is unavailable is cancelled. An agent request made while the working tenant is unavailable is refused without changing the working tenant or stored level.

Raising a level always needs the person's confirmation on Bilibi's `/ai/confirm/{id}` page, so an AI cannot raise itself. The page asks for a fresh 2FA code only where the organisation turned on the Step-up operation `core.agent.connection.permission`, which is off by default ([ADR 43](./43-ai-connections-stay-independent-of-browser-sessions.md)). Lowering a level needs no confirmation and no 2FA. A person can change the level on `/settings/ai-connections` or in the status-bar AI panel. The AI can request the same change through `core.agent.permission.set`; a raise returns the short-lived confirmation link and the AI waits with `core.agent.confirm.status`. A code is entered only in Bilibi, never in chat. The confirmation locks and rechecks the connection, its switch, working tenant and company, live role cap and requested level before it spends a code or changes anything.

Tenant administrators holding `admin.agent.permission-cap.manage` can cap the highest level each built-in or custom role may choose through the tenant setting `agent_access.role_permission_caps` on `/settings/ai-connections` or via `core.agent.role_cap.list` and `core.agent.role_cap.set`. Missing role entries default to **Full access**; when an account holds several active roles, the highest cap among them wins; an account with no active roles fails closed to **Ask before saving**. Only a person raises a cap, on that page; an AI connection may lower one. Lowering a cap takes effect immediately without 2FA across browser, MCP, `/api/v1`, confirmation creation/submission, direct saves and reviewed-card preparation/commit, and no path may raise a connection above its current effective cap. See [Role permission caps](../../../apps/core/agent/README.md#contract) for how a cap reduction affects pending raises.

`hello` and `plan` report the effective `permission`, `permission_label`, `permission_cap` and `permission_cap_label`. An AI must state that level honestly and never claim a higher one. **Save without asking** and **Full access** permit `commit` with `without_review: true`; **Ask before saving** returns `review_required` and the AI Connect settings URL, unless the plan needs no approval. A reviewed card stays reviewed at every level.

Every direct AI write remains attributed to the signed-in person and the AI connection. Audit stores the permission code on the mutation and action of every write the person did not approve (`review` marks a `without_approval` write sent at **Ask before saving**, shown as **Ask before saving, no approval needed**) and shows its plain label in Audit Actions, Data Mutations and Record History.

The same `/ai/confirm/{id}` pattern serves an ordinary `step_up_required` refusal. It records the target tenant and operation, opens the connection's usual step-up window or one-use fresh check, and does not change the app's permission. **Full access** suppresses only checks that exist solely for AI Connect; the target tenant’s sign-in policy and other ordinary step-up policies still apply.

## Context

[ADR 01](./01-agent-first-operations.md) and [ADR 21](./21-ai-connections-need-live-session-switch.md) make AI access visible and bound to a person's live browser session. Review cards protect cautious adopters, but forcing them on every write hampers trusted bulk work. Tenant administrators also cap how much discretion each built-in or custom role can delegate through the tenant role-cap setting.

## Rejected alternatives

- **Letting the AI raise its own level.** A fresh code entered by the person in Bilibi is the human proof for every raise.
- **Resetting a level when switching tenants.** Trust belongs to the connection. Tenant membership, company scope, capability checks, role caps and operation-level 2FA still determine what that connection can do there.
- **A global company switch.** Trust differs by app and person; a single permission-level switch would erase the person's choice. The separate per-tenant AI Connect on/off switch (`agent_access.enabled`, [ADR 21](./21-ai-connections-need-live-session-switch.md)) stops AI Connect for a tenant without changing per-connection permission levels or role caps, preserving stored levels until AI Connect is turned back on.
- **Bypassing operation-level 2FA.** AI Connect permission changes only AI-specific friction. The operation's normal security policy remains authoritative.

## Consequences

- People can begin with a review for each write and raise trust as they become comfortable.
- Trusted onboarding and bulk work can run in bounded plan-and-commit groups without review cards.
- The status bar and AI Connect page show the effective level (capped by the connection's active roles) and whether the app is available, and Audit preserves the level used for every direct write.
- Operating contracts are in [Agent API](../../../apps/base/agent_api/README.md), [Core Agent](../../../apps/core/agent/README.md), [Step-up](../../../apps/base/step_up/README.md) and [Audit](../../../apps/base/audit/README.md).
