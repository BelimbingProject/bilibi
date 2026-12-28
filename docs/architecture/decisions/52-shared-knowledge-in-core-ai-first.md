# ADR 52: Shared knowledge in Core, built AI-first with synchronous passage indexing

**Document Type:** Architecture Decision Record
**Status:** Accepted
**Agents:** antigravity/gemini-carbon-high (author)
**Scope:** Shared knowledge articles, synchronous passage indexing, optional Workflow approval, record links, unanswered-question capture and AI-first operation contracts in `apps/core/knowledge`
**Last Updated:** 2026-12-27

## Context

Every business keeps how-to guides, policies and standard answers: an HR leave policy, a warehouse receiving SOP, a billing FAQ, a support playbook or a customer help article. People, Finance, Factory, Supply Chain, Commerce and customer-service Domains all need to write, link, search and cite those guides without depending on another Domain or keeping separate article tables.

People and their connected AI assistants read and maintain a knowledge base differently from a file library ([ADR 23](./23-shared-documents-in-core.md)). An AI assistant answering a colleague or a customer needs ranked, language-stemmed passages with exact revision and section citations immediately after an article is published, must draft or patch one section of a live guide and publish in a single operation when no approval policy applies, and must record unanswered questions without confirmation prompts or personal identifiers so writers know what is missing. Keeping passage indexing in a separate asynchronous copy introduces queue lag, extra tables and stale answers, while requiring company approval rules before first publication blocks new workspaces on day one.

## Decision

**Place shared knowledge and synchronous passage retrieval together in `apps/core/knowledge` (owner `core/knowledge`, crate `bilibi-knowledge`), aligned strictly to the four-root topology (`Base ← Core ← Domains ← Extensions`).**

### Four-root placement

| Layer | Responsibility |
| --- | --- |
| Base (`apps/base/*`) | Cross-cutting mechanisms only: `base/workflow` status history and optional company approvals, `base/media` private scanned attachments, `base/records` cross-module references, `base/search` global search normalization, `base/agent_api` operation contracts and inline file staging, `base/bulk_data` CSV and JSONL import and export, `base/grid` flexible columns, `base/schedule` and `base/queue` due publication and retention sweeps, and `base/personal_data` privacy stores. No article or passage tables enter Base. |
| Core (`apps/core/knowledge`) | Owns articles, revision history, synchronous heading-split passages, citation verification, unanswered-question gaps, hierarchical categories, tags, Markdown templates, enabled languages and translations, usefulness votes and daily view counts, private attachment bindings, generic `base/records` links (`core_knowledge_links`), staff and `PortalScope` customer reads, and a `core/knowledge.portal_hooks` consumer registry so Core never names a Domain. The module descriptor depends on `core/portal` (the `portal_customer` role and the signed-in portal boundary). Primary-company approval uses `base/tenancy` parties and `base/workflow`. Privacy queries `users.person_id` in SQL and does not declare a `core/company` or `core/user` crate dependency. The module also contributes its staff workspace and customer Help to the Platform web app. See the [Knowledge contract](../../../apps/core/knowledge/README.md). |
| Domains (`apps/domains/*`) | Domain workflows, record-specific prefill assembly (masking restricted fields before calling `Knowledge::draft_from`), contextual suggestions (`Knowledge::suggest_for_text`), portal deflection hooks contributed to `core/knowledge.portal_hooks`, and automated customer bots calling `Knowledge::ask_customer` under a system principal granted `core.knowledge.customer.view` only. Domains may depend on `core/knowledge` and never on one another. |
| Extensions (`apps/extensions/*`) | Malware scanners bound to `base/media`, and any future optional vector or external search adapter behind `base/ports` that leaves lexical retrieval working when unmounted. |

### AI-first model and synchronous passages

1. **Structured revision facts alongside lossless Markdown.** Each revision stores `title` (up to 255 characters), `summary` (direct 1–2 sentence answer, up to 500 characters), `questions` (`text[]`, up to 10 natural question phrasings weighted `'A'` beside `title`), lossless `body_markdown` (up to 32,000 characters), `audience` (`internal`, `partner` or `external`), `for_support` (`boolean`, default `false`), optional `category_id`, up to 20 `tags`, freshness dates (`verified_at`, `review_due_on`), optional scheduled `publish_at` and `expires_at`, and `publish_on_approve` (default `true`).
   - **Audience ladder (`internal`, `partner`, `external`).** `internal` is staff-only (`internal` queries see `internal`, `partner` and `external`). `partner` is for outside business accounts (suppliers, resellers, contractors) and is also visible to staff; because the Platform today only distinguishes `AccountKind::Staff` and `AccountKind::Customer` (`base/tenancy`) with a single `portal_customer` role (`core/portal`), `partner` articles remain at staff-only reach until the Platform adds partner account identity, never widening them to ordinary customer portal sessions. `external` is visible to everyone signed in who may see the portal (`PortalScope` + `portal.knowledge.view`, plus staff).
   - **Support-use mark (`for_support`).** Support-only playbooks use `audience = 'internal'` with `for_support = true` so ticket and conversation suggestions (`Knowledge::suggest_for_text`, and `ask` filtered with `for_support: true`) find support playbooks and `external` help articles without suggesting internal HR or company policies (`for_support = false`). Imported data maps legacy `service` to `audience = 'internal'` with `for_support = true`, and legacy `customer` to `audience = 'external'`.
2. **Synchronous publish-time passage indexing.** Whenever a revision enters `published`, `core/knowledge` splits its Markdown headings into `core_knowledge_passages` inside the same database transaction (~1,500-character packing target, 2,000-character ceiling, fenced code blocks kept whole, deterministic heading slugs such as `## Reset 2FA` → `reset-2fa`, and per-language PostgreSQL `pg_ts_config` stemming normalized through `bilibi_searchable`). When a revision leaves `published` (superseded, unpublished or expired), its passage rows are removed in that same transaction, and reads always enforce `expires_at > now()` live. There is zero indexing lag, no separate copy table and no sync worker.
3. **One-read and one-write AI operations.**
   - `core.knowledge.ask` returns ranked passages with verifiable citations or explains why no answer met the relevance floor.
   - `core.knowledge.customer.ask` (`Knowledge::ask_customer`) fixes the audience to `external` and admits only a system principal holding `core.knowledge.customer.view` (never granted to staff roles), keeping `internal` and `partner` articles unreachable from customer bots ([ADR 34](./34-one-shot-model-calls-through-configured-providers.md)).
   - An AI can read one section without loading the whole article, verify saved citations and read attachments through the [Knowledge operation contracts](../../../apps/core/knowledge/README.md#ai-first-operations).
   - `core.knowledge.article.create` declares `creates()` (enabling `$ref` multi-step plans and `base/bulk_data` imports), stages inline or uploaded files via `prepare_with_files`, links related records and `closes_gap_id`, and, when `publish: true` and no company approval rule is active, publishes now unless `publish_at` is still in the future (that revision stays `approved` until it is due; previews report the same status).
   - `core.knowledge.article.save` edits an existing draft or auto-forks a new draft from a published article, supports targeted `replace_section: {slug, markdown}` edits, and publishes or submits for review in one write when `publish: true`.
4. **Optional company approval through Workflow.** `core.knowledge.approval` opts into `ApprovalAdapter::optional_approval` (`true`). With no published rule on `/workflow/approval-rules` (the default, or after turning approval off), authors holding `core.knowledge.publish` (`knowledge_publisher` and `tenant_owner`) finish in one audited transaction: published now, or `approved` until a future `publish_at`. When an administrator publishes a rule for the primary company, `publish: true` routes to the policy's seats on `/workflow/approvals` without forcing a hand-picked reviewer, and the final approval publishes automatically when `publish_on_approve` is `true` and `publish_at` is due.
5. **Unanswered questions without friction or personal identifiers.** `core.knowledge.gap.record` declares `WriteHandler::without_approval`, letting a staff member's AI at any review level (and Domain bots via `Knowledge::record_gap_in`) log an unanswered topic without confirmation. Rows deduplicate open misses on `(tenant_id, audience, language, topic_hash)`, increment `ask_count`, scrub email addresses, phone numbers and 6+ digit identifiers from `sample_question`, store no customer or visitor identifier, expire after 90 days under `core/knowledge.publishing`, register under `base/personal_data` (`core/knowledge.gaps`), and resolve automatically when an article linked with `closes_gap_id` publishes.

## Rejected alternatives

- **Keep knowledge in a Domain.** Other Domains (People, Finance, Factory, Supply Chain, Commerce) cannot depend on a sibling Domain, forcing either an unwanted Domain installation or duplicate guide tables.
- **Place knowledge in Base.** `Base → Core` is forbidden, and knowledge uses the `core/portal` account boundary and owns business records and their screens ([ADR 23](./23-shared-documents-in-core.md), [ADR 24](./24-shared-activities-in-core.md)).
- **Separate passage retrieval module with asynchronous queue sync.** Adds up to five minutes of lag after publication, duplicates article metadata, and requires reconcile jobs for something PostgreSQL indexes synchronously in milliseconds on publish.
- **Mandatory approval setup before first publication.** Blocks every new workspace with an administrative dead end until rules are configured, without preventing an irreversible loss (every revision and transition is audited and reversible by unpublishing).
- **Collapse audiences or mix support playbooks with HR policies.** A three-rung visibility ladder (`internal`, `partner`, `external`) plus the `for_support` playbook mark keeps HR policies out of ticket suggestions while keeping support playbooks and `partner` guides isolated from `external` customer portal readers.
- **Store raw unanswered questions or bare keyword tokens only.** Raw text risks retaining personal identifiers typed into a question, while bare tokens strip the question structure authors need to write a clear answer; scrubbing emails, phone numbers and 6+ digit IDs with a 90-day expiry preserves human meaning safely.

## Consequences

- Each tenant on the standard web host gets one [Knowledge workspace](../../../apps/core/knowledge/README.md#pages-record-panels-and-portal-help) through the host’s Core composition ([ADR 25](./25-core-modules-on-demand.md)).
- Authors and AI assistants publish or patch a section in one write by default, while regulated tenants can switch on multi-seat approval rules on `/workflow/approval-rules` without changing code or caller contracts.
- Existing official catalogue Domains require no changes (`Breaking: no`) and can mount knowledge links on their records as needed.

## Revisit when

- The Platform adds first-class partner account identity distinguishing outside business accounts (suppliers, resellers, contractors) from customer portal accounts, so `partner` articles can open to authenticated partner sessions without widening to customers.
- Tenants require opt-in anonymous public help articles served through `base/public` (`PublicScope`) outside signed-in `PortalScope`.
- Optional semantic or hybrid vector reranking is introduced behind an Extension port alongside the built-in lexical passage index.
