# ADR 34: One-shot model calls through configured providers

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** claude-code/opus-5.5
**Scope:** When Bilibi itself may call a model, and the one small service every such call goes through
**Last Updated:** 2026-12-07

> The contract is [`apps/base/ai/README.md`](../../../apps/base/ai/README.md). This record amends one sentence of [ADR 01](./01-agent-first-operations.md) ("Bilibi runs no model").

## Context

ADR 01 keeps the model in the person's harness: an agent reads, drafts and asks for approval, and Bilibi runs no model. Some help only makes sense inside a page, at one click, for a person with no harness open: a summary of a long record, a first draft of a reply. Without a shared service, each module that wants this would call a model's API itself, with its own credentials, switches and logging.

The owner decided on 2026-11-19 to keep this small: a Base service for one-shot calls, with anything more in Domains and Extensions.

## Decision

- **Bilibi makes simple one-shot model calls through configured providers, never agent loops.** A module sends instructions plus text to a named provider, or the default, and gets text back or a plain "unavailable" answer. There is no tool calling, no multi-step loop, no streaming and no embedding.
- **One service, `base/ai`.** No Domain, Extension or Core module calls a model's HTTP API itself.
- **Providers are settings, not code.** An operator lists providers in System Settings: a name, an OpenAI-compatible base URL and a model, with an optional API key that is encrypted and never shown back, not even through the stored-secret reveal. Several are allowed. The service sends through `base/integration`, the only HTTP client.
- **Hosted providers are public HTTPS; local ones are an explicit choice.** A provider reaches a private address (a local Ollama, vLLM or LM Studio) only when the operator marks it local. Every other provider goes through Integration's public-HTTPS path, so a hosted name cannot resolve to an internal service.
- **Off by default and company opt-outs.** AI works only when the installation switch (`ai.enabled`) and the company's switch (`ai.company_enabled`) are both on. For `base/watchers` calls as the `watchers` principal, the tenant's automation switch (`ai.automation_enabled`) applies (#863); for an approved Domain system principal explicitly registered in `base/ai.system_callers` (exact principal name, no wildcard, owned by the calling Domain module), the tenant's `ai.domain_enabled` switch applies, off by default, and every call is logged in `base_ai_interactions` with the principal (#1155). By owner/firstmate decision on #1156 (2026-12-07, security over convenience), a company's `ai.company_enabled = false` opt-out (including its off-by-default state) also stops system-principal calls (`watchers` and approved Domain callers) when handling that company's records (`Request.company` / `company` on `availability`): both the tenant switch (`ai.automation_enabled` or `ai.domain_enabled`) and that company's `ai.company_enabled` must be on. Tenant-wide system-principal calls that handle no specific company's records (`company = None`) require only `ai.enabled` and the principal's tenant switch.
- **Per-tenant daily system-principal call budget (#1156).** Unattended system principals (`watchers` and approved Domain callers) share one tenant-scoped daily (UTC) call budget in `base/ai` (`ai.system_calls_per_day`, configured in System Settings under AI, allowing `0` to stop unattended calls), so generous edge budgets in individual Domains cannot cause unbounded provider spend. Calls refused by off switches or missing providers spend nothing; once the budget is `0` or exhausted for the UTC day, `base/ai` returns `budget_exhausted` (`Unavailable(Reason::BudgetExhausted)`) with no provider call and records the refused interaction row.
- **Each call is logged as metadata:** who asked, the calling module, the provider, input and output size, the outcome and the duration. Instructions, text and replies are never stored.
- **Unavailable is an answer, not an error.** AI switched off, no provider, an exhausted system budget, a timeout or a provider failure all return "unavailable", so the page carries on without AI. Every call has a deadline bounded by a setting.
- **Output is untrusted text.** It is shown escaped and never applied, sent or published without a person's reviewed write through the owner's operation contract. Two bounded exceptions apply:
  1. **Approved watchers (#863):** an approved watcher may ask one declared question about its trigger record and keep only a label from a fixed list. The label can only decide whether actions a person approved run; it never names an action, an input or a record, and only the fields shown at approval are sent. A draft trial may send its declared fields with Watchers Approve permission and current read access.
  2. **Approved Domain system principals (owner decision 2026-12-01, #1155):** an explicitly registered Domain system principal's output may be sent directly to the same party in the same conversation whose text was sent, only from tenant-public knowledge with citations and an AI label. It is never applied as a write and never names an action, a record or an input, and the tenant switch (`ai.domain_enabled`) is off by default.

## Not in scope

- **Features:** summaries, drafts and bots belong to the Domains that need them.
- **Vendor-specific providers:** an API that is not OpenAI-compatible belongs to an Extension.

## Prompt injection

Text sent with a call may contain instructions written by someone else. ADR 01's position stands: there is no general solution. These rules limit the damage: the module's instructions go in the system message and the text in the user message; there are no tools for the model to call; and output is never acted on without a person's review except under the two bounded exceptions above (an approved watcher choosing a fixed label, or an approved Domain system principal replying to the same party in the same conversation from tenant-public knowledge with citations and an AI label, never writing or naming an action, record or input).

## Alternatives rejected

- **Each module calls a provider directly.** That means credentials, switches and logs in every module, and no single place to turn AI off.
- **Providers registered in code as a port or registry.** Adding a provider would mean a release. Settings let an operator point at a local or hosted server today.
- **Only the harness runs models.** That leaves no in-page help for people without a harness open.

## Consequences

- ADR 01's context now names this exception.
- A Domain that wants in-page AI adds a call through `base/ai` and hides its action when `availability` says AI is unavailable.
- Operators get one switch per installation and per company, one place to configure providers, and the AI Interactions log under Security › Audit log.
