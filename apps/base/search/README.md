# Search

**Use it for:** making your records findable from the top-bar search, `/search` and agents.

**Not for:** a search box or search index of your own.

One search over the records of every mounted module, trimmed to what the person may open. The search box in the top bar, the `/search` page and agents all search through the operation `base.search.records` (ADR 01), so they find the same records. The decision is [ADR 06](../../../docs/architecture/decisions/06-query-time-record-search.md).

## Make a table searchable

One contribution and one migration in the module that owns the Grid table. The host, Menu and templates do not change.

1. **Migration.** Add a stored generated `tsvector` column built only from fields operators cannot restrict (the key, the label, `.protected()` fields), with the `simple` configuration, and a GIN index:

   ```sql
   ALTER TABLE companies ADD COLUMN search_vector tsvector GENERATED ALWAYS AS (
       setweight(to_tsvector('simple', bilibi_searchable(name)), 'A')
       || setweight(to_tsvector('simple', bilibi_searchable(coalesce(legal_name, ''))), 'B')) STORED;
   CREATE INDEX companies_search ON companies USING gin (search_vector);
   ```

   `bilibi_searchable` is Search's immutable wrapper of `unaccent` that also drops `.` and `&`, so accented and punctuated names match what people type; a kind that declares `.normalized()` has its query go through the same rules. For such a kind build every search vector with it, and the custom-values vector from `bilibi_searchable_json(custom_fields)`.

2. **Grid.** Select the column in the table's Grid `Source` and declare it as a hidden field: `Field::new("search_vector", "Search terms", FieldType::String).hidden()`.
3. **Contribution.** Depend on `base/search` (Cargo and descriptor) and submit one `Searchable`:

   ```rust
   static SEARCH: bilibi_search::Searchable =
       bilibi_search::Searchable::new("companies", "name", "search_vector", "/companies/{id}")
           .title_trigrams()
           .subtitle(&["phone", "legal_name"])
           .prefix(&["email"])
           .digits(&["phone"])
           .normalized()
           .state("status", &["archived"])
           .updated("updated_at");
   bilibi_search::contribute!("core/company", "company.search", &SEARCH);
   ```

To add title matches for typos and parts of words, use `.title_trigrams()` and index the protected title in the module's migration. Reuse the index if the list already has one on the same expression. When the Grid source always excludes soft-deleted rows, you can use the same predicate on the index.

```sql
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE INDEX companies_name_trgm
    ON companies USING gin (lower(bilibi_searchable(name)) gin_trgm_ops)
    WHERE deleted_at IS NULL;
```

| Part | Rule |
| --- | --- |
| `table` | A Grid table the contributing module owns; its id is the kind's id in settings and on the results page, its label the kind's name |
| `title` | Shown and protected (the label field usually) |
| `.title_trigrams()` | Matches the protected text title by substring and close spelling. Requires a GIN index using `lower(title)` (`lower(bilibi_searchable(title))` with `.normalized()`) and `gin_trgm_ops` |
| `subtitle` | Up to two fields; one the reader's role restricts is left out, one it masks shows only its partial value; a date or date-time shows as a date in the reader's display format and zone, and a pick-list field shows its label in the reader's language |
| `.normalized()` | The vectors and title index are built with `bilibi_searchable`, so matching ignores accents and `.` and `&`. Without it the typed text and the title are compared as they are |
| `.related(kind, id)` | Two protected text fields holding a `base/records` reference. The referenced record's live title is matched at query time (honouring that target's visibility, search normalization, title trigrams and merge redirects, with no stored name copy) and resolved per reader at render to lead the line under the title; when the reader may not view the related record, it neither matches nor appears. Target matching follows the reader's view permissions (Grid source and record page access) independently of `search.kinds` and `search.hidden_kinds`; a Domain's Grid source must hide any row its `RecordOwner` refuses, or declare the kind `.checked()`, whose titles are never matched through another record (and Search drops any related-only hit `Records::resolve_on` refuses to name). Both related-matching bounds use `MAX_RELATED_TARGETS` (200) ordered deterministically by key descending (`ORDER BY key DESC`): up to 200 matching target records per target kind, and (for multi-word queries split across the holder's own fields and the related record's title) up to 200 candidate holder rows per holder kind. If related-target matching trips the cost gate or statement timeout, Search rolls back its savepoint and falls back to direct matches so direct hits are never lost |
| `vector` | The hidden Grid field holding the `tsvector` |
| `prefix` | Up to four text fields that also match when they start with the query (a personal email or phone). A restrictable one takes part only for a reader no held role restricts or masks, as the Contacts search does |
| `digits` | Up to four text fields that also match a plain phone-like query (digits and phone punctuation, at least six digits after leading zeros): one number's digits must end the other's, so spaces, dashes, trunk zeros and a country prefix do not matter. A stored value under six digits never matches, and a masked or restricted field takes no part |
| `link` | A GET page route of the record, with `{id}` for the key. A hit is offered only to a reader that route admits |
| `state` | A protected field and the values that mean "no longer current". Such records stay findable and marked, and rank after current records in the same match tier |
| `updated` | A date or time the results page shows |
| `.custom(field)` | The hidden Grid field holding a stored generated `tsvector` of the row's tenant custom values (`jsonb_to_tsvector('simple', custom_fields, '["string"]')`, over `bilibi_searchable_json(custom_fields)` with `.normalized()`, GIN-indexed). The full query matches the built-in vector combined with the tenant's active text fields (text, long text, link, phone, email; [Custom Fields](../custom_fields/README.md#reports-lists-and-search)): both GIN indexes select candidates by any positive normalized term or any lexeme of the accepted plain-text alternative, and the combined vector applies every required word, phrase and exclusion, so an archived field, a code or a yes/no never matches. Its words rank lowest (weight D) |
| `.checked()` | Each match is also put to the record owner's read rule (`RecordOwner::authorize_many` of the table's `base/records` kind) before the kind is counted and listed, for an owner whose rule its Grid source cannot say in SQL, such as a record readable only when every record it links to is. Boot refuses it on a table that is no `base/records` kind. See [What a search does](#what-a-search-does) |
| `.off()` | Not searched until an operator turns the kind on |

Discovery refuses a malformed declaration and a second one for the same table. Boot refuses an unknown table, a table of another module, a field the table does not declare or of the wrong kind, and a link that is no page route or is public.

Another module that owns extra context for a searchable table it does not own (such as `core/affiliation` contributing a contact's current company and role to `persons`) submits a `bilibi_search::Subline` with `bilibi_search::contribute_subline!`. Its `SublineProvider` resolves per-hit `SublinePart`s (plain text the provider authorized, or `base/records` references that Search names through `Records::resolve_on`) inside the same `REPEATABLE READ` snapshot. When any contributed part resolves for a hit, those parts replace its fallback `subtitle` (up to two items); otherwise the hit keeps its own `subtitle`. Boot refuses a subline naming a table no module declared searchable.

## What a search does

- **Who may search.** Capability `base.search.records.list`, which Authz's built-in roles hold, Staff included (Core Administrator holds everything). A tenant grants it to its own roles. The search box shows records only to a person holding it; it searches pages for everyone.
- **What is searched.** A fresh Grid catalog for the scope keeps the tables the reader may read; a kind also needs its record page to admit the reader, the operator's settings to have it on and the person not to have hidden it. A direct deny or a revoked role takes a kind away on the next keystroke. There is no cache of grants.
- **One statement.** Each kind matches and ranks inside its owner's Grid source with the scope's tenant, user and selected company bound, so tenant, soft delete and company filters apply with the match. The branches merge by rank, then group by kind (see Ranking). The read is repeatable-read, writing only the owners' access decisions for related records, with Grid's statement and lock timeouts and an estimated-cost check before it runs.
- **Matching.** The first 200 characters and 8 words count. Words are runs of letters and digits, lower-cased and bound; what a person typed never becomes `tsquery` syntax. Each word matches the start of a word (`acm` finds Acme) and every word must match; `"a phrase"` matches in order and `-word` leaves records with it out. `%`, quotes and `&|!:*` are literal and never error. A plain lookup (no phrase, no `-word`) also matches the whole text as PostgreSQL's parser reads it (`plainto_tsquery`), the same way the stored vector was built, so a name or code kept as one token with its punctuation is found when typed in full: `Amazon.com`, `abc-123`, `PO-2024-001`, `acme/west`. Owners with their own word search reuse `bilibi_search::terms` (`Terms::query` and `Terms::plain`), or `normalized_terms` for a vector built with `bilibi_searchable`.
- **Accents and punctuation.** For a `.normalized()` kind the stored vectors and the query both pass through `bilibi_searchable` (immutable `unaccent`, with `.` and `&` dropped), so `muller` finds Jürgen Müller, `bb plastics` finds B.B. Plastics, and an accented name is found typed with or without its accents. An owner's migration builds its vector from the same function.
- **Title matches.** For a kind with `.title_trigrams()`, a plain lookup with at least three letters or digits can match a literal part of the title or a close spelling. Every query word must match for a close spelling. For example, `custmer` finds Customer Services and `stom` finds Customer Services. Quoted phrases and exclusions use the full-text rules.
- **Ranking.** An exact title comes first, followed by full-text and field-prefix matches, then title substrings and close spellings. Within each tier, current records come first. Full-text matches use `ts_rank_cd` and the owner's field weights, and close spellings use trigram similarity. The kind's boost multiplies the score, then newer records break ties. Results keep each kind's hits together and order the kinds by their best hit. On a results page a kind's group can continue on the next page.
- **Fresh.** The vector is a generated column of the owner's row, so a record is findable as soon as its write commits. There is no index to keep in step.
- **Checked kinds.** A kind declared `.checked()` has its matches ranked first in one statement, keys only and at most 2,000, then put to its record owner best first in the same snapshot (`Records::readable_many`, one owner call per 100 keys), in batches (from 20 for the search box, doubling each round up to 500; 500 for a results page). Asking stops once enough are readable (the search box's few, or a results page's count bound) or the keys run out. The statement then ranks, counts and pages only the keys the owner admitted, so a count, a page and the search box never hold a record the reader may not open, and pages stay full. When more than 2,000 matched and too few were readable, the kind's count says "or more" (`capped`). Its titles are not matched through a record that points at it (`.related`): that record is found by its own words, and still shows the title to a reader who may open it.
- **Bounded.** A query that matches too many records to rank within the bounds returns no hits and asks for another word. Results pages count up to 500 matches per kind ("500+").
- **Private.** Query text is not stored or logged, and audit records no search event. Each search logs two capability decisions, the contract's and the owner's own, plus those of owners asked to name related records, check a checked kind's matches or enrich sublines.

## Callers

| Caller | Where | What it shows |
| --- | --- | --- |
| Search box | Shell embed `shell.search.records`, rendered into the top bar's search dialog between Pages and Account (`bilibi_ui::SearchRecords`); calls `base.search.records` with `mode: suggest` | The best few records of each kind once the query is long enough; Enter or a click opens one; "All results" opens `/search` |
| Results page | `/search?q=…&kind=…` (`FlexTable` on `ListState`); calls `base.search.records` | Every hit, grouped by kind as the search box groups them, with a kind filter counted per kind; the address is shareable |
| Own settings | `/settings/search`, the Search tab of My Settings | A tick per kind the person may search, to keep it in or out of their results |
| Agents | Operation `base.search.records`, guide `base.search` | The same page of hits: kind, record_kind, id, title, detail, state, link, updated, and the counts; `mode: suggest` gives the search box's few of each kind. `kind` is the search kind (the Grid table id, also the key of the search settings); `record_kind` is the spelling a record reference uses, such as a write's `related.kind`, when the kind is registered with `base/records`. A request may pass either spelling in `kind`. Read a hit through its kind's own operations |

## Settings

| Key | Scope | Default | Meaning |
| --- | --- | --- | --- |
| `search.kinds` | Global, tenant, company | `{}` | Kinds on or off over each kind's default: `{"companies": false}` |
| `search.boost` | Global, tenant, company | `{}` | A kind's ranking multiplier, 0.1 to 10: `{"persons": 2}` |
| `search.min_chars` | Global, tenant, company | 2 | Characters before the search box looks for records |
| `search.suggestions` | Global, tenant, company | 5 | Records of each kind the search box shows |
| `search.hidden_kinds` | User | `[]` | Kinds the person keeps out of their own results (their Search tab) |

The operator edits the first four on System Settings, for every tenant (Global), for its own tenant (This tenant) or for one company; the person edits the last on My Settings. A search reads them for the current workplace, falling back to the tenant's values when there is no desk or the company directory refuses it.

## Not in this phase

Typo tolerance and matching inside a word for kinds that do not opt in with `.title_trigrams()`, and for text other than the title; scripts written without spaces, stemming per language, synonyms, highlighted snippets, facets beyond kind, saved searches and alerts, usage reports, semantic search and any external engine. Advanced list filters belong to `ListState`.

## Runtime checks

No unit tests. On a disposable database with the walkthrough fixture, signed in at the exact `APP_ORIGIN`:

| Case | Expected |
| --- | --- |
| Type `acm` in the top bar's search | Companies whose name, code or legal name has a word starting with "acm", under Companies; matching pages above |
| Type `muller` or `bb plastics` | Jürgen Müller, B.B. Plastics: accents and dots inside names are ignored |
| Type a company's phone as the caller display shows it, `03-7722 1900` | The company whose `+60 3-7722 1900` ends in those digits |
| Type a company's email, `accounts@tansons.example` | The company with that email |
| Type a word of an activity's subject, `quotation`, or of its related company or contact's name, `muller` | The call or task, under Activities, with its related record (when you may view it) and date; for an assignee or guest who cannot view that related record, searching the related name returns nothing and the subline omits it |
| A contact's email start, as a reader whose role restricts email | No contact by email; with the restriction lifted, the contact |
| The same, as a reader whose role masks email | No contact by email; by name, the contact |
| Revoke a kind's list capability, type again | The kind's group and count are gone without signing in again |
| Rename a record, search the new name | Found at once |
| `/search` for a word several kinds match | Each kind's hits together, best first; the kinds in the order of their best hit, as in the search box |
| Type a query, change it and press Enter before the answer comes | The earlier query's records are gone at once; Enter opens nothing of them |
| `%`, `'"`, `&|!:*`, 1,000 characters | Results or none, never an error |
| Turn a kind off (`search.kinds`), hide another (Search tab) | Both leave the box, `/search` and `base.search.records` |
| A checked kind's record that links to a record the reader may not read, searched by a word only it has | Not in the box, on `/search` or from `base.search.records`, and not counted; a reader who may read every linked record finds it |
| `EXPLAIN` of the statement | The GIN index of each kind is used |
