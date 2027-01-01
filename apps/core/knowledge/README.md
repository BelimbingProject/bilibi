# Knowledge

`core/knowledge` (`bilibi-knowledge`, service `core/knowledge.articles`) is the shared tenant knowledge base for how-to guides, company policies, partner documentation, support playbooks and external help answers, with synchronous passage indexing for cited AI answers ([ADR 52](../../../docs/architecture/decisions/52-shared-knowledge-in-core-ai-first.md)).

## What this module owns

- **Articles and revisions** (`core_knowledge_articles`, `core_knowledge_revisions`): lossless Markdown up to 32,000 characters, a direct `summary` (up to 500 characters), up to 10 natural `questions` weighted alongside `title`, audience ladder (`internal`, `partner` or `external`), `for_support` playbook mark (default `false`), category, up to 20 tags, freshness dates (`verified_at`, `review_due_on`), optional scheduled `publish_at` and `expires_at`, and `publish_on_approve`.
- **Synchronous passage index** (`core_knowledge_passages`): whenever a revision enters `published`, its headings are split into passages inside the same SQL transaction (~1,500-character packing target, 2,000-character maximum, fenced code blocks kept whole, deterministic heading slugs and per-language `pg_ts_config` stemming normalized with `bilibi_searchable`). When a revision leaves `published`, its passages are deleted in that same transaction.
- **Cited Q&A and citation verification** (`core.knowledge.ask`, `core.knowledge.customer.ask`, `core.knowledge.citations.check`): ranked passages at or above `knowledge.relevance_floor` (default 60%) with `citation_key`, `url`, character `span` and `verified_at`, or `no_answer` with its reason and redacted `gap_topic`.
- **Unanswered questions** (`core_knowledge_gaps`, `core.knowledge.gap.*`): deduplicated by `(tenant_id, audience, language, topic_hash)` with `ask_count`, PII-scrubbed `sample_question` (emails, phone numbers and 6+ digit IDs stripped; no customer or visitor identifier stored), optional checked `source` `base/records` pointer, 90-day retention, and automatic resolution when an article linked with `closes_gap_id` publishes.
- **Optional company approval** (`core.knowledge.approval` on `base/workflow`): `ApprovalAdapter::optional_approval` is `true`. With no published rule on `/workflow/approval-rules`, authors holding `core.knowledge.publish` finish in one audited write. That write publishes now when `publish_at` is empty or already due, and stores `approved` when `publish_at` is still in the future. Create, save and transition previews report that same status. Passages are indexed only when the revision enters `published`. When the primary company publishes an approval rule, `publish: true` submits to the policy seats, and final approval publishes when `publish_on_approve` is `true` and `publish_at` is due.
- **Related-record links** (`core_knowledge_links` via `base/records`): link articles to registered record kinds without cross-module foreign keys. Article visibility still applies when following a link. Unlink preview and removal require `core.knowledge.author`, `core.knowledge.view` and read access to the linked record. Pass the link ID or the exact stored record reference to `core.knowledge.article.unlink`. A reference to a merged record addresses only the link stored for that record.
- **Categories, templates, languages, translations and ratings** (`core_knowledge_categories`, `core_knowledge_templates`, `core_knowledge_languages`, `core_knowledge_votes`, `core_knowledge_views`) and private `base/media` attachments (`core_knowledge_files`) with bounded 4 MiB AI file reads (`core.knowledge.file.read`). The first saved language is the workspace default even when `is_base` is omitted or false, and its preview reports `is_base: true`. Saving the current default with `is_base: false` leaves it as the default. A later language stays off the default unless the caller asks for it. To make an existing language the default while keeping its name, send only its code and `is_base: true` to `core.knowledge.language.save`.

Citation keys use `knowledge:<article_id>@<revision_id>#<fragment>`. A heading uses its slug. An introduction passage uses `introduction:<start>-<end>` to distinguish its character offsets from a numeric heading. Verification also accepts legacy span keys.

**Write article** puts the unanswered question’s text in the editable title. The saved title is searchable. To republish an expired article, clear **Expires** or choose a future date and publish the new revision.

## Access, audience ladder and imported-data mapping

Audiences form a three-rung visibility ladder (`internal`, `partner`, `external`), paired with `for_support` for support-desk playbooks:

- **`internal`**: staff-only guides and policies. Setting `for_support = true` marks an `internal` article as a support playbook so ticket suggestions (`Knowledge::suggest_for_text`, and `ask` with `for_support: true`) find it while skipping HR or internal company policies (`for_support = false`).
- **`partner`**: guides for outside business accounts (suppliers, resellers, contractors), also visible to staff. Because the Platform today only distinguishes `AccountKind::Staff` and `AccountKind::Customer` (`base/tenancy`) with a single `portal_customer` role (`core/portal`), `partner` articles stay at **staff-only reach** until the Platform adds partner account identity, never widening to customer portal sessions.
- **`external`**: help articles visible to everyone signed in who may see the portal (`PortalScope` + `portal.knowledge.view`, while `knowledge.portal_enabled` is on), as well as staff and ticket suggestions.
- **Imported-data mapping**: map legacy `service` articles to `audience = 'internal'` with `for_support = true`, and legacy `customer` articles to `audience = 'external'`.

### Limiting a category to companies or roles

A category is open to all staff with `core.knowledge.view` until a knowledge manager (`core.knowledge.manage`) chooses who can read it, in **Categories** on `/knowledge` or with `readers` on `core.knowledge.category.save`.

| Question | Answer |
| --- | --- |
| Who can read a limited category | Staff who work in one of the chosen companies, or hold one of the chosen roles. One match is enough |
| Categories below it | Follow the limit above, and may add their own |
| Knowledge managers | See every category and its limit, and read the articles only when they are among the readers. They can add themselves |
| Customers, partners and bots | Read no limited category, whatever the audience says. Answers staff ask for with `audience: external` or `partner` leave it out too |
| A chosen company or role is deleted | The others stay. With none left nobody can read it, until a manager chooses again |
| The category is deleted | Under a limited category, its articles move up to that one. Otherwise they stay without a category, open to all staff |
| A change moves who can read | The dialog says so before saving, and the delete confirmation and operation previews do too (`effect`). Each article is named once, with everyone who loses or gains it. An article the manager cannot open is counted, not named |
| Where it shows | **Who can read**, beside Category, on the article, in the list and on a new article: who can read that article, customers included. The category picker and the Categories dialog say who can read the category, in the same words (`who_can_read` on `core.knowledge.category.list`). A limit above it is part of the sentence: "Staff with the Supply chain role who are also in Company A or have the HR role" |

- **One rule:** the SQL function `core_knowledge_closed_categories` (migration 005) names the categories a reader may not open, and [`readers.rs`](src/readers.rs) puts it into every read: lists, articles, drafts, revisions, search, global search, Grid and reports, record panels, attachments (also when asked of Media), citations, suggestions, `ask`, unanswered questions, translations, reviews and customer Help. SQL that reads `core_knowledge_*` tables elsewhere must apply it as well.
- **A closed article reads as missing,** so a refusal says nothing about it.
- **Moving an article:** its published revision decides, so its older revisions follow it into a limited category. A draft in a limited category shows readers outside it the published text, and nobody can edit over a draft they cannot see. The published text can still be unpublished. Everyone who could open it still can, because the text taken down goes on deciding while that draft waits (`taken_down_revision_id`, migration 006). A knowledge manager can delete the hidden draft: **Delete hidden draft** on the article page, or `hidden_draft` from `core.knowledge.article.get`. Deleting the latest revision of a limited article keeps the article in its category.
- **Translations are articles of their own.** Moving the source into a limited category leaves its translations where they are, so move them too.
- **Notices:** an author or requester who can no longer read the article is not told how its review or publishing went.
- **Writes need read access:** the same readers may create, edit, move, rate, link, translate or review articles there. Scheduled publishing is not a reader and continues.

### Who reads what

| Reader | Scope and capability | May read | Never sees |
| --- | --- | --- | --- |
| Staff and a staff person's AI | `Scope` + `core.knowledge.view` (`knowledge_editor`, `knowledge_publisher`, `tenant_owner`) | All published unexpired articles (`internal`, `partner`, `external`), drafts, revision history, passages, citations and gaps | [Categories limited to others](#limiting-a-category-to-companies-or-roles); other tenants; restricted fields on linked records |
| Portal account | `PortalScope` + `portal.knowledge.view` (`portal_customer`, while `knowledge.portal_enabled` is on) | Current published, unexpired `external` articles and [eligible attachments](#importing-restricted-attachments), plus own usefulness vote | `internal` and `partner` articles, drafts, expired revisions, staff names, total vote/view counts, linked records |
| Domain bot AI | System `Scope` + `core.knowledge.customer.view` only | Current published, unexpired `external` passages via `Knowledge::ask_customer` | `internal` and `partner` articles, drafts, revision history, or writes beyond `Knowledge::record_gap_in` |

- `core.knowledge.author` (`knowledge_editor`, `tenant_owner`): create and edit drafts, auto-fork revisions, attach files, link records and create translations.
- `core.knowledge.publish` (`knowledge_publisher`, `tenant_owner`): publish directly when no company approval rule is active, publish approved revisions, and execute scheduled due publication and expiry (`core-knowledge-publishing`).
- `core.knowledge.approve` (`tenant_owner`): decide submitted reviews, unpublish live revisions and mark translations up to date.
- `core.knowledge.manage` (`tenant_owner`): manage categories and who can read them, templates, languages, approval rules, unlocked drafts authored by other staff, gap dismissal and tenant knowledge settings.

### Importing restricted attachments

Set `core_knowledge_files.staff_only = true` on every restricted binding in the import migration. Existing rows and new uploads default to `false`. Forking a revision and changing its file list preserve the flag on retained files. Portal article and search responses omit restricted bindings, and the article download route refuses them. Eligible files still need Media clearance. A direct Media read can use another eligible binding to the same attachment ID on a current published external article. Use a separate attachment ID for the staff copy in that case.

### Restricting related-record writes

Register a `bilibi_knowledge::LinkWriteGuard` with `Contribution::new` under `bilibi_knowledge::LINK_WRITE_GUARDS`, using the exact Base Records kind as the contribution ID. Duplicate or unknown kinds fail at startup. Kinds without a guard keep the usual article and record checks.

The guard receives the caller’s proof client, fresh scope and resolved record reference. Use that client to check write access. Only `Ok(true)` permits the change. Preview and commit both check source records and inline links on creation, standalone links and unlinking by ID or reference. After a merge, new associations use the surviving reference, and unlinking applies the guard to the survivor. See the [walkthrough](examples/knowledge-walkthrough.rs) for a registration.

## AI-first operations

| Operation | Capability | Job |
| --- | --- | --- |
| `core.knowledge.ask` | `core.knowledge.view` | Answer a question in one read with ranked passages, `citation_key`, `url`, `span` and `verified_at`, or `no_answer` (`gap_topic`) |
| `core.knowledge.customer.ask` | `core.knowledge.customer.view` | External-only passage Q&A for a Domain bot system principal (no `audience` parameter) |
| `core.knowledge.citations.check` | `core.knowledge.view` | Verify up to 20 slug or span citations against live publication status |
| `core.knowledge.article.get` | `core.knowledge.view` | Read an article, its heading `outline_only`, or selected `sections` by slug |
| `core.knowledge.article.create` | `core.knowledge.author` | Create a guide (with `creates()`, `for_support`, inline `files`, `links`, `closes_gap_id` and one-step `publish: true`) |
| `core.knowledge.article.save` | `core.knowledge.author` | Update a draft or auto-fork a live guide, patch one section via `replace_section`, attach files and `publish: true` |
| `core.knowledge.file.read` | `core.knowledge.view` | Read a revision attachment allowed by Media up to 4 MiB (UTF-8 text or base64) |
| `core.knowledge.gap.record` | `core.knowledge.view` | Record an unanswered question (`without_approval`, PII-scrubbed, deduplicated) |
| `core.knowledge.gap.list` | `core.knowledge.view` | List unanswered questions ordered by `ask_count` |
| `core.knowledge.category.save` | `core.knowledge.manage` | Save a category and who can read it (`readers`: company and role IDs, `null` for all staff, left out to keep it) |

Staff answers link to the exact citation trace. Customer answers link to the signed-in Help article. Article reads return a URL for the exact revision.

Save, transition and delete require the revision ID and version from the same read. For `unpublish`, use the current published revision’s `revision_id` and `version`, even when a newer revision is scheduled. For a review-only submission, send `submit_for_review: true` on create or save, or transition to `in_review`. Review-only submissions require a published company approval rule. Use `publish: true` to follow the current company rule or publish directly when none exists.

## Pages, record panels and portal Help

Every application using the standard web host includes Knowledge through its declared [`bilibi-knowledge` dependency](../../web/Cargo.toml). Staff edits go through the same Knowledge operation contracts as AI writes (`PageContracts`, `Pending::None`).

- **Knowledge at `/knowledge`** (menu item `core.knowledge` under `core`): four addressable `Tab::patch` tabs (`Articles`, `Unanswered`, `Templates`, `Languages`), `+ Article` one-step creation and publication with file uploads, category management, gap writing and dismissal, reusable Markdown templates, language configuration and translations due for review.
- **Article page `/knowledge/articles/{id}`** and **citation trace `/knowledge/citations/{article}/{revision}/{start}/{end}`**: read first and edit in place (`InlineEdit`, `InlineChoice`, `InlineSection`, `bilibi_ui::Markdown`), tags picked from those in use on any of the tenant's articles or added as new ones (`MultiSelect`), automatic draft forking on live published articles, workflow transitions, usefulness votes, private attachment upload and download, `RecordPicker` related-record links, translations, revision history and [History](../../base/audit_views/README.md#history-of-a-page) for whoever may edit the article.
- **Record panels** (`company.knowledge` on `core/company`, `person.activity.knowledge` on `core/person`, and `record.knowledge` on Domain pages that mount the slot): list linked articles, link existing articles, remove links and create articles with the host record as their source.
- **Signed-in portal Help** (`/portal/help`, `/portal/help/articles/{id}`, `/portal/help/articles/{id}/files/{public_id}` and `PortalMenuVisibility` on `portal.help`): serves current published `external` articles and readable attachments to signed-in customers while `knowledge.portal_enabled` and installed [visibility hooks](#portal-help-contributions) allow access.

The Articles tab’s Audience filter shows only the selected audience. The staff list and record panels open the working revision. Global search opens the published article when a newer draft exists.

A translation review belongs to the exact revision. Its `certified_source_number` identifies the published source the reviewer checked. Editing the text or opening a new draft clears that review. An older article’s `parent_number` preserves its source history but cannot identify which text was checked.

To certify a translation, call `core.knowledge.localization.mark_current` with `core.knowledge.approve`, `core.knowledge.view` and the translation’s `article_id`. From the localization list, pass the published source’s `source_revision_id` and `source_version` as `revision_id` and `version`, and the translation item’s `revision_id` and `version` as `translation_revision_id` and `translation_version`.

Help search matches titles, summaries and article bodies. Staff sample questions and tags do not contribute to customer matches, including searches that exclude words.

When an installed [Help contribution](#portal-help-contributions) supplies your preferred language, Help shows matches in your exact locale first, then matches in the base language if the contribution supplies it. Matches in other languages still appear. Choose a language in the toolbar to see only matches in that language.

Attachment listings and downloads both apply [Media’s scan policy](../../base/media/README.md#policy-mediascanpolicy-global).

Portal downloads use the same Help permission as the article and stream through Media after the article and attachment checks. Customer votes use the portal account directly (`Pending::HumanOnly`, [ADR 16](../../../docs/architecture/decisions/16-customer-accounts-and-portal.md)). Each published revision counts at most one view per reader per day.

### Portal Help contributions

Register access checks under `bilibi_knowledge::PORTAL_HOOKS` (`core/knowledge.portal_hooks`). Update existing named `PortalVisibilityHook::check` functions to take `&'a dyn ProofClient` and `&'a PortalScope` and return `ProofFuture<'a, bool>`. The future can borrow both inputs for the duration of the check.

Register each `PortalHelpHook` with its own `Contribution::new` ID under `bilibi_knowledge::PORTAL_HELP_HOOKS`. Core checks Help access before calling any hook. Core logs contribution failures by ID and continues serving results. See the [walkthrough](examples/knowledge-walkthrough.rs) for registrations.

- `PreferredLanguage` receives `&dyn ReadClient` and the freshly verified `&PortalScope` to read the customer’s saved language. Return a `Vec<String>` containing one valid code, optionally followed by its base (for example, `de-AT` then `de`). An empty list means no preference. For the Help list and `Knowledge::portal_search`, Core consults the hooks when the language filter is unset. It skips invalid lists and ranks matches before pagination using the first valid nonempty list in module and contribution ID order.
- Each `Search` callback runs when the Help `filters` event changes the search to a nonblank value, including searches with no results. If the new text extends the previous text less than two seconds after the last change, Help updates the results and restarts the two-second window without calling the hook. Clearing the field resets that window. Core takes the first 200 characters, then trims whitespace before comparison and delivery. Opening a Help URL with a search term, updating URL parameters, refreshing, paging, changing only Topic or Language, and calling `Knowledge::portal_search` leave search activity untouched. The callback receives a borrowed SQL transaction, the tenant and person IDs, and the search text.
- `ArticleOpen` receives a borrowed SQL transaction, the signed-in `&PortalScope`, the article ID and the published revision ID after the article page renders successfully for an HTTP request. A new navigation or full browser reload can record another open. Socket mounts, live refreshes, votes and direct reads do not record opens.

For both activity hooks, write through the supplied transaction and return the corresponding `Change` records. Return an empty list to roll back quietly. Core attributes each contribution’s transaction to the signed-in customer and handles audit capture and commit.

Register a contribution only in an installed module that owns the corresponding portal feature. Use reader IDs and searches only for that feature. Keep search text out of logs and audit payloads. Declare any retained personal data through [Base Personal Data](../../base/personal_data/README.md) so access, erasure and retention apply.

## Privacy and scheduled work

- `core/knowledge.readers` (`base/personal_data`, kind `core.knowledge.rating`): locates, exports and erases a person's staff and portal votes and daily view rows while keeping anonymous aggregate counts on revisions.
- `core/knowledge.gaps` (`base/personal_data`, kind `core.knowledge.gap`): locates, exports and erases unanswered-question rows linked to a person record and clears `sample_question` in audit evidence.
- `core/knowledge.publishing` (`Reach::EachTenant`, every 5 minutes UTC, principal `core-knowledge-publishing`): publishes due `approved` revisions, expires elapsed `approved` and `published` revisions, and purges `core_knowledge_gaps` past their 90-day `expires_at` when not under legal hold.

## Proof

From the Platform root, run `scripts/run-walkthroughs.sh knowledge knowledge-category-readers`. The Knowledge walkthrough uses PostgreSQL 18 and Chromium. The [category readers walkthrough](examples/category-readers-walkthrough.rs) asks every read path for one limited article, as readers and as people outside. Add a new read path to its list. See the [walkthrough runner setup](../../../docs/runtime-parity.md#walkthroughs-in-ci).
