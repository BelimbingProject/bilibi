# ADR 45: Tenants define record types as data

**Document Type:** Architecture Decision Record
**Status:** Accepted
**Agents:** claude-code/fable-5.2 (author)
**Scope:** Record types, lists of choices, links, formulas and scripts that a tenant adds without a release. Amends [ADR 21](./21-tenant-defined-custom-fields.md).
**Last Updated:** 2026-12-15

A tenant (one customer business on an installation) can add a record type, such as a deal or a tool on loan, without a release. People and AI bots then work on the same rows, through the same list, record page, reports and operations. The owner accepted this record on 2026-12-15 and decided the five choices below as recommended. Nothing is built yet: the build follows the [build slices](#build-slices), starting with slice 1.

## Choices the owner decided

| # | Choice | Decision | Option not chosen, and why |
| --- | --- | --- | --- |
| 1 | The words in the interface | **Custom records**, and each kind is a **record type**. The Custom fields page already says "record type", so people learn one word. | "Lists" or "Trackers". A second word for the same thing would split the meaning. |
| 2 | Who may define a record type | People who hold one new capability (access key). The Tenant Owner role holds it, and a tenant may grant it to any role. A bot defines as the person it acts for. | Every staff member. A new record type adds a menu item for other people and decides who sees the rows, so the tenant should choose who does that. |
| 3 | Who may see and change rows | Each record type gets capabilities of its own (view, add, edit, delete) on the Roles page, each with a reach of mine, my team or all ([ADR 30](./30-record-reach-on-grants.md)). The person who defines the type names the roles in the same step. | One shared capability for all custom records, plus a list of roles kept on each type. Access would be managed in two places, and a role could not have "own deals" together with "all loans". |
| 4 | Formulas | A small formula language like the one in a spreadsheet. Bilibi works out the value when a row is saved and stores it. | JavaScript for formulas too: each run starts a separate sandbox process ([ADR 34](./34-tenant-scripts-run-through-operation-contracts.md)), which is too slow for every row of an import. Working the value out on each read: lists, reports and watchers would each have to run formulas, and a sort could not use a stored value. |
| 5 | Where to start | Slice 1, lists of choices that a tenant creates. It is small, and it fixes a problem that exists today: a "Stage" field on Companies has no choices of its own. Then slice 2. | Record types first. Slice 2 would then have to carry slice 1 as well, in one large pull request. |

## Context

**Records are fixed today.** A tenant can add custom fields to Contacts, Companies and Documents only (ADR 21). Nobody can add a record type, and a choice field must use a list that a module declared in code. Two cases show the cost:

- A salesperson has two deals with one company. Stage and value are fields on the company, so the second deal overwrites the first.
- A store-keeper lends out a tool. Bilibi has no place for a loan, so there is no list of what is out.

**The owner decided the direction on 2026-12-14 and accepted this record on 2026-12-15.** Each tenant defines record types as data, so that people and bots share one truth. The owner also refused the limits that the study behind this record proposed (no formulas, no code, one link only, nothing to do with money, stock or tax), because they were friction without a reason.

**Two earlier decisions still hold.** Tenant customisation on a shared server is data, and a tenant never changes the database layout ([ADR 28](./28-tenant-customisation-is-data-on-shared-servers.md)). Daily work has a page, while setup may be done through AI and inspected on Customisations ([ADR 33](./33-pages-for-business-actions-and-customisations.md)).

**A trial runs in parallel with this record.** The study also proposed a measured trial, and that trial is running on a disposable copy of Bilibi. The owner accepted this record without waiting for the result, and the result may still change the design below.

This record covers record types only. Playbook pages for bots and a shared bot identity, raised in the same study, are separate decisions.

## Decision

### The rule for limits

**A thing is allowed unless there is a concrete reason against it, and this record names the reason.** That gives three kinds of answer below: allowed, done through the module that owns the figure, or not allowed for a stated reason. Every size limit is a setting with a default, and says what it protects.

### A record type is data, and it uses the parts that exist

- **One new on-demand Core module** (working name `core/custom_record`, [ADR 25](./25-core-modules-on-demand.md)) owns the definitions and the rows of every record type. One shared table holds the rows, with the field values in one JSON column on each row, as ADR 21 does for custom fields.
- **A record type enters each shared registry at run time.** Grid, Base Records, Search, Custom Fields, Authz, Menu, Bulk Data and Watchers each keep a list that modules fill in code. Each gains one hook through which the new module supplies the record types of a tenant, the way Custom Fields supplies columns to Grid today and Reports supplies panels to the dashboard. No second list, report, search or access system is built.
- **New field kinds belong to Custom Fields.** Contacts, Companies and Documents therefore get formulas, required fields, unique fields and the rest as well.

### What a tenant gets

| Topic | Decision | Built on |
| --- | --- | --- |
| Who may define | Choice 2. Defining is done on a page under Administration › Customisations or through a bot. Both call the same operations, and a bot shows a dry run first. | Customisations, Agent API |
| Fields | The eleven kinds that exist, plus money (an amount with a currency), date and time, staff member, several records, formula, roll-up and automatic number. A field can be required or unique. One field is the title. | Custom Fields, Core Currency |
| Lists of choices | A tenant creates a list, then adds, renames, reorders and retires values. A choice field can depend on another choice field. Module code never names a list that a tenant created. | Pick-lists ([ADR 07](./07-hard-coded-values-and-operator-pick-lists.md)) |
| Stage | One choice field can be marked as the stage. The record type says which stage values count as closed, so "open deals" has a meaning. Allowed moves and approvals come from Workflow in slice 8. | Pick-lists, Workflow |
| Links | A field points at one record or several, of any kind: a contact, a company, a product, a document, or a row of another record type. No limit on how many record types link together. A row can belong to another row, such as a line under an order. Tasks, notes, files and documents attach to a row as they do to a company. | Base Records ([ADR 11](./11-record-references.md)), Activities, Media, Documents |
| Pages | One menu item, one list and one record page for each record type. The record page reads first and edits in place. It shows the fields in the order and under the headings that the definer chose, then related rows, activities, files and history. The page of a linked record, such as a company, lists the rows that point at it. | Shared UI, Menu, Menu order |
| Views | Saved views of the one list, shared with everyone or with roles: a table, a board by a choice field, and a calendar by a date field. A drag on the board is the same edit as on the record page. | Grid shared views, Board, Calendar |
| Reports and cards | A record type is a table in Reports: rows, summaries, charts, exports and scheduled delivery. A saved report is the dashboard card. An administrator can also place a card for a role, which each person may then move or hide. | Reports, Dashboard |
| Search | The top-bar search and bots find rows by title and by text fields. A reader finds only rows that they may see. | Search |
| AI operations | One set of operations with the record type as an input: read, list, create, update, delete, restore and undo for rows, and define, change, archive and restore for record types. Operation names never carry a business word. Each record type carries a short note, in the words of the tenant, on how it is used. Bots read the note with the definition. | Agent API ([ADR 01](./01-agent-first-operations.md)) |
| Formulas and check rules | A formula reads fields of the same row, fields of a record one link away, and totals over the rows that link to this row. It has no loops, so it always finishes. A check rule is a formula that must be true, with the message people see when it is not. Check rules run in every save, whether from a page, a bot or an import. | Custom Fields |
| Scripts and watchers | The module offers watchers these events: a row is created, changed, moved to a stage, deleted, or a date on the row is reached. It offers these actions: create a row, change fields, move the stage. An approved script can also be a named button on the record page, a row action and an operation for bots. | Watchers ([ADR 31](./31-tenant-watchers-run-after-commit-as-one-bounded-principal.md), ADR 34), Schedule |
| Access | Choice 3. A field can be withheld from roles on Field Restrictions. A formula that reads a withheld field is withheld from the same roles. A tenant grants automation access to each record type separately. A record type is either shared across the tenant or filed by company ([ADR 19](./19-company-work-access-and-page-scope.md)). | Authz |
| History | Every save records who changed what, and whether a bot did it. The record page shows it. | Audit, Audit views |
| Undo | Anyone who may edit a row can put back the values from before a change, while nobody has changed the row since. A deleted row can be restored. An import can be undone as a whole. A change to a record type is undone on Customisations. For a script run, each change to a custom record is undone in the same way, and an effect in another module is corrected by that module. | Audit, Bulk Data, Customisations |
| Import and export | Import from CSV, JSONL or Tabular JSON through the normal create operation, so check rules apply. Export to CSV. Set one field on many rows. A setup pack carries record types, with fields, lists, views and check rules, to another tenant. It never carries rows. | Bulk Data ([ADR 39](./39-universal-ai-bulk-imports.md)), Setup packs |
| Personal data | The definer marks a field as personal. Email and phone fields always are. A record type can name the contact that a row is about. A privacy request then finds the rows about that contact, puts them in the export, and clears the personal fields in the row and in the history. This ships in slice 2, with the first row. | Personal data, Privacy ([ADR 05](./05-personal-data-registry.md)) |

### Done through the owning module

A custom record may hold money, quantities and tax figures. Some results belong to a module that keeps other figures in step, and a custom record reaches them by calling the operation of that module from a button, a watcher or a bot. The row then keeps a link to what the module created.

| To do this | Go through | Reason |
| --- | --- | --- |
| Post money to the books, for example an invoice or a payment | The Finance operation | Debits and credits must balance inside one save, by the module that owns the book. A money field on a custom record is a figure, not a posting. |
| Change stock on hand | The Supply Chain operation | Stock on hand is the total of the movements that module records. A number typed elsewhere would disagree with it. |
| Issue a number that the law requires to have no gaps, or send an e-invoice | The Finance operation | The module that files the document owns the number series. |
| Send data outside Bilibi | An outbound action with an approved destination and approved fields | ADR 34: a person approves where the data goes. |
| Decide an approval or grant access | A person, on the Approvals or Access page | ADR 31: automation never does either. |

### Not allowed, with the reason

| Not allowed | Reason |
| --- | --- |
| A real table or column for each record type | A tenant would change the database that every tenant on a shared server uses (ADR 21, ADR 28). |
| Free HTML, CSS or JavaScript in a page | Staff pages share one web address, so script from a page could act as the person who is signed in. Pages are built from shared parts, and the layout is data. |
| A script that runs inside a save | A script starts a separate sandbox process and may run for up to a second (ADR 34) while the row is locked. Logic inside a save is a formula or a check rule. A script runs from a button, or after the save as a watcher. |
| A script that no person approved, or an AI prompt as the rule that runs | ADR 28 and ADR 34: a script acts with access that somebody granted, so a person approves the exact version. |
| A separate list of people on each row | ADR 30: every list would pay a lookup for each row and group. Reach of mine, my team or all uses fields that the row already has. |

### Changing a record type that holds rows

| Change | What happens to the rows |
| --- | --- |
| Rename the record type, a field or a choice | Nothing. Keys and codes never change, and a key is never reused (ADR 21). |
| Add a field | Older rows show the field empty. A bulk update can fill it. |
| Archive a field or a record type | The values stay stored. Restore brings them back. |
| Make a field required | The rule applies when a row is created or when that field is edited. Older rows with the gap stay editable, and a ready filter lists them. |
| Make a field unique | Bilibi refuses while two rows hold the same value, and lists those rows. |
| Change the kind of a field, such as text to number | Never in place. Bilibi adds a new field, copies the values that convert, lists the values that do not, and archives the old field. |
| Change a formula | A queued job recalculates the rows. A formula that uses the current date, or reads a record that another module owns, is also refreshed at least once a day. |
| Add or change a check rule | The rule applies to later saves. Rows that already fail are listed, not blocked. |
| Retire a choice | Rows keep the value, marked as retired. |

Every change to a record type is a new version, shown in History and reversible on Customisations.

### Moving to a typed module later

When a Domain ships a typed module for the same thing, the tenant converts the rows; nobody rebuilds them. The conversion is an import through the create operation of the typed module, so that module checks every row. Each old row is archived with a link to the new record, and nothing is deleted. Base Records gains a redirect from the old row to the new record, so tasks, documents and links that pointed at the old row open the new one. The import can be undone while the undo period lasts.

### Existing data survives

- This record adds tables and field kinds. It changes no stored custom field, key or value.
- A later release that changes how rows are stored ships a migration that converts every row.
- A field or a record type is archived, never dropped. Stored values keep the key they were written under.

### Build slices

Each slice is usable alone and ships with proof in the browser. The hours are rough estimates and nobody has tested them.

| # | Slice | A tenant can then | Agent hours |
| --- | --- | --- | --- |
| 1 | Lists of choices that a tenant creates, and dependent choices | Give "Stage" on Companies real choices | 15 to 25 |
| 2 | Record types: storage, operations, access, list, record page, menu item, links to one record, search, history, undo, personal data | Keep deals or loans as rows, by hand or through a bot | 70 to 100 |
| 3 | Board and calendar views, reports over record types, a card placed for a role | Show the pipeline by stage on the team dashboard | 30 to 45 |
| 4 | Links to several records, rows under another row, related rows on both pages | Keep an order with lines, and see deals on the company page | 30 to 45 |
| 5 | Formulas, roll-ups, check rules, required and unique fields, automatic numbers, money fields | Total the lines of an order, and refuse a loan with no due date | 40 to 60 |
| 6 | Import, export, bulk update, setup packs | Bring a spreadsheet in, and copy a setup to another tenant | 20 to 30 |
| 7 | Watcher events, actions and lookups, script buttons, "date reached" | Get a task when a loan is overdue, with no bot awake | 35 to 50 |
| 8 | Allowed stage moves and approvals | Require a manager to approve a large deal | 25 to 40 |
| 9 | Conversion to a typed module | Move deals into a sales module when one ships | 20 to 30 |

The total is about 290 to 430 agent hours. Slice 2 may ship as two pull requests. Slice 8 waits for status flows to join the tenant store ([ADR 44](./44-workflow-definitions-are-tenant-configuration.md)). Slice 9 is built when the first typed module needs it.

## Rejected alternatives

- **A blank store that only bots understand, with a card the bot designs.** A person could not open a list and fix a row without AI, a second bot would invent a second shape, and a privacy request could not find personal data.
- **The "lite" limits from the study:** no formulas, no code, one link, nothing to do with money, stock or tax. The owner refused them as friction without a reason. The three tables above replace them with named reasons.
- **A real table for each record type.** See "Not allowed".
- **One row for each record and field.** ADR 21 rejected this for custom fields: a join for every field shown, and values outside the version of the record.
- **A typed module for every need.** Right where a mistake costs money or breaks a law. Too slow for the many small lists that a tenant keeps in spreadsheets today.
- **A second script engine or a second card system.** Watchers and saved reports already exist.
- **JavaScript formulas, or formulas worked out on each read.** See choice 4.
- **One shared capability with a list of roles on each record type.** See choice 3.

## Consequences

- Eight Base registries each gain a run-time hook. That is Platform work spread over slices 1 to 7. Domains and Extensions keep working unchanged.
- ADR 21 is amended: record types, calculated fields, dependent choices and unique fields are now in scope. One line of ADR 28 changes, because a record type no longer needs a release. ADR 07 is extended: a tenant can create a list, and code still names no value in it.
- Finance and Supply Chain can offer operations such as "create an invoice" as watcher actions in their own repositories, so that a button on a custom record can call them. A bot can already call those operations directly.
- A tenant can keep rows that look like invoices as custom records. Those rows are not in the books until Finance posts them.
- A list sorts and filters on values inside JSON, with no index for each field. That is fast enough for the sizes a spreadsheet holds, and slower for very large record types.
- The glossary gains "custom record" and "record type" in slice 2.
- A customer portal page or a public form for a record type is not in these slices. Those sites have barriers of their own ([ADR 16](./16-customer-accounts-and-portal.md)) and need a record of their own.

## Revisit when

- The trial that runs in parallel reports a result that contradicts a choice in this record.
- One record type passes about 100,000 rows in a tenant, or lists of custom records become the slowest reads.
- People write scripts for sums that the formula language should handle.
- Several tenants define the same record type. That is the signal to build a typed module.
- A real case needs a script inside a save.
- An installation with one tenant asks for real tables.
