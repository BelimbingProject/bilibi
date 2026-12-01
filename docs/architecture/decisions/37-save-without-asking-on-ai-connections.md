# ADR 37: Per-connection AI Connect permissions and browser 2FA links

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** antigravity/gemini-4-neon-high (author), antigravity/claude-opus-5.5-medium (author, live proof fixes), Codex/gpt-daybreak-blue-latest/high (permissions revision)
**Scope:** AI Connect write review, AI-specific 2FA, role caps, confirmation links and audit attribution
**Last Updated:** 2026-12-01

## Decision

Each live AI Connect app has one permission level:

| Level | What it does |
| --- | --- |
| **Review & approve** | Opens a review for each write |
| **Skip review** | Saves a valid plan directly after the AI reports what it will do |
| **Skip review & extra 2FA** | Also skips 2FA checks that exist only because the work came through AI Connect |

Actions that always need 2FA still ask for it. The third level does not bypass an operation's ordinary browser 2FA policy.

New connections start at **Review & approve**. Switching the app to another tenant or returning home resets it to that level. Switching the app off, transferring it to another browser session or revoking it also resets the level and cancels pending confirmations.

Raising a level always needs the person's fresh 2FA code on Bilibi's `/ai/confirm/{id}` page. Lowering a level needs no 2FA. A person can change the level on `/settings/ai-connections` or in the status-bar AI panel. The AI can request the same change through `core.agent.permission.set`; a raise returns the short-lived confirmation link and the AI waits with `core.agent.confirm.status`. The code is entered only in Bilibi, never in chat. The confirmation locks and rechecks the connection, live browser-session switch, working tenant, requested level and role cap before spending the code.

Two capabilities cap the levels a role may choose: `core.agent.permission.skip-review` and `core.agent.permission.full-access`. Full access requires both. Built-in roles receive both capabilities by default, so a new company offers all three levels. The cap is checked in browser changes, AI operations, confirmation submission and every bearer proof used by MCP or `/api/v1`. Removing a capability lowers the effective level immediately even if the stored choice is higher.

`hello` and `plan` report the effective `permission` and `permission_label`. An AI must state that level honestly and never claim a higher one. **Skip review** and **Skip review & extra 2FA** permit `commit` with `without_review: true`; **Review & approve** returns `review_required` and the AI Connect settings URL. A reviewed card stays reviewed at every level.

Every direct AI write remains attributed to the signed-in person and the AI connection. Audit stores the permission code on the mutation and action and shows its plain label in Audit Actions, Data Mutations and Record History.

The same `/ai/confirm/{id}` pattern serves an ordinary `step_up_required` refusal. It records the target tenant and operation, opens the connection's usual step-up window or one-use fresh check, and does not change the app's permission. **Skip review & extra 2FA** suppresses only checks that exist solely for AI Connect; the target tenant’s sign-in policy and other ordinary step-up policies still apply.

## Context

[ADR 01](./01-agent-first-operations.md) and [ADR 21](./21-ai-connections-need-live-session-switch.md) make AI access visible and bound to a person's live browser session. Review cards protect cautious adopters, but forcing them on every write hampers trusted bulk work. Companies also need to cap how much discretion each role can delegate.

## Rejected alternatives

- **Letting the AI raise its own level.** A fresh code entered by the person in Bilibi is the human proof for every raise.
- **Carrying a level across tenant switches.** Permission in one tenant must not silently delegate work in another.
- **A global company switch.** Trust differs by app and person; role capabilities provide the company ceiling without erasing the person's choice.
- **Bypassing operation-level 2FA.** AI Connect permission changes only AI-specific friction. The operation's normal security policy remains authoritative.

## Consequences

- People can begin with a review for each write and raise trust as they become comfortable.
- Trusted onboarding and bulk work can run in bounded plan-and-commit groups without review cards.
- The status bar and AI Connect page show the effective level per app, and Audit preserves the level used for every direct write.
- Operating contracts are in [Agent API](../../../apps/base/agent_api/README.md), [Core Agent](../../../apps/core/agent/README.md), [Step-up](../../../apps/base/step_up/README.md) and [Audit](../../../apps/base/audit/README.md).
