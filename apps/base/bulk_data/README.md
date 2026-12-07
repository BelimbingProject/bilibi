# Bulk data: universal import, export and bulk updates

**Use it for:** importing CSV, JSONL or Tabular JSON, exporting CSV and setting one field on many records through existing operation contracts ([ADR 39](../../../docs/architecture/decisions/39-universal-ai-bulk-imports.md)).

**Not for:** an import page, CSV/JSONL parser, or bulk-update handler of your own.

Bilibi uses the same operation contracts for an import as it does when you add records one at a time. Lists use `FlexTable` selection for exports and bulk updates.

## Administration › Bulk data

**Imports** (`/imports`) uploads files and shows import runs. **Exports** (`/exports`) shows CSV files from record lists. **Bulk updates** (`/updates`) shows changes started on record lists. Each history has its own access grant and lists only your runs at your current desk.

## Universal discovery and opting in

Bulk Data discovers eligible tenant `SafeWrite` operations available to `Channel::Job` without step-up. An operation qualifies by declaring `WriteHandler::creates()`, by matching a known record kind and using a create-shaped operation name, or by contributing `ImportResults` under its own operation key. The declared kind does not have to be a mounted Records kind, and the row links to a page only when that kind has one. Discovery excludes writes that stage resources with `prepares()`, keys longer than 200 bytes, and inputs without any supported fields or with unsupported required fields. It uses the operation key as the target key and applies the operation's own capability.

A module with a dependency on `base/bulk_data` can contribute a `RecordType` to configure duplicates, parent runs, lookup references, export or bulk updates. An explicit import takes precedence in the picker when you hold its import grant. With the create grant alone, you can use the basic target. Use a stable `<module>.<name>` key for each explicit type because runs and saved mappings store it. Structured fields offered in CSV take one JSON value per cell. For custom fields, use the individual keys described in [Tenant-defined fields in CSV import](#tenant-defined-fields-in-csv-import).

```rust
inventory::submit! { Contribution::new(bilibi_bulk_data::RECORD_TYPES, "core/person.contacts", provenance!(), &RecordType {
    label: "Contacts", table: "persons", path: Some("/contacts/{id}"),
    id: "id", import: Some(Import {
        capability: IMPORT, create: "core.person.create",
        duplicates: Some(Duplicates { read: "core.person.duplicates", fields: &["email", "phone"], update: "core.person.update", update_id: "person_id", update_version: "version", update_fields: "identity" }),
        references: &[],
    }),
    export: Some(Export { capability: EXPORT, list: "core.person.list" }),
    bulk_update: Some(BulkUpdate {
        capability: BULK_UPDATE, list: "core.person.list", get: "core.person.get", get_id: "person_id",
        update: "core.person.update", update_id: "person_id", update_version: "version", update_fields: "identity",
        fields: &["kind"],
    }),
}) }
```

| Field | Meaning |
| --- | --- |
| `label`, `path` | What the records are called; their page with `{id}`, for links from row results |
| `table` | The registered Grid table: its tenant/company scope governs this record type, and a field restricted there for the person is not offered |
| `id` | The record ID property in create results, duplicate candidates and list records |
| `import` | Use `Some(Import { … })` for explicit import settings. Use `None` if this contribution only configures export or bulk update. Eligible create contracts can still be [discovered](#universal-discovery-and-opting-in). |
| `import.capability` | The owner's import capability (verb `import`, from its own vocabulary), with the same tenant/company scope as the Grid table; checked for every row |
| `import.create` | The owner's write contract creating one record |
| `import.duplicates` | Optional. The owner's read answering candidates for the match `fields`, and its update contract with the id, version and fields properties. A field the file leaves out keeps the record's value |
| `import.references` | Create fields that hold another record's ID. A `parent` must support import because the reference uses a source key from an earlier import. A `lookup` read must find exactly one record. A reference can use either or both. |
| `export` | Optional; `None` keeps the type out of export. The owner's export capability (verb `export`), scoped like the Grid table, and its list read contract, which takes integer `page` and `page_size` and returns the records with their `id` |
| `bulk_update` | Optional for tenant-wide Grid tables. The owner's tenant-wide capability (verb `bulk-update`), its paged list read (records with `id` and `version`), its read of one record by `get_id`, its update contract with the id, version and fields properties, and the `fields` people may set: scalar properties of the update's fields (choices, dates, flags, numbers, or an owner's id) |

- **Mappable fields for explicit imports** come from the create contract's top-level string, number, integer and boolean properties. The contract supplies choices through `enum` and marks required fields with `required`. [Tenant-defined fields](#tenant-defined-fields-in-csv-import) are added when the owner opts in.
- **Boot refuses** a type with none of import, export or bulk update, an unknown Grid table, a bulk update on a company-scoped Grid table, an import or export capability whose tenant/company scope differs from its table, an unknown or foreign contract, a write a job cannot call (step-up declared, or `Channel::Job` left out), a list read a job cannot call or that does not page, an undeclared or foreign capability, a match field, reference, lookup property or parent that does not exist, and a bulk field that is not a scalar of the update's fields.
- A lookup read must match exactly (Core Person's duplicates read matches email exactly); a scoring read such as Core Company's duplicates is not a lookup. Several matches are always a row error.

Adopters: Core Person (`core/person.contacts`, matched on email or phone; exported from the Contacts list with `admin.person.export`; kind set in bulk with `admin.person.bulk-update`) and Core Affiliation (`core/affiliation.affiliations`, the contact by source key of a contacts import or by email; the organisation as a column of ids or one fixed value).

## Upgrade notes for agents

Move each `Import.id` to `RecordType.id` and wrap each explicit import declaration in `Some(...)`. See [the `import` field](#universal-discovery-and-opting-in) for types that only configure export or bulk update.

Declare `WriteHandler::creates` for a create or load whose verb is not create-shaped, or whose result id is not the Records kind the key would imply. The kind string does not have to name a mounted Records kind. When the commit id belongs to a different record, contribute `ImportResults` under the operation key and leave `record_id` empty so the row is not linked as that other kind. `base.bulk_data.types` and `base.bulk_data.schema` read the tenant's current pick-list codes on each call. A pass stores the mapping that produced it (`base-bulk-data-010-pass-mappings`). A source key is shown only under that mapping's field restrictions, and is omitted when the mapping was not stored.

## Tenant-defined fields in CSV import

Targets with a custom-field binding, such as Contacts, offer active custom fields alongside built-in fields on the CSV mapping page and in the discovery operations. Names are `cf_<stable key>`; labels follow the current definitions. No restart or custom-field administration grant is needed by an importer. CSV cells use the stored string representation: exact decimal strings, `YYYY-MM-DD`, governed choice codes, text, links, phone and email; several choices are codes separated by `;`, and a record field takes the record's id. Yes/no accepts `yes/no`, `true/false`, `y/n` or `1/0` without regard to case and stores `"true"` or `"false"`. Blank cells leave values alone. In Tabular JSON or JSONL, use the same field keys and send an array of codes for several choices.

- Each row goes through the owner's existing preview and commit: type, text limits, active choice checks, permissions, version fences and audit all apply there. An invalid custom value refuses the row.
- A duplicate update sends only mapped custom keys. Unmapped keys, including archived values, stay in the owner's JSON column. Saved mappings retain stable field names and are rechecked before reuse; an archived or unavailable key is refused rather than silently dropped. On the mapping page, choose **Not imported** for an unavailable field to remove its mapping, or restore the field or access before checking or importing.
- Owners opt in with a `CustomImport` contribution to `CUSTOM_IMPORTS`, using the key of a record type that supports import. Name the owning `base/custom_fields` record type and the top-level custom-patch array on the create operation (`create_field`). If the import supports updating duplicates, identify the array on the update operation with `update_field`. Each pair uses `key` and either `value` (text or null) or `values` (an array of codes for several choices). Boot checks that the contributions share the same module, that the contracts in use accept that shape, and that no built-in import field uses the reserved `cf_` prefix.
- Bulk Data loads the current tenant's active definitions and offers only fields the importer can access. A discovered import also offers these individual fields when the explicit configurations with a `CustomImport` binding agree on the custom record type and create field. The owner's normal transactional validation remains the final authority if definitions or choices change while a job runs.

## Letting people undo an import

An owner may let people undo a completed or cancelled import by contributing `ImportUndo` under `IMPORT_UNDO`, with the **same id and module provenance** as either its `RecordType` or its auto-discovered create operation key (for example `core.company.create` or `core.product.create`):

```rust
inventory::submit! { Contribution::new(bilibi_bulk_data::IMPORT_UNDO, "core/person.contacts", provenance!(), &bilibi_bulk_data::ImportUndo {
    delete: "core.person.import.undo", delete_id: "person_id", delete_version: "version", created_version: "version",
}) }
```

The create result must return `created_version` (either a top-level property name such as `"version"` or a JSON pointer such as `"/record/version"`). Bulk Data stores that version only for a real row that the owner reports as created. The removal operation takes `run_id`, `delete_id` and `delete_version`; it must call `BulkData::claim_undo` in the same `MutationTransaction` before deleting the owner record. This claim proves that the record came from the import being undone and records the result beside the owner deletion, so both changes commit or roll back together.

Boot refuses an undo contribution that names another module, a removal operation that a queued job cannot call, or an input without the configured run, id and version properties. Owners should version every edit and check their own dependencies before deletion. See [Records deletion guards](../records/README.md#protect-a-referenced-record-from-deletion) for references from other modules. A version conflict is listed as **Changed; left in place**. Another owner refusal is listed as **Could not remove**, with the reason from the owner.

The undo starts only while the completed or cancelled run is inside `bulk_data.import_undo_days`, which defaults to 7 days. Each created record is removed through the owner operation in one audited transaction. Updated, skipped and action rows are never removed. People can trigger **Undo** either from the `/imports` table's row actions or from the `/imports/{id}` run page (both confirm with `ConfirmDialog`). If a job stops, the run page offers **Resume undo**; records already removed stay removed, and the next job continues with the remaining rows. Core adopters: `core/person` (`core/person.contacts`), `core/affiliation` (`core/affiliation.affiliations`), `core/company` (`core.company.create`), and `core/product` (`core.product.create`).

## Owner business results

Ordinary contributors need no changes. An owner whose create operation can instead perform a business action contributes an optional `ImportResults` under `IMPORT_RESULTS`, with the **same id and module provenance** as its explicit `RecordType` or discovered operation. `interpret: fn(&serde_json::Value) -> bilibi_database::Result<ImportResult>` receives the owner's `result`, without the operation envelope, in both preview and commit. It projects the owner's already authorized answer; it does not perform matching, reads or writes. Unknown result shapes must return an error rather than guess.

`ImportResult` contains `ImportOutcome::{Create, Update, Action}`, optional `record_id`, optional plain `message`, and `Vec<ResultLink>`. `Action` means a successful business action without creating the imported record (for example another enquiry and task on an existing record); it is counted separately from create/update/skip/error. The message states what the action did or would do. Only this imported type's id belongs in `record_id`, because child imports may use it. Foreign records and tasks use links (`label`, application-local `path`). The result may carry at most four links, labels of 100 characters, paths of 1,000 characters and a message of 2,000 characters; ids are at most 100 characters. External, protocol-relative, backslash, whitespace and control-character paths are refused. Malformed projections roll back the row and retain normal job retry behavior.

The owner must return only safe outcome facts and record/task identifiers, without personal names, restricted fields or secrets. These facts persist with the run under its normal person/company visibility; destination pages recheck their own access. Result links grant no access. Generic Bulk Data never reads another owner's records to reconstruct an answer.

The saved check is advisory. Each real row calls the owner again, interprets **the actual commit answer**, and saves that result beside the owner mutation in the same transaction. A record created between check and import may therefore change a checked `create` to an actual `action`. The optional projection applies to the create contract; existing duplicate-read/update policies retain their own outcomes. No whole-file transaction is promised: stop/cancel retains earlier committed rows.

Existing `ContractError::Backend(bilibi_database::Error::Refused(message))` is an actionable failed row, preserving the owner's message (within the existing row-message bound). Commit refusals drop the owner transaction before reopening to record failure and advance `next_row`; genuine backend failures still retry, and Queue lease and row fences still apply.

The same refusal mapping is shared by bulk updates: a `Refused` answer from the update contract is recorded as a **Not updated** row with the owner's message (within the same bound) instead of retrying the job, and a `Refused` answer when a ticked record is first read is reported on its row like a record that was not found.

The action count in the finish notice, the run's action fact and its **Action** result filter appear only for record types whose owner contributes `ImportResults`, or for a run that already recorded actions; the Imports list's **Actions completed** column appears only when a mounted record type contributes it, with `—` on other types' rows. Ordinary imports keep their created/updated/skipped/not-imported wording.

This seam supports [CX lead import 117](https://github.com/cx2027/bilibi-dom-cx/issues/117); consumer registration and its application adoption remain separate.

## A run

| State | Meaning |
| --- | --- |
| `draft` | Uploaded; map it, check it or import it |
| `previewing`, `previewed` | The dry run is working or finished. The owner's preview checks each row before any import writes. |
| `running`, `completed` | Rows are being written, or all are done; the person gets a notice |
| `paused` | Temporarily paused by its person (`base.bulk_data.import.pause`); rows already written stay, and **Continue** (`base.bulk_data.import.resume`) picks up from `next_row` without duplicates |
| `held` (display state) | An AI-queued run whose job had not begun when AI Connect was turned off for the tenant. Turning AI Connect back on does not resume it; the person who started it can **Resume** (`base.bulk_data.import.resume`) or cancel it in the browser |
| `undoing`, `undone` | Created records are being checked and removed, or the undo has finished; changed and protected records stay and are listed |
| `cancelled` | Stopped during the import; rows already written stay and can still be undone when the type supports `ImportUndo`. A cancelled check returns to `draft` |
| `stopped` (display state) | The job ended before finishing. Use **Continue** to retry from the next unprocessed row once you have access and the source file is available, or cancel the run. |

- **Upload** (`/imports/new`). The searchable `Combobox` shows every explicit and auto-discovered record type you can import, and offers a live **Download CSV template** link (`/imports/template?record_type=...`) for CSV-compatible types. Upload a `.csv` or `.jsonl` file (up to `bulk_data.import_max_bytes` and `bulk_data.import_max_rows`). Refused in words: not UTF-8 (a byte-order mark is fine), invalid CSV or JSONL, no header, a blank or repeated column, a row wider than the header, larger than `bulk_data.import_max_bytes`, more rows than `bulk_data.import_max_rows`.
- **Live progress**. Before starting, the run page shows up to five sample rows. **Import N rows** starts the job immediately. While the run is active or paused, you can follow progress and see recent row results first, with up to six columns from the saved row values. Use **Pause**, **Continue** or **Cancel** from the run page or Imports history. Cancel asks for confirmation. The run page also links to the target list when available.
- **Check file** (dry run) and **Import** run in the background as the person, through `bilibi_agent_api::job`. Each real row is one transaction: the owner's preview and commit, with the row's result beside it; a refusal is recorded in words and the run goes on. A row locks its run with a single-row read (`store::lock`) and never counts the run's recorded rows, so an import's cost grows with its rows, not with their square; the counts are read for the pages and once when the run ends. Every row the run writes shares its trace ID.
- **Slices**: an attempt works for two minutes, then queues the rest from the next unrecorded row. A retried attempt never writes a row twice.
- **Access**: each row rechecks the type's import capability and the contract's own; losing `admin.import.create` stops the job.
- **Failed rows** download from `/imports/{id}/failed-rows` (`?pass=preview` for the dry run's): for CSV runs, the file's columns plus an Error column (UTF-8 with a byte-order mark and formula-prefix protection); for JSONL and Tabular JSON runs, each line in the download contains the original object under `row` and the message under `error`.
- **Saved mappings** are saved by name per record type, shared in the company, and offered when the file's header has every column they read.

- **A restarted check**: a pass records only for the job its run names. A check cancelled and started again has a new job; the old one stops at its next batch instead of recording rows planned with the earlier mapping.
- **Personal-data erasure**: the uploaded file is the person's data as typed, and a row's source key, `row_data` preview snapshot, and message can quote cell values. The owner's `erase_exports_in` therefore also marks every run of its record type in the tenant, and of each type with a field naming it as `parent` (an affiliations file names contacts). A marked run reads as `erased`: its file name is `[erased]`, its header and mapping are empty, its file is not offered, its rows answer no source key, `row_data`, message, created version or undo message, it is no longer a parent, and a run still working (including paused or undoing) ends as `cancelled`. An erased run cannot start or resume an undo. Fixed mapping values cannot be matched safely to one subject, so the same audited transaction deletes every company-shared saved mapping for the affected record types. `remove_erased_exports` then blanks the rows (`row_data = NULL`, 5,000 row numbers per transaction) and deletes the file through Artifacts, and sets `cleaned_at`. Outcomes, record ids and result links stay; to import the file again, upload it again.
- **Mapping** assigns a column or a fixed value to each field. A reference field's column is looked up or identifies a row by its source key in one of your completed imports at the same desk. That parent run must use the configured parent type or a discovered target for the same create contract. `source_key` names the column a later child import uses. The duplicate policies are `skip` (default), `update` and `create`.

A run is visible only to the person who started it while working at the desk where it was opened. The display filters saved row values against current field access. A pass's source keys stay under the field restrictions of the mapping that produced that pass, including after a different mapping is saved; when that mapping was not recorded, the source keys are left out. Both are hidden once the source becomes unavailable. The scheduled expiry sweep and erasure cleanup clear those values.

For a company-scoped Grid table, import, export and their agent operations authorize the record capability in the company captured from the sealed page scope. The list and owner contracts receive that same scope; no URL, filter, CSV column or operation input can select another company. A tenant-scoped Grid table keeps its tenant-wide record capability and behavior. Base's Imports-page capabilities remain tenant-wide in both cases.

## An export

- **Start** from the list (Contacts: **Export CSV** in the header for the filtered list, or in the selection bar for the ticked rows) or `base.bulk_data.export.start`: the list's filters (its list contract's input without `page` and `page_size`, checked against that contract's schema) or the ticked `ids`, and the columns it shows (Grid specs, 1 to 64, each once). It needs `admin.export.view` and the type's export capability, and is filed under the selected desk. Queue captures that company and re-proves desk access for every attempt and business transaction. Artifacts re-proves the person's access to the file's company before creation and download. Switching desks after enqueue does not move the job. Losing the captured desk stops it without running the work in another company. The same rule applies to imports and bulk updates ([ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md)).
- **Runs** in the background as the person (`base/bulk_data-export`, up to 5 attempts): it first purges the company's expired run files, rechecks the capabilities, pages through the list contract, then projects the records through Grid in the list's order (ticked ids go straight to Grid, in the order given). Grid applies the person's field masks and withholds values they cannot read. The list contract and Grid both enforce the captured desk scope.
- **No gaps**: offset pages are not a snapshot, so the list is read in full until two reads in a row hold the same records (at most three reads). A record moved, added or dropped while it is paged is never skipped; a list whose members keep changing fails in words. Edits that keep a record in the list do not count against it.
- **Bounded memory**: the file is written a row at a time and stops once it is larger than `artifacts.max_bytes`, so an export never holds more than that much of its file (plus one Grid batch of 100 rows).
- **Refused in words**, with no file: more records than `bulk_data.export_max_rows` (nothing is cut off), a list that takes longer than ten minutes to read, a revoked grant, a column the list no longer has, no shown column the person may read, a file too large for private documents. A file stored by an attempt that then fails is deleted, not left to expire.
- **The file**: UTF-8 with a byte-order mark, the columns' labels as its header, a cell a spreadsheet would run as a formula prefixed with `'`. It downloads from `/exports/{id}/file`, read through Artifacts every time, and expires after `bulk_data.file_days`.
- **Export access**. The worker checks the Exports grant and the record type’s export and list grants. Its access fingerprint includes Grid column visibility and masks, row reach for the root and resolved links, and effective field restriction modes, including restrictions applied through Grid record-field aliases. It covers the root, linked tables and extra tables declared by the [Grid sources](../grid/README.md#contributing-a-table) in use. When the export selects rows through the list contract, the fingerprint also covers the list owner's [declared selection dependencies](../agent_api/README.md#queued-jobs-as-callers), even if their fields are absent from the CSV. Each list page and each Grid batch checks the fingerprint in the same repeatable-read transaction as its row read. A mismatch stops the export. The export page and the checked Artifacts download compare current access with the saved fingerprint and recheck the grants. A revoked grant or a changed fingerprint blocks the saved file. A read refused inside that snapshot keeps its denial in the decision log. Export again once you have the required access. Files made with the previous fingerprint format also require a new export.
- **Personal-data erasure**: an owner calls `erase_exports_in` with its sealed erasure grant and record-type key in the same transaction as clearing source facts, then `remove_erased_exports` during its handler's after-commit cleanup. This conservatively invalidates every cached export of that type in the tenant (filters and linked columns need not name the person's ID), and marks the type's import runs (see [A run](#a-run)). A dedicated connection's shared session guard covers each export's reading through publication and closes on completion or cancellation; erasure takes the exclusive transaction guard. Invalidated files cannot be downloaded and all published attempt copies are deleted through Artifacts, reporting retention/holds through `Progress`. Contacts uses this contract; this does not enable Contacts oversight or classify any new Grid fields.
- **An erasure never waits long on an export**: it asks for the guard for two seconds, then answers `Conflict` and its job retries with Queue's backoff. Its transaction locks Queue's row for the job, so a longer wait would cost the attempt its lease.
- **An erasure touches only what still holds something**: once the clean-up has removed an export's files it sets `cleaned_at`, and later erasures leave that export alone. One whose file is retained or on legal hold stays unmarked, so each later erasure reports it too.
- **Expiry**: the export keeps its file's expiry; past it, its page and the Exports list show it Expired and offer no download.
- **Stopped jobs**: on its last attempt the job ends the export as failed. A job Queue ends without running it (its person lost access to Exports first) cannot do that, so the company's next export first ends such exports as failed, drops their filters and tells their persons.
- **Round trip**: an import drops the apostrophe an export puts before a formula-like cell (`'+60 12…`), so a file exported, edited and imported back keeps its values; any other apostrophe stays.
- **Retention**: an hourly scheduled task (`base/bulk_data-file-sweep`, enabled on the Schedule board like every task) purges expired run files in every tenant through `Artifacts::sweep_expired`, so they go even where nobody uploads or exports again; each upload and each export also purges the company's expired files of the corresponding kind first. A file that cannot be purged is logged by its code, and Artifacts holds it for an operator after its attempt limit.
- **`/exports/{id}`** shows its state (Preparing, Ready, Expired, No longer available, Not finished, Stopped) and the download while it may be taken; the person gets a notice when it ends. An export is visible only to the person who started it while working at the desk where it was opened.

## A bulk update

| State | Meaning |
| --- | --- |
| `resolving` | The job is finding the records, once, with the version each has now |
| `running`, `completed` | Records are being updated, or all are done; the person gets a notice |
| `cancelled` | Stopped by its person; records already updated stay and are listed |
| `failed` | Ended before updating anything (too many records, none matched, access lost), in words |
| `stopped` (read only) | The job ended without finishing; records already updated stay |
| `held` (display state) | An AI-queued update whose job had not begun when AI Connect was turned off for the tenant. The person who started it can **Resume** (`base.bulk_data.update.resume`) or cancel it in the browser; turning AI Connect back on does not resume it |

- **Start** from the list's selection bar (Contacts: tick rows, or tick the page and **Select all N matching**, then **Set kind…**) or `base.bulk_data.update.start`: the field, the value as text (converted as an import converts a cell), and either the ticked `ids` or the list's `filter` (`{}` for every record; naming neither, or both, is refused), with `except_ids` for the rows unticked after "Select all N matching", which the bar counts as "599 of 600". Unticked rows are left out before `bulk_data.update_max_records` counts, and are bounded only by what a selection holds (`Selection::MAX_KEYS`). It needs `admin.bulk-update.view` and the type's bulk-update capability, and is filed under the company the person works in now; fields restricted for the person are not offered. More than `bulk_data.update_max_records` records are refused.
- **Resolve once**: the job reads the list (until two full reads hold the same records, as an export does) or each ticked record, as the person, and keeps each record's id and its version in the last read; the filter's values are then dropped. A record edited after that is reported stale on its row, so a busy list still resolves. Records of another tenant or company are never found.
- **Each record** is one transaction: the owner's read of it, then its update contract with the resolved version and every other field as read (a hidden field is left out, so the owner keeps it), with the result beside it. A record already set is left alone (`skip`); one changed since it was resolved is refused by the owner's version fence and reported, never overwritten. Every record shares the update's trace ID.
- **Access**: each record rechecks the type's bulk-update capability; a revoked grant refuses the rest in words.
- **Slices**: an attempt works for two minutes, then queues the rest from the next unrecorded record; a retried or resumed attempt never writes a record twice.
- **Stopped jobs**: a job Queue ends before the update has found its records (its person lost the desk or access to Bulk updates first) cannot drop the filter, so the company's next update first ends such updates as `failed`, drops their filter and ids and tells their persons. An update stopped after it resolved keeps no filter and stays `stopped`.
- **`/updates/{id}`** shows what it sets, its state and how many records are done, **Stop update** (with a confirmation) while it works, and each record's result in a `FlexTable`. `/updates` lists the person's bulk updates for the current desk. A bulk update is visible only to the person who started it while working at the desk where it was opened.

## AI Connect fast load

Use `base.bulk_data.types` to find targets you can import. Ask `base.bulk_data.schema` for the specific target before preparing your data. The schema supplies field keys, available custom fields, current limits and supported formats. Both operations read the tenant's current pick-list codes on each call, including a code added or retired since the last read. For an annotated pick-list the schema includes codes and labels. A dependent list names its parent list, and each choice names the parent codes it belongs to.

A fast load needs a company desk, even in dry-run mode, because the staged file and background run belong to that desk. With no desk, an agent plan returns `invalid_input` on `work_company`. For tenant-wide entries, check the record type’s `operation` from `base.bulk_data.types` and prepare a plan using the owner’s record operation instead. Its own authorization and the normal review still apply.

Submit one source to `base.bulk_data.import.load` through the normal plan and commit flow. Tabular JSON uses `columns` for field keys and `rows` for arrays of values in that order. JSONL uses one object per line. Both can carry nested objects, arrays and explicit nulls where the owner contract allows them. For CSV, send `csv` and optionally a `mapping`. Without a mapping, Bilibi matches exact headers to offered field keys.

Bilibi stages the private file before opening the commit transaction. The commit links the file to the run and queues the job. Set `dry_run: true` to queue a check instead. The response includes the run page in `path` for following progress. `undo_available` describes whether the target supports undo. The run must still meet the [undo conditions](#letting-people-undo-an-import). For a CSV or JSONL source too large for a plan, use the [raw upload endpoint](../../web/README.md#agent-edge-srcapirs). A raw upload can open a draft for mapping before you start it.

## Contracts

Capabilities `admin.import.view` (Imports and import reads), `admin.import.create` (start, check, pause, continue, cancel, undo and save mappings), `admin.export.view` (Exports and export operations), and `admin.bulk-update.view` (Bulk updates and update operations), plus each record type's own.

| Operation | Kind | Does |
| --- | --- | --- |
| `base.bulk_data.types` | read | Record types (explicit and auto-discovered) the person may import, with available fields, supported formats, limits and undo support |
| `base.bulk_data.schema` | read | The current input schema and supported formats for one target. See [AI Connect fast load](#ai-connect-fast-load). |
| `base.bulk_data.import.list`, `.get`, `.rows` | read | Their runs, one run (with fitting saved mappings and possible parents), a pass's row results |
| `base.bulk_data.mapping.list` | read | Saved mappings of a record type |
| `base.bulk_data.import.load` | write | Stage and queue one prepared file. See [AI Connect fast load](#ai-connect-fast-load). |
| `base.bulk_data.import.preview`, `.start` | write | Map a run and start the dry run or the real run |
| `base.bulk_data.import.pause`, `.resume` | write | Pause an active check or import at the next row, or continue a paused or stopped pass from the next unprocessed row |
| `base.bulk_data.import.cancel`, `.undo` | write | Stop a working or paused run; undo untouched created rows of a completed or cancelled run |
| `base.bulk_data.mapping.save`, `.delete` | write | Save or delete a shared mapping. Saving accepts an optional `run_id`, which must identify an open run of the same type with a source file and no erasure mark. The Imports page supplies it when saving from a run. |
| `base.bulk_data.export.get`, `.list` | read | One of the person's exports, with its download path once ready; their newest exports |
| `base.bulk_data.export.start` | write | Start an export of a list (filters as JSON object text, optionally `except_ids` to leave out) or of ticked ids |
| `base.bulk_data.update.fields` | read | The fields of a record type the person may set in bulk |
| `base.bulk_data.update.get`, `.rows`, `.list` | read | One bulk update, its records' results, the person's newest |
| `base.bulk_data.update.start`, `.cancel`, `.resume` | write | Start a bulk update of ticked ids or a list's filters (optionally `except_ids` to leave out); stop one; resume a held one in the browser |

## Storage and audit

`base_bulk_data_runs`, `base_bulk_data_rows` and `base_bulk_data_mappings` (migration `base-bulk-data-001-imports`), `base_bulk_data_exports` (`base-bulk-data-002-exports`), and `base_bulk_data_updates` and `base_bulk_data_update_rows` (`base-bulk-data-003-updates`), every statement carrying the tenant. Owner result links and the `action` outcome are added by `base-bulk-data-005-import-results`; the erasure marks of a run (`erased_for`, `cleaned_at`) and an export's `cleaned_at` by `base-bulk-data-006-import-erasure`; import undo state and row results by `base-bulk-data-007-import-undo`; run `format` (`csv`/`jsonl`), the `paused` state and saved row values by `base-bulk-data-009-universal-ai-imports`; the mapping that produced each pass (`pass_mappings`) by `base-bulk-data-010-pass-mappings`. Changes are audited as `base/bulk_data.run`, `.row`, `.mapping`, `.export`, `.update` and `.update_row`, never with a file's data or a filter's values; the owner audits each record it writes or removes. An erasure's invalidations and clean-up are audited under the same kinds (`.export`, `.run`), as counts and ids. An export keeps its filters only while it runs, and a bulk update only until it has found its records: a search can quote a person's name or email.

**Planner statistics**: a real import pass or bulk update counts the rows each of its transactions writes into every table, the owner's included (`pg_stat_xact_user_tables`). When an attempt stops writing (its slice ends, it finishes or it is stopped), it runs `ANALYZE` on each table it gave 200 or more rows, on the job's connection outside any transaction. Until then the planner keeps the old row count, and a search straight after a large batch can pick a plan that runs for minutes (#717, #719). A role that may not analyze is reported on stderr; the run's result stands.

Migration `base-bulk-data-008-preview-reservations` stores explicit code reservations on check rows so a continued job can still catch repeated codes. Erasure cleanup clears those stored codes.

Not pruned yet: the rows of ended runs, exports and updates stay until a retention period for them is decided (issue 600).

Settings (operator UI, group Bulk data): `bulk_data.import_max_bytes`, `bulk_data.import_max_rows`, `bulk_data.import_undo_days`, `bulk_data.export_max_rows`, `bulk_data.update_max_records` and `bulk_data.file_days`. The uploaded file (kind `import-source`) and the exported file (kind `export`, subject `export:{id}`) are private artifacts of owner `base.bulk_data` that expire after `bulk_data.file_days`.

## Walkthrough

On a disposable database, set `DATABASE_URL`, `BILIBI_BULK_DATA_DEMO=disposable`, `BILIBI_SETTINGS_KEY` and `BILIBI_USER_SIGNING_KEY`, then run `cargo run -p bilibi-bulk-data --example import-walkthrough` from a scratch directory: an unseeded database names no private document folder, so it keeps uploads under `./data/artifacts`. It migrates, installs the walkthrough fixture and, as its manager (`manager@example.test`, whose fixture role holds the import capabilities), imports 1,000 contacts through the contracts and a real Queue executor: a saved mapping reused, a dry run that reports errors and duplicates without importing records, the three duplicate policies and a row matching two contacts, affiliations finding their contacts by source key, a revoked grant, a worker stopped mid-run, a file refused for each reason, tenant isolation, the audit trail under the run's trace ID, an undo that removes untouched creates but lists an edited contact, an expired undo that is refused, and a check cancelled and started again with another mapping, whose results must all come from the second (it fails otherwise).

`cargo run -p bilibi-bulk-data --example export-walkthrough`, with the same variables, exports the fixture's contacts as its manager: the filtered rows and shown columns, link columns, a restricted field left blank and a formula-like name opened as text, refusals before it starts, the row limit failing it in words, a grant revoked before the job runs, ticked records only (another tenant's left out), another tenant refused, a file refused after a field is restricted or the grant revoked (and allowed again once restored), the export, its list and its download refused after the Imports grant is revoked, each leaving one denial in the decision log (it fails otherwise), an expired file purged from disk before the next export and then shown expired, an export of only restricted columns refused, an export whose job was ended by a revoked grant finished by the next export (filter dropped, its person told), the size limit failing an export in words, a list renamed while it is read, the audit trail without filter values, the file's expiry and the person's notices.

`cargo run -p bilibi-bulk-data --example update-walkthrough`, with the same variables, imports 500 contacts as the manager (the import's statistics refresh is what keeps the searches after it fast) and changes their kind: refusals before it starts (no capability, a field not offered, a value outside the choices, more records than the limit), ticked records with another tenant's among them, every match with one contact edited meanwhile (reported, not overwritten) and the audit under the update's trace, already-set records, a grant revoked mid-run, a stop mid-run, a worker stopped mid-run (none written twice), another tenant refused, an update whose job ended before it resolved finished by the next one (filter dropped, its person told; it fails otherwise), and no filter values in the audit trail.

Erasure is proved by `cargo run -p bilibi-privacy --example requests-walkthrough` (`apps/base/privacy`): a Contacts export paused at publication makes the erasure give way with `conflict` and retry, never waiting on the guard; afterwards the exports are invalidated under the `base/bulk_data.export` kind and marked cleaned, and a Contacts import and an affiliations file uploaded before the erasure keep no source key, message or file.

For owner-result semantics, `cargo run -p bilibi-web --example import-results-walkthrough` uses the same disposable setup, an exact `APP_ORIGIN` and `BIND_ADDR`, and a private `BILIBI_IMPORT_RESULTS_CASES` JSON file. The case file supplies `files` (scenario keys with `file_name` and `csv`, plus `code` for rejected projections) and `codes` (the values used by the race/rollback checks); scenario expectations are fixed in the executable. Keep these inputs and raw results outside publication evidence. Its fixture-only owner creates records or adds enquiry tasks through registered operations and the real Queue runner. It fails if preview writes, commit reuses a stale preview outcome, actionable refusals keep retrying, poison rollback leaks a mutation, genuine database/lease failures become row skips, retry repeats an earlier task, malformed projections commit, cancel loses earlier rows, or an ordinary contributor loses its create/id result. `--serve` serves that reference application for browser checks of upload, mapping, results and task links; reference routes are absent from the product binary.

`BILIBI_BULK_DATA_DEMO=disposable cargo run -p bilibi-web --example import-results-walkthrough -- --company-scope` checks that the fixture owner lists company A rows, the import uses desk A despite a CSV company value, and a filtered or selected-ID export from desk A excludes company B rows. It checks that export rejects a supplied company ID, and that desk B refuses the list and import without their grants and export preview with only the read grant. A tenant-wide type can still be imported and exported in either desk. `scripts/run-walkthroughs.sh grid-company-bulk` runs the same proof.

`cargo run -p bilibi-bulk-data --example custom-import-walkthrough`, with the same disposable variables, proves dynamic discovery, tenant isolation, dry-run non-writing, all scalar types, exact decimals, invalid values, duplicate patches preserving unmapped values, saved mappings and refusal of archived keys through real contracts and Queue. Mounted-page events also prove that applying an archived mapping and editing another control retains the unavailable key until explicitly removed, and that selecting a fixed yes/no value imports the untouched Off value as false.

`cargo run -p bilibi-bulk-data --example universal-import-walkthrough` (`scripts/run-walkthroughs.sh bulk-universal-import`), with the same disposable variables, proves universal auto-discovery of `core.company.create` and `core.product.create`, `base.bulk_data.schema` and CSV template generation, `base.bulk_data.import.load` with Tabular JSON and JSONL plus failed-row `.jsonl` download, live Pause → Continue → Complete with zero duplicates, Cancel → Undo on `core.product.create` and completed Undo on `core.company.create` (verifying `"/record/version"` and preserving edited records), and raw JSONL upload (`upload_raw`).
