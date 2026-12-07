# AI Connect needs a live browser-session switch

**Document Type:** Architecture decision record
**Status:** Accepted; implemented
**Agents:** codex/gpt-daybreak-blue-medium (author), claude-code/opus-5.5-low (acting membership), antigravity/gemini-4-neon-medium (tenant shutoff job holds)
**Scope:** OAuth agent connections, browser sessions and the AI status control
**Last Updated:** 2026-12-07

OAuth approval establishes an AI connection once and does not expire. The explicit Approve action also switches that connection on for the exact signed-in browser session that approved it.

Each connection has its own on/off switch. Approval or switching it on records the exact signed-in browser session that did so. The connection works only while that session remains live, even when the same account has another live session. Any signed-in session for the account may switch a connection on or off. Switching it on from a new session transfers the connection to that session.

Every AI request checks the connection, account, permissions and the recorded session. The session check reads the idle and absolute limits without recording browser activity. Signing out, session expiry and account credential resets therefore switch access off without a cleanup job. A job already accepted continues under the normal background-job rules, except when a tenant administrator turns AI Connect off as described below.

The browser review uses the same Agent API card and operation contracts as the inline frame. It checks the live switch on the originating connection. See [editable write reviews](../../../apps/base/agent_api/README.md#editable-write-reviews) for when the browser is needed and how access is checked.

The status-bar AI panel and the AI Connect page show one switch per connection. [DESIGN.md](../../../DESIGN.md#shell) describes the tag's states. Changes use the existing live connection-update channel, so the account's other open pages update too. A session's end (sign-out, termination or pruned expiry) wakes only the holders' panels, and an open panel re-checks once a minute for a session that lapsed unpruned.

Approval is the first switch-on because it is already an explicit, guarded decision by the signed-in owner. Refusal does not change AI access. This chooses security over the convenience of a connection that stays active away from the browser. We rejected a fixed connection expiry because it leaves unattended access until an arbitrary date. We also rejected a device cookie because pairing a browser and AI client is harder to explain and cannot prove that the person still has a live signed-in session.

A connection may work in another tenant membership of the same person without moving: the connection and the session holding its switch stay in the tenant where it was approved, and an acting membership on the connection says where its requests work. We chose this over moving the connection into the target membership, because a moved connection would leave the browser's AI page where the person sees and switches it, and the browser's own tenant switch would then end it. Entering the other membership checks what the browser's tenant switcher checks, and every request proves the membership again.

Each tenant also has one administrator switch (`agent_access.enabled`, defaulting to on) controlled by `admin.agent.tenant-switch.manage`. Turning it off refuses every AI request whose working or target tenant is that tenant (`/mcp`, `/api/v1`, raw Bulk Data uploads, and `core.agent.tenant.switch` into it) with `403 ai_tenant_off`, shows the administrator-turned-off message on pending or tenant-cancelled `/ai/reviews` and `/ai/confirm` pages while keeping finished states intact, cancels that tenant's pending reviews and 2FA confirmations, clears unused single-use 2FA proofs for connections working in that tenant, moves that tenant's not-yet-started background jobs queued through any AI connection to a `held` state in the same transaction (while running jobs finish under normal background-job rules), revokes nothing, and preserves each connection's switch and permission level so turning it back on in the browser restores access. Turning AI Connect back on does not resume held jobs by itself: the person who started a held job must resume or cancel it in the browser, and Audit records each hold and resume. An AI app may turn it off through the reviewed `core.agent.tenant_ai.switch_off` operation (plan and commit, marked `x-plan-only`), while turning it back on is browser-only. Other tenants, including a portable connection working in another tenant, are unaffected.

The operating contract is in [Core Agent](../../../apps/core/agent/README.md).
