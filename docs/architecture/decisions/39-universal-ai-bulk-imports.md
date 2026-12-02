# ADR 39: Universal contract-driven imports, AI Connect fast load and live run controls

**Document Type:** Architecture Decision Record
**Status:** Accepted
**Agents:** agy-desktop/neon-4-high (author)
**Scope:** Auto-discovered import targets, live AI schema discovery, Tabular JSON / CSV / JSONL ingestion, and pause/continue/cancel controls in `base/bulk_data`
**Last Updated:** 2026-12-01

> Source: [issue 1044](https://github.com/BelimbingProject/bilibi/issues/1044) and [issue 1072](https://github.com/BelimbingProject/bilibi/issues/1072). Extends [ADR 10](./10-queued-jobs-call-contracts.md).

## Context

**Opt-in `RecordType` left almost every object out of Administration › Bulk data › Imports.** Under ADR 10, a module had to contribute a `RecordType` and a separate `*.import` capability before people could import its records, so only Contacts and Affiliations appeared in Imports even though every Core and Domain module already declares reviewed create contracts with JSON Schemas, capabilities, channels and record kinds.

**AI Connect had no way to load data into Bulk Data.** Staging and reviewing extracted data naturally happens in the AI harness, yet agents could neither read live tenant schemas (with restricted fields removed, tenant pick-lists resolved and custom fields included) nor submit prepared batches directly into a background import run. Forcing AI-extracted structured objects (nested addresses, line items, arrays) through flat CSV also loses structure and forces an unnecessary mapping step.

**Long imports lacked pause/continue controls.** A large background run could only be permanently cancelled; people could not pause an import to inspect early results and continue from where it stopped.

## Decision

**1. Auto-discover importable objects from `base/agent_api` contracts.** At boot, `base/bulk_data` registers every job-callable reviewed write (`Channel::Job`, `step_up` empty, excluding `SIGNED_IN` personal preferences and `base/bulk_data` itself) that declares `WriteHandler::creates()` or represents creation of a known record kind or exchange-rate loading. When a module also contributes `RecordType { import: Some(...) }` for the same create operation, that explicit contribution enriches the target under its stable key. A person with only the create grant can use the basic target.

- **Authorization and scope:** Auto-discovered targets require `admin.import.create` (or `VIEW` for discovery) plus the create contract's own capability, decided live per row through `JobContracts`. Company scoping follows the target's `RecordKind` Grid table when present, else its capability's `company_scoped` flag in `base/authz`. Field restrictions come from the Grid table whenever one exists.
- **No friction on privacy:** Auto-discovered targets are never refused for lacking an explicit `erase_exports_in` call. Uploaded files remain private `Artifacts` expiring after `bulk_data.file_days` (swept hourly), and `erase_exports_in` also matches runs whose target creates the erased `RecordKind` or Grid table.

**2. Expose live materialized schemas (`base.bulk_data.types` and `base.bulk_data.schema`).** `base.bulk_data.types` lists every permitted target with its supported formats (`csv`, `tabular`/`jsonl`), company scope, duplicate support and undo support. `base.bulk_data.schema` returns the live contract schema for one target with restricted fields omitted, active tenant pick-list codes/labels resolved for `x-bilibi-field` properties, active tenant custom fields included, and live byte/row limits. `/imports/new` offers every flat-compatible permitted type and a downloadable CSV template built from the same schema.

**3. Support Tabular JSON (`columns` + `rows`) and JSONL alongside CSV for fast AI loads.** `base.bulk_data.import.load` is a reviewed write using `WriteHandler::prepares()` to stage the private artifact outside the commit transaction (ADR 38), then creates the run and starts the background Queue job immediately (or runs a dry run when `dry_run: true`). It accepts Tabular JSON (`columns` + `rows`), JSONL (`jsonl`), or CSV (`csv`). Both Tabular JSON and JSONL are stored canonically as UTF-8 JSONL (`format = 'jsonl'`) so the background worker streams arbitrary nested objects, arrays, typed scalars and explicit nulls without a mapping step. For multi-megabyte files above the 1 MiB plan cap, `POST /api/v1/bulk-data/uploads` accepts bearer-authenticated raw CSV or JSONL uploads through the same facade and limits.

**4. Live progress with Pause, Continue, Cancel and Undo.** Runs gain a `paused` state (`base.bulk_data.import.pause` and `base.bulk_data.import.resume`), alongside `cancel` (allowed from `previewing`, `running` and `paused`) and a shared `<progress>` bar in `base/ui` updated live via throttled page wakes. Pausing lets the worker stop cleanly after its current row; continuing enqueues a fresh job from `next_row` without duplicate writes. Undo is available for completed or cancelled runs that created untouched records, and Core objects expand `ImportUndo` coverage so fast AI loads remain safely reversible.

## Rejected alternatives

- **TOON (Token-Oriented Object Notation) over MCP:** Repeating JSON keys in JSONL wastes LLM output tokens, but sending TOON inside MCP JSON-RPC arguments requires JSON string escaping (`\n`, `\"`), introduces custom parser and escaping fragility on free text (commas/colons in addresses or notes), and is unreadable in spreadsheets. Tabular JSON (`columns` + `rows`) achieves the same ~45–60% token reduction natively inside JSON with exact types and nested objects/arrays.
- **Forcing AI Connect through CSV only:** Loses nested structures (addresses, work calendars, document line items) and forces an extra upload → map → check → start sequence when review already happened in the AI harness.
- **Raw SQL deletes for generic Undo:** Would bypass owner foreign-key guards, version fencing and business audit rules. Undo stays on the owner-declared `ImportUndo` + `BulkData::claim_undo` contract, with `undo: true/false` reported honestly per type.

## Consequences

- Every Core and Domain create contract becomes importable in Administration › Bulk data › Imports and via AI Connect as soon as the user holds its capability, with zero module boilerplate.
- Modules still contribute `RecordType.import` only when they want duplicate matching/updating, parent-import references, custom business-action outcomes, a separate import capability, or `ImportUndo`.
- `base/bulk_data` adds dependencies on `base/records` and `base/picklists` (both lower Base modules with no cycle).
