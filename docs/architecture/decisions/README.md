# Decision records

**Document Type:** Index of architecture decision records
**Status:** Active
**Scope:** Decisions that shape Bilibi's architecture
**Last Updated:** 2026-12-25

Each record states one decision, its context and its consequences. The architecture overview is [`../README.md`](../README.md).

## Records are a reference, not law

A record shows the best thinking when the record was written.
Follow records by default.
Do not let a stale record block a better design or a better user experience.
When you learn a fact that makes a record wrong or out of date, propose the change.
Then amend that record, or supersede that record with a new record, in the same pull request, and say why.
The owner decides.
The reasons, the rejected alternatives and **Revisit when** show whether a record is stale when circumstances change.

## When to write a record

Write one only when a change departs from Bilibi's existing conventions, or picks between real options whose effect lasts beyond the change, so that a later contributor would otherwise ask "why is it like this?" or undo it. Do not write one when the implementation is straightforward and follows the norm: the code, the module's contract and the PR description are enough.

## Statuses

- **Proposed**: written down, not yet agreed by the owner.
- **Accepted**: the owner agreed the direction. The record says what is built and what is not.
- **Accepted; implemented**: the decision is built. Keep the record: code shows what, not why or which options were rejected. Shrink it to the decision, its reasons and rejected alternatives; drop how-it-works detail that duplicates the code.
- **Superseded by ADR NNNN**: a later record replaced it.
- **Withdrawn**: what it describes no longer exists. The line says why.

The owner decides a status. Once the decision is built, use **Accepted; implemented**. When a record is no longer true, mark it **Withdrawn**, or **Superseded by ADR NNNN** if a later record replaced it.

Delete a record only when it never warranted one under the [when-to-write rule](#when-to-write-a-record).

## Header rule

Every record carries these header lines: Document Type, Status, Agents, Scope, Last Updated.

The body follows [Record shape](#record-shape).

`**Agents:**` lists who wrote and who reviewed the record. Each agent is written as `harness/model-version-effort`, in lower case. The value is self-reporting: what the agent reports about itself.

- One agent: `claude-cloud/sonnet-5.5-default`
- More than one: add the role in parentheses, comma separated: `claude-cloud/sonnet-5.5-default (author), amp/gpt-6-astra-low (review)`
- Other examples: `amp/gpt-6-astra-high`, `codex/gpt-6.1-sol-high`, `codex/gpt-6.1-terra-medium`, `codex/gpt-daybreak-blue-medium`. The model part names the specific model (for example Luna, Terra, Sol, Astra or Daybreak), never only the family such as `gpt-6`.
- A reviewer is appended after the review.
- If the agent does not know a part, it asks the user who is using the harness (the person who chose the model there, normally the account the agent acts for) and writes what that user says. It never asks the installation owner or a Bilibi administrator. It never guesses. Omit a part nobody can give.

## Record shape

Every record has these parts, in this order: Context, Decision, Rejected alternatives, Consequences, Revisit when.

- Context and Decision say why, not only what was chosen.
- Rejected alternatives names each option that was set aside, and why that option was set aside.
- **Revisit when** names the concrete changes in circumstances that would make the record worth reopening. Keep that section short.

## Numbering

- Records are numbered with two digits, sequentially, in the order the decisions are made: `01`, `02`, `03`.
- A file is named `NN-short-title.md`.
- Bilibi does not copy ADRs from other repositories. Belimbing records are cited as prior art by link only.

## Records

### Tenant oversight

| Record | Status |
| --- | --- |
| [18 Child-granted parent oversight is a read proof, not membership](./18-child-granted-parent-oversight.md) | Accepted; implemented |
| [36 The platform operator runs a tenant's setup, never its business data](./36-operator-runs-tenant-setup-not-business-data.md) | Proposed |

### Agents and operations

| Record | Status |
| --- | --- |
| [01 Agent-first operations: one contract, four doors](./01-agent-first-operations.md) | Accepted |
| [33 Pages for business actions and customisations](./33-pages-for-business-actions-and-customisations.md) | Accepted |
| [21 AI Connect needs a live browser-session switch](./21-ai-connections-need-live-session-switch.md) | Superseded by ADR 43 |
| [37 Per-connection AI Connect permissions and browser 2FA links](./37-save-without-asking-on-ai-connections.md) | Accepted; implemented |
| [34 One-shot model calls through configured providers](./34-one-shot-model-calls-through-configured-providers.md) | Accepted; implemented |
| [10 Queued jobs call operation contracts for CSV import, export and bulk updates](./10-queued-jobs-call-contracts.md) | Proposed |
| [39 Universal contract-driven imports, AI Connect fast load and live run controls](./39-universal-ai-bulk-imports.md) | Accepted |
| [40 AI chat is transport, not an operation contract](./40-ai-chat-is-transport-not-operation-contract.md) | Accepted; implemented |
| [41 In-app AI chat is a thin interface; Bilibi runs no AI harness](./41-in-app-ai-chat-is-a-thin-interface.md) | Accepted |
| [42 The AI bot chat is a page in the workspace](./42-ai-bot-chat-window.md) | Accepted; implemented |
| [43 AI connections stay independent of browser sessions](./43-ai-connections-stay-independent-of-browser-sessions.md) | Accepted; implemented |

### Scheduled work

| [47 An installed module works; a person can switch parts off, and nothing blocked stays silent](./47-an-installed-module-works.md) | Accepted; implemented |
| [17 One global schedule, fanned out under per-tenant consent](./17-per-tenant-scheduled-work.md) | Accepted |

### Background work

| Record | Status |
| --- | --- |
| [32 Live connections are held by resident readers, outside the queue, one owner per key](./32-resident-readers.md) | Accepted; implemented |

### Software delivery

| Record | Status |
| --- | --- |
| [02 Build in development and keep everything in step](./02-build-in-development-keep-everything-in-step.md) | Accepted |
| [03 Application workspaces: one front door](./03-application-workspaces-one-front-door.md) | Accepted; implemented |
| [25 An application links only the Core modules it uses](./25-core-modules-on-demand.md) | Accepted; implemented |
| [35 Server release proof follows installation trust](./35-server-release-proof-follows-installation-trust.md) | Accepted |
| [46 An unmatched event subscription outside the subscriber's dependencies is switched off, not refused](./46-unmatched-subscriptions-outside-dependencies-are-switched-off.md) | Accepted |

### Identity

| Record | Status |
| --- | --- |
| [04 Provider-neutral single sign-on](./04-provider-neutral-single-sign-on.md) | Accepted; implemented |
| [19 Company work access, page scope and background work](./19-company-work-access-and-page-scope.md) | Accepted |
| [20 Company and date bounds belong to role assignments](./20-company-role-assignments.md) | Accepted; implemented |
| [21 One portable identity, tenant-bound memberships and SSO](./21-one-sign-in-several-tenant-memberships.md) | Accepted; implemented |
| [27 A public visitor session is its own credential, bound to an origin and a Domain's records](./27-visitor-sessions-are-a-separate-credential.md) | Proposed |
| [30 Record reach is part of a role's grant, applied by the record's owner through Grid](./30-record-reach-on-grants.md) | Proposed |
| [16 Customer accounts are a kind of account, kept out of the staff application by four barriers](./16-customer-accounts-and-portal.md) | Accepted |

### Web boundary

| Record | Status |
| --- | --- |
| [34 Staff and public pages are separate sites, and the listener is the boundary](./34-two-sites-listener-boundary.md) | Accepted |
| [41 A reconnect resumes the live state its page mounted](./41-live-state-resumes-after-reconnect.md) | Accepted; implemented |
| [49 Pages open in place, and a page already shown is kept](./49-pages-open-in-place.md) | Accepted; opening in place is built, keeping pages is not yet |

### Personal data

| Record | Status |
| --- | --- |
| [05 Personal-data registry, data-subject requests and audit erasure](./05-personal-data-registry.md) | Proposed |

### Communication

| Record | Status |
| --- | --- |
| [26 Communication consent is an on-demand Core record](./26-communication-consent-in-core.md) | Accepted; implemented |
| [50 People choose where their notifications reach them, and any module can add a way](./50-people-choose-where-notifications-reach-them.md) | Accepted; channels, email and AI alerts built |

### Search

| Record | Status |
| --- | --- |
| [06 Record search at query time, in the owner's source](./06-query-time-record-search.md) | Proposed |
| [29 PostgreSQL's `pg_trgm` extension is allowed](./29-pg-trgm-is-allowed.md) | Accepted |

### Data

| Record | Status |
| --- | --- |
| [07 Hard-coded values and operator pick-lists](./07-hard-coded-values-and-operator-pick-lists.md) | Proposed |
| [08 Currencies as Core master data, and conversion always names its rate](./08-currencies-as-core-master-data.md) | Accepted; implemented |
| [11 Record references across modules](./11-record-references.md) | Proposed |
| [21 Tenant-defined custom fields stay "lite" and live in the owner's row](./21-tenant-defined-custom-fields.md) | Accepted; implemented |
| [28 Tenant customisation on shared servers](./28-tenant-customisation-is-data-on-shared-servers.md) | Accepted |
| [34 Tenant scripts run through operation contracts](./34-tenant-scripts-run-through-operation-contracts.md) | Accepted |
| [45 Tenants define record types as data](./45-tenant-defined-record-types.md) | Accepted |
| [31 Tenant watchers run after commit as one bounded principal that owners offer their own keys to](./31-tenant-watchers-run-after-commit-as-one-bounded-principal.md) | Proposed |
| [22 Shared products in Core, selling rules in Domains](./22-shared-products-in-core.md) | Accepted |
| [23 Shared documents in Core, business workflows in Domains](./23-shared-documents-in-core.md) | Accepted |
| [24 Shared activities in Core, private by default, reminded in the same module](./24-shared-activities-in-core.md) | Accepted; implemented |
| [52 Shared knowledge in Core, built AI-first with synchronous passage indexing](./52-shared-knowledge-in-core-ai-first.md) | Accepted |
| [48 Money is rounded once, on the line, by one shared rule](./48-one-money-rounding-rule.md) | Accepted |
| [51 Retail counter sales reuse Sales orders and cross Domains by events](./51-retail-counter-events-and-four-root-split.md) | Accepted |
| [38 One connection per unit of work, held by the host and passed down](./38-one-connection-per-unit-of-work.md) | Proposed |

### Business time

| Record | Status |
| --- | --- |
| [13 Work calendars are Core master data with four fixed day types](./13-work-calendars-in-core.md) | Proposed |

### Files

| Record | Status |
| --- | --- |
| [12 Malware scanning fails closed, through one Extension seam](./12-malware-scanning-fails-closed.md) | Proposed |
| [14 Resumable uploads stage on a Media disk, bound to the file's SHA-256](./14-resumable-uploads-stage-on-a-media-disk.md) | Proposed |

### Approval

| Record | Status |
| --- | --- |
| [15 Shared approval cases in Workflow](./15-shared-approval-cases-in-workflow.md) | Accepted; implementation in progress |

### Workflow

| Record | Status |
| --- | --- |
| [44 Workflow definitions are tenant configuration, edited in one shared step editor](./44-workflow-definitions-are-tenant-configuration.md) | Accepted |
