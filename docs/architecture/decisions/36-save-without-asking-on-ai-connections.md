# Per-connection "Save without asking me" and browser 2FA links on AI connections

**Document Type:** Architecture decision record
**Status:** Accepted; implemented
**Agents:** antigravity/gemini-4-neon-high (author), antigravity/claude-opus-5.5-medium (author, live proof fixes)
**Scope:** AI connection write review, 2FA step-up links and windows, and audit attribution
**Last Updated:** 2026-11-30

## Decision

Each live AI connection has an explicit **"Save without asking me"** switch (`core_agent_connections.save_without_asking`, with an optional `save_without_asking_until` UTC deadline). Turning it on always requires the account holder's fresh 2FA code through Base Step-up (`core.agent.connection.save_without_asking`, declared `.always()` and never covered by an open window); turning it off takes one click or one AI call (`core.agent.save_without_asking.disable`) with no 2FA. Switching the connection off, transferring it to another browser session, or revoking it clears the setting automatically.

A person can switch it on either directly in the browser (`/settings/ai-connections` or the status-bar AI panel) or by instructing the AI (`core.agent.save_without_asking.enable` via `plan` and `commit`). Because 2FA codes are time-sensitive and typing them into chat can expire them, committing `core.agent.save_without_asking.enable` without `step_up_code` creates a short-lived browser confirmation (`core_agent_confirmations`, 10-minute lifetime) and returns a short Bilibi link (`/ai/confirm/{32-char hex}`, carrying no credential, gated to the same signed-in account while the originating connection's browser-session switch remains live). The standalone confirmation page shows only what will happen (connection, end time) and one 2FA code field. Entering a valid code enables the setting, opens the connection's normal sliding 2FA window (default 30 minutes sliding, 6-hour cap, tenant settings `step_up.window_minutes` / `step_up.cap_hours`), and immediately wakes the AI's `core.agent.confirm.status` long-poll. Supplying `step_up_code` directly to `commit` remains supported as a fallback.

The exact same `/ai/confirm/{id}` link pattern serves any `step_up_required` refusal an AI hits on `/mcp` or `/api/v1`: the edge attaches `confirm_id`, `confirm_url` and `status_operation: "core.agent.confirm.status"` to the refusal. Confirming the code in Bilibi opens the connection's sliding 2FA window (plus a single-use 5-minute fresh check on `base_step_up_agent_windows` for `Mode::EveryTime` operations) so an entire bulk import runs through one 2FA check without repeated prompts and without pasting codes into chat.

While "Save without asking me" is on, `hello` and `plan` report `save_without_asking: true` and `save_without_asking_until`. The AI still dry-runs (`plan`) each bounded operation group (`agent_api.plan_max_operations`) and reports what was saved, and commits valid groups with `without_review: true` without opening a `review_entries` card. When the setting is off or expired, `commit` with `without_review: true` fails closed with `review_required` and `settings_url`. Every write committed without a review card under this setting stays audited as AI-made for the signed-in person and carries `saved_without_review = true` on `base_audit_mutations` and `base_audit_actions`, shown as a **Saved without review** facet in Audit Actions, Data Mutations and Record History.

## Context

[ADR 01](./01-agent-first-operations.md) and [ADR 21](./21-ai-connections-need-live-session-switch.md) make every AI write pass through a human review (`review_entries` or text review). During tenant onboarding, importing 800+ companies through AI review cards creates heavy friction when the account holder intentionally delegates a bulk batch, and pasting time-sensitive 2FA codes into chat causes timeouts and repeated prompts.

## Rejected alternatives

- **Letting the AI toggle the bypass without a fresh 2FA code.** An AI cannot relax its own review boundary on its word alone; the person's fresh 2FA code (entered at `/ai/confirm/{id}`, in browser settings, or passed directly as a fallback) is the required human proof every time it is turned on.
- **Requiring browser-only clicks on `/settings/ai-connections` with no AI trigger.** Forcing the person to navigate through settings before asking the AI adds friction when a single `/ai/confirm/{id}` 2FA link lets them instruct the AI directly and only enter their 2FA code.
- **Bypassing operation-level 2FA or audit attribution.** Opening the existing sliding 2FA window on confirmation avoids 2FA spam while respecting tenant policy, and Audit records `saved_without_review` immutably on every direct write.

## Consequences

- Bulk onboarding through AI (`plan` + `commit` in bounded groups) runs end to end without review cards after one 2FA check at `/ai/confirm/{id}` (or browser settings), and one sliding 2FA window covers protected commits throughout the import.
- The status-bar AI tag turns amber (`AI · Auto-save`) and `/settings/ai-connections` shows an amber badge with the optional end time whenever any connection has the setting active, so the elevated mode is unmistakable and one click away from turning off.
- Operating contracts are in [Operation contracts](../../../apps/base/agent_api/README.md), [Core Agent](../../../apps/core/agent/README.md), [Step-up](../../../apps/base/step_up/README.md) and [Audit](../../../apps/base/audit/README.md).
