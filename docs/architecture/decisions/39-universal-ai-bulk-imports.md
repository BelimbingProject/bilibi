# ADR 39: Universal contract-driven imports, AI Connect fast load and live run controls

**Document Type:** Architecture Decision Record
**Status:** Accepted
**Agents:** agy-desktop/neon-4-high (author)
**Scope:** Auto-discovered import targets, live AI schema discovery, Tabular JSON / CSV / JSONL ingestion, and pause/continue/cancel controls in `base/bulk_data`
**Last Updated:** 2026-12-01

> Source: [issue 1044](https://github.com/BelimbingProject/bilibi/issues/1044) and [issue 1072](https://github.com/BelimbingProject/bilibi/issues/1072). Extends [ADR 10](./10-queued-jobs-call-contracts.md).

## Context

**Opt-in `RecordType` left almost every object out of Administration › Bulk data › Imports.** In the original implementation, a module had to contribute a `RecordType` and a separate `*.import` capability before people could import its records, so only Contacts and Affiliations appeared in Imports even though every Core and Domain module already declares reviewed create contracts with JSON Schemas, capabilities, channels and record kinds.

**AI Connect had no way to load data into Bulk Data.** Staging and reviewing extracted data naturally happens in the AI harness, yet agents could neither read live tenant schemas (with restricted fields removed, tenant pick-lists resolved and custom fields included) nor submit prepared batches directly into a background import run. Forcing AI-extracted structured objects (nested addresses, line items, arrays) through flat CSV also loses structure and forces an unnecessary mapping step.

**Long imports lacked pause/continue controls.** A large background run could only be permanently cancelled; people could not pause an import to inspect early results and continue from where it stopped.

## Decision

**Discover import targets from operation contracts.** The owner's write contract supplies the input schema and access rules. Explicit contributions still add business behavior such as duplicate matching and parent-run references. See [Bulk Data discovery and opting in](../../../apps/base/bulk_data/README.md#universal-discovery-and-opting-in).

**Let AI Connect prepare data against the current schema and submit it through normal review.** Bulk Data stages the private source before commit, following [ADR 38](./38-one-connection-per-unit-of-work.md), then binds it to the queued run in the commit. See [AI Connect fast load](../../../apps/base/bulk_data/README.md#ai-connect-fast-load).

**Keep row transactions independently resumable.** Pausing and continuing preserve the next unprocessed row. The run page uses the shared progress component, and eligible runs can undo created records through the owner. See [run states and controls](../../../apps/base/bulk_data/README.md#a-run).

## Rejected alternatives

- **TOON (Token-Oriented Object Notation) over MCP:** Repeating JSON keys in JSONL wastes LLM output tokens, but sending TOON inside MCP JSON-RPC arguments requires JSON string escaping (`\n`, `\"`), introduces custom parser and escaping fragility on free text (commas/colons in addresses or notes), and is unreadable in spreadsheets. Tabular JSON (`columns` + `rows`) achieves the same ~45–60% token reduction natively inside JSON with exact types and nested objects/arrays.
- **Forcing AI Connect through CSV only:** Loses nested structures (addresses, work calendars, document line items) and forces an extra upload → map → check → start sequence when review already happened in the AI harness.
- **Raw SQL deletes for generic Undo:** Would bypass owner foreign-key guards, version fencing and business audit rules. Undo stays on the owner-declared `ImportUndo` + `BulkData::claim_undo` contract, with `undo: true/false` reported honestly per type.

## Consequences

- `base/bulk_data` adds dependencies on `base/records` and `base/picklists` (both lower Base modules with no cycle).
