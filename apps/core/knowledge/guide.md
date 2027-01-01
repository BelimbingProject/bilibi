# Knowledge base guide

Use Knowledge to answer questions with exact citations, write or update company guides and policies in one call, and log unanswered questions so missing topics get written.

## 1. Answer a question with citations (1 read)

Call `core.knowledge.ask` with `text` and `audience` (`internal` for all staff policies, `partner` for partner and external guides, or `external` for portal-visible help only; pass `for_support: true` to narrow to support playbooks and external help). Cite returned passages by their `citation_key` (`knowledge:<article_id>@<revision_id>#<slug>`) and `url`.

When `answer` is `no_answer` (`no_match` or `below_floor`), call `core.knowledge.gap.record` with the question so staff see what is missing. `core.knowledge.gap.record` needs no confirmation prompt.

{{contract:core.knowledge.ask}}

{{contract:core.knowledge.gap.record}}

Keep citation keys intact. Introductions use character offsets in place of a heading slug.

## 2. Read one section, check citations or read an attachment

Pass `outline_only: true` or `sections: ["<slug>"]` to `core.knowledge.article.get` to read specific headings of a long guide without loading the whole Markdown body. Use `core.knowledge.citations.check` to verify stored citations and `core.knowledge.file.read` to read an attachment allowed by Media up to 4 MiB.

{{contract:core.knowledge.article.get}}

{{contract:core.knowledge.citations.check}}

## 3. Create or patch and publish in 1 write

- **New guide:** call `core.knowledge.article.create` with `title`, `summary`, `questions`, `body_markdown` and `publish: true` (set `for_support: true` on `internal` support playbooks; add optional inline base64 `files`, `links` and `closes_gap_id`). When no company approval rule is active, `publish: true` publishes and indexes passages immediately when due, or holds the revision as `approved` until `publish_at` when a future `publish_at` is set. When an approval rule is active, `publish: true` submits it to the company's reviewers.
- **Patch a live guide:** call `core.knowledge.article.save` with `article_id`, the active revision's `revision_id` and `version`, `replace_section: {"slug": "<slug>", "markdown": "## Heading\n..."}` (or updated fields) and `publish: true`. If the active revision is already published, `save` forks a new revision automatically in the same write. The same due-or-`approved` rule applies.

{{contract:core.knowledge.article.create}}

Save, transition and delete require the revision ID and version from the same read. For unpublish, use the live revision. Returning an expired article to draft starts a new revision.

{{contract:core.knowledge.article.save}}

## 4. Limit who can read a category

Call `core.knowledge.category.list`, then `core.knowledge.category.save` with the category's `category_id`, `version`, `name`, `parent_id` and `position`, and `readers: {"companies": [<company_id>], "roles": [<role_id>]}`. Staff who work in one of the companies or hold one of the roles can read it. `readers: null` opens it to all staff. Leave `readers` out to keep it. Needs `core.knowledge.manage`.

- Categories below follow the limit above.
- Customers and partners read no limited category.
- Leave `parent_id` out to keep the category where it is. `null` moves it to the top level, away from any limit above it.
- `who_can_read` on `core.knowledge.category.list` is the rule in words, with every limit above the category counted in.
- The preview's `effect` lists the articles the change moves, each in one entry: `count`, the first `titles`, `hidden_from` and `opened_to`. Tell the person before saving whenever it is not empty. `titles` is empty for articles they cannot open. `readable: false` means they will not be able to open the category's articles.
- `hidden_draft` on `core.knowledge.article.get` is a draft in a category you cannot read. A knowledge manager may delete it with `core.knowledge.article.delete`.
- An article you cannot read answers as not found.

{{contract:core.knowledge.category.save}}
