# Audit screens

**Use it for:** showing a record's change history (the History of a page) and the operator audit screens.

**Not for:** recording evidence (use `base/audit`) or a history panel of your own.

`/audit/actions`, `/audit/mutations`, the `record.history` embed and the
dashboard's Recent activity panel present evidence from `base/audit`. This module also exposes shared operations to change action retention and start verification.

Why a module of its own: Authz records its grants through Audit
(`base/authz` depends on `base/audit`) and a screen needs Authz and the
Dashboard, which also needs Authz. A screen inside `base/audit` would close that
cycle. The screens sit above both. The audit capabilities (`admin.audit.log.list`,
`.manage`, `.view`), the `auditor` and `system_viewer` role grants and the
"Audit log" menu branch (under Security) belong here for the same reason.

## Actions (`/audit/actions`)

Newest first, one period at a time. Search (event, URL, actor role, trace, actor type, payload text),
event family (HTTP, Authentication, Console, SQL console, Queue, Domain),
result (Failures, Retained), diagnostic traffic (hidden by default; failures
still show) and actor type narrow the list in SQL. Actor type includes AI Connect
(`ai`): a row whose action recorded an AI connection ID, an AI Connect permission, a client identity
or a self-report. Actor ID (`actor_id`) with an actor type lists one actor: `actor_type=user&actor_id=2` is User 2's actions and nobody else's. An actor ID with no type, or with AI Connect, lists nothing and says to choose an actor type. A staff path on the action is a link. The URL keeps every filter,
the period, the order and `page_size`, so Back and reload restore the view. The table is the
shared FlexTable over `ListColumns` (show or hide, reorder, row height).

### Period and bounds (both lists)

**The ledgers can be large, so a list reads one period and never the tenant's whole ledger.**

| Part | Rule |
| --- | --- |
| Period | The shared `bilibi_datetime::PeriodFilter` beside the toolbar; the last 30 days unless the reader chooses another. `src/period.rs` keeps its URL keys (`period`, `from`, `to`) and the browser zone for local mode |
| Count | Counted to 10,000 (`bilibi_audit::MAX_COUNT`). Beyond it the page says so and asks for a shorter period or narrower filters |
| Order | Occurred only, newest or oldest first. Sorting by actor, event, subject, URL or trace was removed: no index serves it at ledger size; use the filters and search |
| Timeout | A search that outlasts 5 s is stopped; the page says so and lists nothing |

The facade rules are in `apps/base/audit/README.md` (List bounds).

`admin.audit.log.list` guards the route and every live event.
`admin.audit.log.manage` decides whether the bookmark control is drawn, and the
write asks it again inside its own transaction: a grant removed after the page opened flashes a refusal
instead of changing the row. A retained action is also exempt from action retention (`apps/base/audit/README.md`). Retaining flips a bookmark in
`base_audit_action_metadata`; the recorded `is_retained` bit is evidence and
never changes. Each flip is itself an audited write
(operation `base.audit_views.action.retention`, mutation kind `audit_action_retention`). The operation takes the action ID and the desired `retained` value. If the action already has that value, the request is refused so a stale click cannot reverse a newer change.

AI Connect uses the same operation for actions in the current workspace. Review the action and the retention change before saving. You can submit this write without selecting a company desk. See [Verify audit log](#verify-audit-log) for the plan rules that apply to both writes.

## Data Mutations (`/audit/mutations`)

Newest first, one period at a time (Period and bounds, above). Search narrows the list in SQL across displayed actor names (resolved through `base/principal_directory`, plus system principals in words), displayed subject names (live records from `base/records`, live roles, stored record names when not withheld from the reader, humanized kind labels, capability phrases and setting labels), recorded kinds, events, IDs, trace IDs and actor roles/types; the event filter (Created, Updated, Deleted) narrows alongside it, and the URL keeps the search, the filters, the period, the order and `page_size`.

**Exact filters show one record's or one actor's changes; search matches parts of words, so `4` also finds job 4 and document 14.**

| Filter | URL | Matches |
| --- | --- | --- |
| Record kind, Record ID | `record_kind`, `record_id` | The whole recorded kind and whole-number ID: `record_kind=core.document.document&record_id=4` is document 4 only |
| Actor type, Actor ID | `actor_type`, `actor_id` | One actor, as on Actions; actor type alone is every actor of that type |

A non-numeric record ID or actor ID, a record ID without a kind, or an actor ID without a type, lists nothing and explains what is wrong. The facade contract is `apps/base/audit/README.md` (Exact filters). The table is the shared FlexTable over `ListColumns`.

**A row names what changed in words; the recorded kind and ID stay underneath for the exact filters.**

| Part | Reads |
| --- | --- |
| Subject | The kind in words and the record's name: "Role · QA Test Role", "Role assignment · Mary Lee · QA Test Role", "Role permission · QA Test Role · View roles", "System principal · Domain events · Deliver cross-domain events", "Setting · Time display mode · Mary Lee", "Company · Company 002". A permission reads as Automation access names it (`Vocabulary::capability_name`). The name comes from `base/records`, live roles, the principal directory, or the name the change recorded or holds (`name`, `title`, `label`, `role_name`); a withheld field never names it. Under it, the kind and ID as recorded (`authz.role #7`, or just the kind when there is no single numeric record ID) |
| Kind in words | The noun `base/records` registers for the kind, a plain name for Authz and Settings kinds (`authz.principal_role` is "Role assignment", `authz.role_capability` is "Role permission", `base/settings` is "Setting"), else the last segment of the recorded kind in words (`authz.field_restriction` is "Field restriction") |
| Details | The changed fields by label (at most four, then a count); a press opens the diff. The values stay on the server until the row is open, as in the source |
| Field label | The Grid field's label when a Grid table holds the kind, domain labels for settings (`Setting`, `User`/`Company`/`Tenant`) and access rules (`Access rule`), else the key in words (`grant_all` is "Grant all", `custom_fields.segment` is "Custom fields › Segment"); an id or id list that points at a registered kind of record is named for it (`company_id` is "Company", `company_ids` is "Companies") |
| Value | Nested objects flatten into dotted fields so diffs never dump raw JSON blobs. A flag reads Yes or No; access rules read Granted, Denied or No saved rule; reach reads Mine, My team's or All. An id or id list pointing at a registered record or user (including setting `scope_id`) reads as that record's or person's name when the reader may see it. A value shaped like an instant renders through the page's clock with seconds. A key naming a password, secret, token, key or hash is capture-redacted and reads muted |

`src/diff.rs` is the one diff model both this screen and the history panel render, so a change reads the same on both, field labels and named values included. Actor labels are the person's directory name, or the durable `User 7` / `Employee 3` / `Customer 3` when the directory has none (`System · Invitation accept` with `system · invitation-accept` underneath, `… · impersonated by User 5`).
When a change came through AI Connect, Data Mutations and Audit Actions resolve the durable AI connection through `PrincipalKind::AgentConnection` (`core/agent`) and show the **AI Connect** badge (with the permission level for writes the person did not approve), the AI connection (`Name (@handle) #id`, or `AI connection #id` when unresolved), and `on behalf of <user> (#id)`. A subject whose record resolves is a
link to that record. Actor labels are `src/present.rs`, shared with Actions.

### Withheld fields

A field the record's owner withholds from this reader is still a row, so the
reader knows the record changed, but it carries no values and renders the
shared `Restricted` marker. `bilibi_authz::fields::withheld_by_record_type`
maps the reader's field restrictions to audit kinds through the Grid field
catalog's `record_types` (`CatalogTable.record_types`), and `withhold::withhold`
takes the values out of every entry each time it is drawn, so a field
restricted after the page loaded is withheld from the next diff that opens. A
screen that keeps a read keeps the stored entries and calls it per draw. A
record kind reaches this only when its owner's Grid table names it in `record_types`: Companies
(`core/company/src/contributions.rs`) and the Grid reference items do; a table
without it is not withheld in the audit views, so declare `record_types` with
every restrictable table.

A field the reader sees **masked** (ADR 05, `bilibi_authz::fields::masked_by_record_type`) shows partial old and new values instead. When the two partial values read the same although the stored values differ (two emails at one domain), the row shows the `Restricted` marker, so the change is never hidden.

### Sensitive fields

A field its owner declares in [`SENSITIVE_FIELDS`](../audit/README.md#sensitive-fields) (a tax number) shows `••••` in place of each value, on Data Mutations and in record History, whoever reads it; an erased value still reads `[erased]`. The values never reach this module: `base/audit` masks them as it reads. A bank account number, a national ID and a passport number are not declared there, so both screens show them in full. `examples/sensitive-fields.rs` checks that an account number and an identity number stay visible through creation, edit, clearing and deletion, and that a company tax ID stays masked, including its erasure, on both screens.

## History of a page

**A person who may edit what a page edits sees its History, and so does a holder of `admin.audit.log.list`.** The page's owner says once who may edit it ([`bilibi_authz::page_history!`](../authz/README.md#history-of-a-page)); the host puts the **History** control on the title row. A page never places it.

| Reader | Sees |
| --- | --- |
| May edit the record | The record's own changes, and those of `HISTORY_KINDS` whose table they may list in full |
| Edits some of a page's sets | Those sets only. A set of settings is narrowed to the settings they may edit |
| Holds `admin.audit.log.list` | Everything the page's History covers |
| Anyone else | No control, and a refusal for a request made by hand |

The panel (`audit.page-history`) receives the page's service, operation and address from the server and asks the declaration again on every read, so nothing the browser sends chooses a record, a kind or a permission, and a grant that goes closes an open panel. AI connections read the same trail with `base.audit_views.record.history`, which takes the page's path and first checks that the page itself opens for the person.

**History** is on the title row for everyone in the table above, also before the first change. The number beside it counts the entries the panel lists, and is left out while there are none. It stays when a filter finds no matches.

| A save that | Reads |
| --- | --- |
| Changes nothing, or only fields the page hides | Not listed, and it does not use up the limit |
| Replaces a default for the first time (a setting, a renamed label) | **Set** |
| Adds a row to a set marked `overriding()`, such as a dated price | **Added**, with the values open |
| Creates any other record | **Created**, with the values behind **Show all** |

The quiet **History** action opens the [shared History panel](../ui/README.md#history) beside the record. On a phone the panel fills the screen. It lists up to 50 recent mutations, newest first, with one entry for each save and record it changed, and times in the top-bar zone. An edit recorded as one row per field still shows as one entry. Record ID, tenant ID, version and the created and updated times are left out, as are empty fields of a creation or deletion. Field and Person narrow that trail. Mine picks changes attributed to the signed-in account, including its AI changes. All clears the filters.

### How a value reads

| Stored | Shown |
| --- | --- |
| An id | The name, when this reader may see it. Otherwise the number: "Company #5", "User 7" |
| `2026-02-01` | A date, with no time |
| A time | The top-bar zone, with seconds |
| A list of objects | One line for each row added or removed, and for each field that changed in a row: "Sections › Revenue › Sign". A new order is one line |
| Yes or no, a permission, a setting's level | Words |

These need nothing from a page: `user_id`, `<role>_user_id`, `company_id`, `<role>_company_id`, `person_id`, `<role>_person_id`, `<kind>_id` of a kind `base/records` registers, and the plural of each. For any other id the module that writes the kind says which table it points at, with [`history_names!`](../authz/README.md#names-behind-ids). Data Mutations names them the same way. Every name is read with this reader's own permissions, so a name they may not see is a number to them.

### What an entry shows

Each entry shows the status, actor and any record-set title. An edit shows only the changed fields. A creation shows a summary and **Show all**. A deletion shows the removed values. Details holds the entry ID, exact time and audit attribution. AI changes show `AI@handle` when the directory knows the handle and **AI** otherwise. Imports identified by a recorded job outcome carry the **Import** tag and show who started the import in Details.

The same withholding and masking rules apply to the panel, including an expanded creation. The panel offers no reveal action.

### A panel that names its own kinds (`audit.record-history`)

**Use this only for a trail that belongs to no page of its own. It opens to `admin.audit.log.list` alone, because no owner said who may edit those records.**

```rust
PanelSpec { id: "company-record-history".into(), embed: "audit.record-history".into(),
    path: [("panel", "company-record-history"), ("kinds", "company"), ("id", id)]…, query: {} }
```

`kinds` is the comma-separated list of audit kinds the record uses (its current one and a legacy one). `panel` is the spec's own element ID. The optional `title` query renames the heading. Leave `id` out for a whole set of records: the panel then shows the latest changes to every record under `kinds` (up to 16 kinds). Such a host adds a `records` query that says what its kinds hold: a JSON list of sets such as `[{"kind":"base/settings","title":"Company settings","name":["key"],"filter":{"scope":"tenant"}}]`. Each entry is headed by the title of the first set that holds it and the entry's values for the `name` fields. `filter` is optional text values: a kind whose every set has one lists only the changes whose values before or after hold one of them. `records` with an `id` is refused.

Place it with the [standalone live panel anchor](../../../docs/live-pages.md#server-declared-panels-and-background-updates) using the spec's ID.

### How the panel behaves

The shared `DisclosureDismiss` hook preserves the open state across live patches. Close, Escape or a click outside dismisses the panel. The server reads the trail again on opening, filtering and host updates, so an open panel follows an in-page edit.

### Rows other modules keep beside a record

| The other module's row | Use |
| --- | --- |
| Has the record's own id | `HISTORY_KINDS`, below |
| Has an id of its own | [`history_part!`](../authz/README.md#rows-beside-another-modules-record) |

### Kinds other modules add (`HISTORY_KINDS`)

**A module that keeps its own row beside another module's record, keyed by the same id, adds its audit kind to that record's History; the record's page does not change.** A CRM profile beside a Core company is the case: its changes then show in the company's History beside the company's own.

```rust
inventory::submit! { Contribution::new(bilibi_audit_views::HISTORY_KINDS, "cx.profiles.company", provenance, &bilibi_audit_views::HistoryKind {
    record: "company", kind: "cx.profiles.company",
}) }
```

- `record` is the audit kind of a record page (`company`, `person`); `kind` is the contributor's own, written under that record's id. The panel adds every kind contributed for the record's kinds, so a page never lists another module's kinds. A page of whole sets has no such id and lists its own sets only.
- A reader without the audit permission sees a contributed kind when the Grid table that claims it (`record_types`) says which permissions read it and they hold all of them for every record. A kind no table claims stays with the audit permission.
- Checked at boot: both are audit kinds of at most 255 characters without `,`, they differ, a pair is declared once, and one record takes at most `HISTORY_KINDS_PER_RECORD` (6) added kinds, so with its own and a legacy one it stays within the embed's limit of 8.
- The reader's withheld fields apply per kind, as for the record's own (the contributor's Grid table names its record type).
- `examples/history-kinds.rs` declares one, writes two changes through the mutation boundary and serves the app: company 1's History lists them. `examples/page-history.rs` checks who sees what: an editor, a viewer, an auditor, another company, another workspace, a request made by hand and an AI connection. `examples/history-reading.rs` checks how a change reads: names, dates, empty saves, hidden fields, lists and other modules' rows.

## Recent activity (dashboard)

`bilibi_dashboard` entry `base-dashboard-recent-audit` (medium, order 30, offered
to holders of `admin.audit.log.list`, refreshed every two minutes) drawn by the
`audit.dashboard-activity` embed: the five latest mutations on registered record
kinds (`bilibi_records::RecordKind`) in the tenant, keeping internal machine
rows (sessions, settings, queues) in `/audit/mutations`. Each line uses the
event word, the record kind's plain singular noun (`Records::kind_nouns`) and
the resolved record name when readable (or recorded name when deleted). A
resolved record is a link. The embed is `SignedIn` so a card already on the page
survives a revoked grant and shows an em dash without reading. The open control
goes to `/audit/mutations`.

## Running it

`examples/actions-fixture.rs` inserts a fixed 64-action ledger (every actor kind
and event family, each result, diagnostic traffic, one bookmark), ending at 09:00 UTC yesterday so it is inside the default period, into a
disposable tenant and prints what each filter returns; see its header. Then open
`/audit/actions` as an account holding the capability (the fixture `admin`).

`examples/mutations-fixture.rs` inserts a fixed 40-mutation ledger (every actor
kind, created/updated/deleted, impersonation, a system principal, a legacy row,
timestamps, nested JSON, redacted secrets, a six-field change and a second
page) and makes the fixture account `staff@example.test` an audit reader whose roles
restrict `reference_items.unit_cost`. Open `/audit/mutations` as `admin` for the
values and as `staff` for "Restricted" in their place (the walkthrough fixture already
restricts the company tax ID and revenue for staff, which the Companies rows
show the same way); open `/companies/1` and press History for the trail.

Actions, Data Mutations and record history show "Client identity" separately from "Model (as reported)". Both are evidence; neither replaces the account attribution or grants permissions. AI writes the person did not approve also show the permission level ([Audit](../audit/README.md) lists the labels).

`examples/bounded-evidence.rs` checks the chain per tenant, the list bounds and verification as a queued job; it fails when one does not hold.

## Verify audit log

**`/audit/integrity` (platform operators with `admin.audit.log.list`) starts a background verification of every tenant's evidence chains and shows the latest one: running, whole, or where it breaks** (ADR 05; `base/audit` README, Hash chain and Verification).

| Part | Rule |
| --- | --- |
| Start | The browser and AI Connect call `base.audit_views.integrity.verify` to start a run and enqueue the `base/audit-views-verify` job in one audited transaction. Starting a run while acting as someone else is forbidden. The page says whether a refusal is a running verification, impersonation or a missing permission |
| Job | Runs as the operator who started the verification. Each attempt checks `admin.audit.log.list` and platform operator access again. It steps the verification (`bilibi_audit::advance_verification`) and hands over to a fresh job after five minutes, so no attempt is long |
| Page | Shows the latest verification and the rows and tenant chains checked per ledger. A 15-second fallback refresh brings progress and results. See [verification results and when another run can start](../audit/README.md#verification) |

In AI Connect, you can review a verification without selecting a company desk. You can review retention changes and a verification together. Review refuses a plan that changes one action's retention twice, starts a second verification, or starts one while another is running, so approval never fails where the preview could not succeed. Submit writes from other modules separately and follow the [partition removal rules](#partition-removal) for removals. Each retention change and verification start records the same event key as the browser action. [`examples/agent-parity.rs`](examples/agent-parity.rs) checks history, the queued jobs, permission refusals, persisted browser retention after a click and its stale replay, a combined plan's release and owned verification, and that opposing plans refuse rather than deadlock, on a disposable database.

## Partition removal

Platform operators with `admin.audit.partition.delete` set `audit.partition_retention_days` in System Settings, list months through `base.audit_views.partitions`, then review and commit `base.audit_views.partition.remove` with the ledger, month and a reason. No desk is needed. Submit partition removals separately from other writes. This keeps a retention change in the same plan from invalidating the preview counts. The preview shows how many rows will go and how many retained rows will stay. The operation rechecks the capability and the configured period in its audited transaction and records the removal under the operation key. A running verification blocks removal. Storage, checkpoints and the retention exemption are defined in [Audit](../audit/README.md#partition-retention).
