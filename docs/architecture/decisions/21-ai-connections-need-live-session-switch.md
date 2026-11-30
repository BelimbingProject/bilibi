# AI connections need a live browser-session switch

**Document Type:** Architecture decision record
**Status:** Accepted; implemented
**Agents:** codex/gpt-daybreak-blue-medium (author), claude-code/opus-5.5-low (acting membership)
**Scope:** OAuth agent connections, browser sessions and the AI status control
**Last Updated:** 2026-11-30

OAuth approval establishes an AI connection once and does not expire. The explicit Approve action also switches that connection on for the exact signed-in browser session that approved it.

Each connection has its own on/off switch. Approval or switching it on records the exact signed-in browser session that did so. The connection works only while that session remains live, even when the same account has another live session. Any signed-in session for the account may switch a connection on or off. Switching it on from a new session transfers the connection to that session.

Every AI request checks the connection, account, permissions and the recorded session. The session check reads the idle and absolute limits without recording browser activity. Signing out, session expiry and account credential resets therefore switch access off without a cleanup job. A job already accepted continues under the normal background-job rules.

An editable AI review may open as a Bilibi browser page when the AI host cannot render MCP Apps. That page opens only in the exact session holding the connection's switch and uses the same Agent API card and operation contracts as the inline frame. Its URL contains an unguessable one-review id but no credential. A transfer, switch-off, sign-out or session expiry refuses it.

The status-bar AI tag is grey when every connection is off and green when at least one is on. Its panel and the AI connections page show one switch per connection. Changes use the existing live connection-update channel, so the account's other open pages update too. A session's end (sign-out, termination or pruned expiry) wakes only the holders' panels, and an open panel re-checks once a minute for a session that lapsed unpruned.

Approval is the first switch-on because it is already an explicit, guarded decision by the signed-in owner. Refusal does not change AI access. This chooses security over the convenience of a connection that stays active away from the browser. We rejected a fixed connection expiry because it leaves unattended access until an arbitrary date. We also rejected a device cookie because pairing a browser and AI client is harder to explain and cannot prove that the person still has a live signed-in session.

A connection may work in another tenant membership of the same person without moving: the connection and the session holding its switch stay in the tenant where it was approved, and an acting membership on the connection says where its requests work. We chose this over moving the connection into the target membership, because a moved connection would leave the browser's AI page where the person sees and switches it, and the browser's own tenant switch would then end it. Entering the other membership checks what the browser's tenant switcher checks, and every request proves the membership again.

The operating contract is in [Core Agent](../../../apps/core/agent/README.md).
