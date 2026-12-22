# Shared AI apps use message grants

**Document Type:** Architecture decision record
**Status:** Proposed
**Agents:** codex/gpt-6.1-terra (author)
**Scope:** Organisation-authorised AI connections shared in Chat
**Last Updated:** 2026-12-23

## Context

Staff need to address an organisation-authorised AI app without borrowing its owner's access or sharing a person's subscription seat. Bilibi cannot verify the provider account behind an app. The tenant remains responsible for the provider's terms and billing ([AI plans](../../guides/ai-plans.md)). This proposes the security boundary for #1849; it does not implement sharing.

[ADR 43](./43-ai-connections-stay-independent-of-browser-sessions.md) superseded ADR 21's connection-to-browser-session rule. A connection can stay on when its owner signs out. A shared message grant is different: it represents a particular requester's live session, not the connection owner's session.

## Decision

A tenant owner or an administrator holding a new sharing capability may mark their own live connection shared. Direct deny wins. Personal remains the default and only its owner may address it. Before sharing, the administrator names the organisation API or agent account, declares that it is not an individual plan or seat, and accepts its terms and billing. This is a declaration, not a provider eligibility check. The connection and audit show who declared it, when and the named account. The administrator chooses the roles allowed to address it; all active built-in and custom staff roles are allowed by default.

A shared connection keeps its existing OAuth credential in Core Agent and its owner can switch it off or revoke it. Sharing does not disclose or transfer the credential. The provider account and its credentials remain outside Bilibi. The owner leaving or being disabled ends the connection; another administrator must connect an app again. Tenant AI Connect shutoff applies to shared connections as to personal connections. A shared connection is pinned to its declaring tenant: neither an agent tenant switch nor Chat delivery moves it. Tenant owners and holders of the sharing capability may see and stop a shared app declared by another administrator.

A shared connection has no standing access to the owner's data. Without a message grant it may initialize MCP, discover its tool metadata and use `hello`, `chat_next` and `chat_reply`; other calls receive a distinct refusal. Discovery must not disclose requester data or confer business authority. An eligible staff member's message creates a short-lived grant bound to that message, tenant, requester, requester session and connection. The grant is explicit on each operation and cannot be substituted between messages or connections. Calls prove the grant and the live requester session each time, and act as the requester with their current membership, roles, desk, record reach, field restrictions and masks. The app never receives more than the requester's authority or the applicable connection permission and role cap. Every write requires a review by that requester, even when the connection would otherwise save directly; ordinary 2FA remains in force. Audit attributes work to both requester and connection. Reviews, confirmations and 2FA windows are bound to both the requester and connection, so one requester cannot spend another’s proof. A message grant cannot manage connections or exercise owner, operator or cross-tenant setup authority. Page context and `core.agent.chat.show` use the requester’s scope, not the connection owner’s.

The grant ends at the reply, requester session end, or the tenant-configurable limit, default 30 minutes, whichever is first. Withdrawing sharing immediately invalidates grants and ends waiting calls; other staff's undelivered messages become Not delivered. Rechecking at the mutation boundary must prevent a concurrent withdrawal or session end from allowing a later commit. Switching off the connection or tenant AI Connect also prevents shared use. Pending reviews and confirmations tied to an ended grant cannot be committed or used; queued work must not continue with expired requester authority. Chat identifies shared-app replies as AI. When a personal and a shared app have the same handle, Chat refuses the ambiguous address and asks for a rename rather than choosing silently. The external app may retain and share its own memory across requesters; Bilibi cannot isolate that memory.

The grant must be carried through the existing agent edge and sealed scope without treating the connection owner's membership as the requester. The implementation must prove the tenant and requester session at each authority boundary, including review and commit, rather than trusting a client-supplied identity. If that requires changing OAuth or Tenancy beyond the message grant itself, return the concrete design for approval before implementation.

## Rejected alternatives

- **Use the connection owner's authority.** Other staff could reach data they cannot access themselves.
- **Share a personal seat.** Provider terms may restrict seats to their named holder, and Bilibi cannot verify eligibility.
- **Provider-specific rules in code.** They would require ongoing releases without proving which account an app actually uses.
- **Run the provider harness inside Bilibi.** It would change the thin-chat boundary and make Bilibi responsible for provider credentials and spend.
- **Leave the grant active after the requester's session ends.** A message would continue to delegate authority after its requester can no longer supervise it.

## Consequences

The shared app continues to poll or reply while its owner is signed out, consistent with ADR 43, but it cannot perform business operations without a valid requester's message grant. The requester must remain signed in for that grant. Personal connections retain their existing behaviour. This decision does not change OAuth or Tenancy by itself and does not implement a provider adapter, a hosted agent or provider billing.

Before implementation, review the grant's transport, scope construction, review ownership, revocation races and audit attribution against the current agent edge. Validate with two staff and both connection kinds, including refusal before any app is shared, requester restrictions, session expiry, withdrawal and tenant shutoff.

## Revisit when

Provider terms or supported shared-agent authentication change materially, or experience shows that message-bound authority cannot be enforced across every operation and review boundary.
