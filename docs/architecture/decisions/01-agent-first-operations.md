# ADR 01: Agent-first operations: one contract, four doors

**Document Type:** Architecture Decision Record
**Status:** Accepted. The first Platform slice is built (contracts for every caller, page callers, the page-write check, step-up on the contract); the rest is in "Status of each door today".
**Agents:** claude-cloud/sonnet-5.5-default (author), amp/gpt-6-luna-default (review), oracle amp/gpt-6-astra, grok-build/grok-4.7-medium, codex/gpt-6 (request keys), codex/gpt-6.3-astra-high (plan approval)
**Scope:** How a business action is defined once and reached from the GUI, a CLI, an HTTP API and MCP, with the same rules for a human and for an agent acting for a human
**Last Updated:** 2026-12-29

> The `Agents` value is self-reporting: what the agent reports about itself.
>
> Prior art: external agents act for a person through granted connections and self-registered API operations. This record keeps that model and widens it from "agent cards" to a contract every door calls.

## Context

**People should not key data by hand. Agents do the routine work.** A person should be able to do all daily work on Bilibi by talking to an agent in a harness, including administration. The harness runs the model. Bilibi runs no model, except simple one-shot calls through configured providers, never agent loops ([ADR 34](./34-one-shot-model-calls-through-configured-providers.md)). In-app AI chat stays a thin interface: Bilibi runs no AI harness for that chat ([ADR 41](./41-in-app-ai-chat-is-a-thin-interface.md)).

Bilibi has four doors. Each serves a different caller.

| Door | Main caller | Also serves |
| --- | --- | --- |
| GUI | Humans | Agents, to a lesser degree |
| CLI | Agents | Scripts and operators, to a lesser degree |
| API (`/api/v1`) | Machines | Agents |
| MCP (`/mcp`) | Agents | |

**Example: the accounting clerk.** Today a clerk keys every incoming and outgoing document and every ledger entry by hand. It is slow and typos creep in. With an agent in a harness, the clerk says what arrived, the agent reads the document, searches for the vendor and drafts the entries. The clerk sees the preview and approves it in the harness, and the agent commits it. Bilibi checks the capability and the tenant's step-up policy, writes, audits and keeps the evidence.

What this needs from the platform:

- An agent finds what it can do without a hand-kept list. The mounted modules differ per installation.
- An agent searches and reads as much as it writes. Most clerical work is lookup: does this vendor exist, which invoice is this, what was posted last month.
- The agent previews each write. When the plan requires approval, the harness waits for the person to approve the exact changes. Bilibi does not attest to approval in the harness.
- The agent can do whatever the person can do, and never more.
- Every door gives the same answer for the same action. A rule fixed in one door must not stay broken in another.

### Agent environment, never the loop

Bilibi supplies the environment half of a harness and never runs the agent loop. The agent gets what it needs at the moment it needs it: each module supplies its own contracts, guides, and errors that say what to do next, and every completed write returns where in Bilibi to see the result so the agent offers those links without being asked. If a hint would only help an agent cope with something confusing, fix that thing instead.

**Built now:** `ResultPage` and `WriteHandler::page` / `WriteHandler::resolve_page` in `base/agent_api` attach verified `links` (only mounted staff `GET` routes the caller may open) and unprompted `next` guidance on commit across the Platform write modules and generated guides. See [editable write reviews](../../../apps/base/agent_api/README.md#editable-write-reviews) for review outcomes. **Not built yet:** `WriteHandler::page` declarations in the separate Domain repositories (`bilibi-dom-*`).

## Decision

### 1. One operation contract, many callers

**Every action that reads or changes business data is defined once, as an operation contract. The contract does not know who calls it.**

A contract declares:

| Part | Meaning |
| --- | --- |
| Key | Stable and unique. Starts with the owning module ID, `/` written as `.` (`core.company.create`) |
| Description | Plain title and summary, plus a guide where the business needs explaining |
| Inputs and outputs | Typed. Unknown fields are refused |
| Capability | The one capability that opens the action |
| Step-up policy key | Names a step-up policy (section 4). Optional |
| Idempotency | How a repeated call is recognised: the plan's request key on the agent doors. Owner version fences refuse stale edits |
| Preview and commit | For writes: a preview with no business write, then a commit |
| Audit | The change records, taken in the same transaction as the write |
| Channels | Optional: which doors may call it, for technical reasons only (for example an action that needs a browser session). Never a channel restriction on who may do a sensitive action: that is authorization and step-up |

- GUI pages, the CLI, `/api/v1` and `/mcp` are **callers** of contracts. A page's button invokes the contract. For an action a contract covers, it never calls the module facade directly.
- Every door then gets the same authorization, validation, audit, idempotency and step-up with no extra work.
- The platform can check parity. For example, boot or CI can refuse a page write event that does not name a registered contract.
- The owning module registers the contract as a contribution. The host keeps no list and no per-module endpoint (`AGENTS.md` section 4).

### 2. Rules that hold for every caller

- **Agents act as the human.** The person is the actor. The agent is a facet on the scope. Separation of duties still applies: an agent cannot approve what its person may not approve.
- **An agent may perform shared actions its person may perform, and never more.** That includes authority administration and platform actions when the person holds them. The agent's reach is the person's live capabilities, read afresh on every call; the exceptions and temporary gaps are listed below.
- **Step-up protects sensitive actions** (section 4), for agents and humans alike. A capability alone is not the guard on a sensitive action.
- **Some actions remain human-only.** Approving a deletion nothing can undo needs a person to type the phrase that names it; the agent prepares the request and gives its person the link ([ADR 05](05-personal-data-registry.md)). Impersonation would break the audit trail because the actor would no longer be the person who granted the connection. Consent, review decisions and certain credential actions also require the person to act directly. See the [browser action inventory](../../../apps/base/agent_api/README.md#browser-action-inventory) for exceptions and their follow-up issues.
- **Reads and searches are first-class.** Search, describe, guide and read are contracts too. They are cheap, fresh and capability-filtered.
- **Writes are dry run, then commit.** A valid plan reports `may_skip_review` based on the connection’s effective permission and whether every step allows saving without approval. [Agent API owns the plan and rollback contract](../../../apps/base/agent_api/README.md#reviewed-safe-writes); [ADR 37](37-save-without-asking-on-ai-connections.md) owns the permission choices.
- **Accountability.** The person the agent acts for is accountable for each write it commits. The audit trail names that person as the actor.
- **Audit evidence is append-only.** Every change leaves an audit record that cannot be altered. Each module defines its own correction behaviour. Financial and other evidentiary records (ledger entries, posted documents) are corrected by reversal: a new, dated, audited record that reverses or replaces the old one. Ordinary master data may be deleted, with the change audited. Today's code already deletes some master data and keeps the old value in a `Change` (for example department delete, `apps/core/company/src/departments.rs`).
- **Tenant and actor come from the credential**, never from input.

### Agent identity at runtime

- **Bilibi identifies an agent by its connection**: the person it acts for, the registered client, the grant and its live browser-session switch ([ADR 21](21-ai-connections-need-live-session-switch.md)). Each request also gets a trace ID, which is the correlation ID of the recorded exchange and of any mutation it commits.
- **The agent also reports itself**: harness, model, version and effort, in the same `harness/model-version-effort` form the ADR headers use (for example `amp/gpt-6-astra-high`).
- Runtime self-report is optional. Report known values only and omit unknown parts. Never guess or interrupt the person for metadata that has no bearing on access or the task.
- The value stays labelled self-reporting. A request is never rejected for missing metadata, and ordinary machine callers need not send it.
- MCP connect instructions, tool descriptions and the harness plugins (the skills `core/agent` generates) invite the agent to include known values. No client configuration is needed.
- That report is labelled **self-reporting**: what the agent reports about itself. It is recorded beside the harness/model-version-effort value for audit and support. It is **never used for authorization**.
- The agent edge accepts it as `X-Bilibi-Agent-Self-Report` (or MCP `params._meta` `bilibi/agent-self-report`, or the optional `agent_self_report` argument on a generic or app tool), checks only its shape and records it on the exchange, on the audit of any write the request commits and on the connection, shown as "Model (as reported)" (`apps/web/README.md`). The tool argument takes precedence over `_meta`, which takes precedence over the header; malformed values are dropped without refusing the call. The self-reporting `X-Bilibi-Agent-Id` and `X-Bilibi-Run-Id` labels are recorded beside it.
- **Client identity is a separate observation**, labelled "Client identity", never a substitute for "Model (as reported)" or authority. The edge records the HTTP User-Agent on exchanges, write audits and observed connections; a missing or malformed MCP User-Agent is explicitly recorded as "MCP: client identity not supplied". MCP initialize additionally records its `clientInfo` name/version on that exchange. The stateless edge does not associate public initialize metadata with later bearer calls. OAuth code exchanges record their User-Agent when supplied; self-reports cannot retroactively fill earlier audit rows.

### 3. Plugins are thin adapters

- A harness plugin teaches only connection, discovery and safe execution. Task planning belongs to the agent.
- There is one plugin per harness: ChatGPT first, others when needed.
- Each plugin is a thin adapter over the shared base of MCP, API and CLI. It holds no business logic and no operation list.

### 4. Step-up is a policy, not a feature of one page

- Any contract may require step-up (2FA) by naming a policy key.
- Policies are discovered from the contracts, so a new operation needs no central change.
- Each tenant sets its policy per key.
- A successful step-up opens a **30-minute window, renewed on use, capped at 6 hours**.
- The same rule applies to a human and to an agent acting for a human.

### 5. Prompt injection is deferred

Protection against hostile content in documents an agent reads is **deliberately deferred to the agentic design**. It stays an open item. Human review depends on the connection's permission, and no control here is claimed to prevent prompt injection. Results carry an untrusted-content notice, grants are revocable and every call is logged, which help detection and cleanup only.

## Status of each door today

Verified against the code on 2026-12-08.

| Door | State | Evidence |
| --- | --- | --- |
| GUI | Built. Pages call shared contracts through `PageContracts`. The browser action inventory lists the shared operations and browser exceptions in the linked composition. | [Browser action inventory](../../../apps/base/agent_api/README.md#browser-action-inventory) |
| API `/api/v1` | Built. Versioned HTTP operations and editable reviews use OAuth device grants and live standing. Tenant search and reads, atomic tenant-and-companies creation, and `core.agent.tenant.switch` use the shared operation contracts. | [HTTP API](../../../apps/web/README.md#versioned-review-endpoints) |
| MCP `/mcp` | Built. Stateless Streamable HTTP. Generic tools: `hello`, `search`, `describe`, `guide`, `read`, `plan`, `commit`, `review_entries`, `review_status`, `chat_next` and `chat_reply`; the same tenant contracts are discovered without plugin changes. A tenant administrator can turn AI Connect off for the working tenant (`403 ai_tenant_off`) | `apps/web/src/mcp.rs`, `apps/base/agent_api/src/mcp.rs` |
| CLI | **Built for agents (remote).** `bilibi-axi` signs in with the OAuth device grant and calls `/api/v1` for operations and editable reviews. It prints TOON with next-step hints. It links no Bilibi crate and holds no decision; a guard-rail script and a two-doors walkthrough against MCP keep it so. `bilibi-web` keeps the operator commands (`migrate`, `seed`, …), none of which calls an operation contract | `apps/cli/README.md` |
| Harness plugins | **Built for ChatGPT.** `core/agent` generates the downloadable package: a thin adapter over `/mcp`, with skills generated from the registry, including the agent self-report instruction. Its AI Connect page (`/settings/ai-connections`) shows one prompt for the person to paste into their AI bot; the ChatGPT ZIP stays a download for administrators. Other harnesses are added when needed | `apps/core/agent/README.md` |

The registry is `base/agent_api` (`apps/base/agent_api/README.md`):

- **Every caller.** The agent doors and pages call the same contracts. A page uses `PageContracts`: `submit` (the owner's preview and commit in one transaction) for a reviewed form, `preview` then `commit` for a confirmation, `read` for a read. The browser session is the write's credential.
- **Page-write check.** Each page service declares its write events and the contract each calls (`PageWrites`, Module Registry). Boot refuses a declaration naming no registered write contract. During a live event the host refuses a business transaction the declaration does not cover. See the [browser action inventory](../../../apps/base/agent_api/README.md#browser-action-inventory) for the exceptions.
- **Channels.** A contract may name the doors it can serve (`Channels::Only` with a reason), for technical reasons only. Every current contract serves every door.
- **Step-up.** A contract lists the step-up operations its commit may ask for (`step_up`), checked at boot and shown by `describe`. The owner's write calls `StepUp::require`. The database tables pages and secret reveal use Base Step-up; their password prompts are gone.
- **Agent reach** is the person's live capabilities and operator/owner standing, administration included. Tenancy re-reads the account, operator marker and grant on every proof; owner proof also re-reads the bootstrap receipt. Impersonated scopes never hold owner standing. Impersonation stays refused (`apps/base/agent_api/src/reach.rs`).
- Use discovery to see the registered operations and guides available to the current account. See the [Agent API contract](../../../apps/base/agent_api/README.md).
- The [plan service](../../../apps/base/agent_api/README.md#reviewed-safe-writes) gives each proposed write its own request key. A retry and a second intentional entry can have identical fields, so the key identifies the request and owner version checks still protect edits. The commit saves its receipt in the same transaction as the records. To check an uncertain save, call `plan` with the original operations and `request_key`. For review cards, use `review_status`.

## Consequences

**Platform slices** (the record sets the direction; what is built is in "Status of each door today"):

- A contract may declare the channels allowed to call it for technical reasons. Sensitive shared actions use authorization and step-up. Browser actions without a shared contract are classified as human-only or temporary in the [browser action inventory](../../../apps/base/agent_api/README.md#browser-action-inventory).
- GUI write events invoke contracts. Pages keep rendering and live patching.
- A platform check (boot or CI) refuses a page write event that names no registered contract. This replaces any separate parity rule.
- Step-up declarations become a property of the contract. 2FA, the tenant policy and the window rules in section 4 are built on that. The two existing password confirmations (database tables, secret reveal) move onto the same mechanism.
- The CLI client is built over the same contracts, as a caller like `/api/v1`.
- **Platform-owner standing for agents is built.** `prove_owner` re-reads the person's live bootstrap receipt, account eligibility and operator marker, and the grant's revocation, session switch and actor bindings. It refuses impersonation. No grant or input can confer owner standing. Reviewed writes hold the credential row on the mutation transaction; the audit names the person and records the agent connection. Owner-only contracts declare and enforce Base Step-up. The Tenants page's existing operator-plus-capability rule is retained for both callers; creation provisions its companies on the same transaction through a sealed fresh-tenant receipt, never a retargeted scope.
- `base/agent_api` stops refusing authority-administration capabilities for agents, as part of this slice. Agent reach becomes the person's live capabilities. Step-up policies on those contracts must land first or together, so the refusal is not lifted before its replacement exists.

**Open items:**

| Item | State |
| --- | --- |
| Page actions without a contract | Tenant administration is migrated. Other pages write through facades. They are migrated module by module. The platform check turns each gap into a visible failure |
| CLI client | Built. `bilibi-axi` is the remote door in the table above |
| Prompt injection | Deferred to the agentic design |
| Cost per document | Unmeasured. An agent that reads, searches and drafts per document spends model tokens on every call. The harness owner bears this. Bilibi can keep it down with small results, paging and clear guides. Measure it on a real document flow before promising anything |
| Other harness plugins | Added when needed, one thin adapter each |

**Risk this decision accepts:**

- Lifting the refusal widens what a stolen or misused agent grant can do. A grant could change roles or grant `core_admin` if its person may.
- Two controls contain this: step-up policy on sensitive contracts, and grants that are per person, time-limited and revocable at any moment. Revocation is proved live on every request.
- Prompt injection stays an open item, deferred to the agentic design (section 5). The wider reach raises the stakes of that gap. No control here mitigates it, and the human-approval rule is not enforced by Bilibi.

**Costs of the decision:**

- Every business action needs a contract. A module that skips it works in the GUI only, and the platform check will say so.
- Contracts constrain page design: a page cannot do something an agent cannot.
