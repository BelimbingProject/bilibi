# Tenant labels

**Use it for:** a tenant renaming the words a module shows for a menu item, a record type or a field ("Companies" as "Clients"), stored as plain text against the stable ID; and contributing your module's own tenant customisation to the Customisations pages and to the agents' "what can I change here?" read.

**Not for:** renaming operation keys, routes or permission keys, translating a language (use `base/locale`), or a tenant's own value lists (use `base/picklists`).

A label override is data (ADR 28): a short plain text kept per tenant against a stable subject, so shared servers need no release and no customer code. It never changes an operation key, route or capability key, so agents, links and grants keep working under the old names.

| Kind | Subject ID | Shown by |
| --- | --- | --- |
| `menu` | A staff menu item ID (`base/menu`); portal items are excluded | The sidebar, the [menu-order reader preview](../menu_order/README.md) and the menu-order list. The workspace page picker and Menu Inspector show the contributed labels. |
| `record` | A Grid table ID (`base/grid`) | The record types Reports offers, in place of the table's own label. |
| `field` | `<table>.<field>`: a Grid table ID, a dot and a Grid field ID. Hidden fields are excluded | Every Grid column the tenant's readers see: list column heads, the table tab, filters, saved and shared views, Reports and exports. Record pages, forms and inline editors resolve the same words through `RecordWords`. |

A field label replaces the field's own word only; a column reached through a link still names the link in front (`Company › Name`), and a record field read through a link uses the target field's override, falling back to its own declared word. Admin screens that name a field by its stable identity (field restrictions) keep the module's word.

## Show a label (owner)

Read the tenant's overrides once per render with `Labels::labels(client, scope)` (`Arc<Labels>` from `bilibi_labels::SERVICE`), then ask the set for each word: `set.menu(id, default)`, `set.record(table, default)` and `set.field(table, field, default)` return the override or `default`. Never cache a set across requests or tenants, and never read `base_labels` yourself. Within one page load the overrides are read once and shared until a write or the load ends ([One page load asks once](../authz/README.md#one-page-load-asks-once)).

For column and record-field rendering, follow [Grid's label integration](../grid/README.md#shared-label-rendering). `base/grid` contributes the renamable record types and fields to a `SubjectSource` (`SUBJECTS`), so this module never depends on Grid.

## Change a label

| Who | How |
| --- | --- |
| A person | Administration › Customisations › Labels (`/admin/labels`), editing the **Custom label** column in place; clearing it restores the system label. Needs `base.labels.manage`; `base.labels.view` reads. |
| An agent | `base.labels.list`, `base.labels.set` and `base.labels.clear` (`kind` is `menu`, `record` or `field`), the same contracts the page calls. Writes are reviewed first. Each listed word also carries `page` (the address a menu item opens) and `record_kinds` (the Grid table and record types a record or field belongs to). |

A label is 1 to 60 characters of plain text; Askama escapes it wherever it is shown. A subject that no module declares is refused, and every change is audited as kind `label`.

Editors carry the `identity:version` token returned by `base.labels.list` (`0:0` for an unset override). Changed or replaced overrides and concurrent first writes are refused rather than overwritten.

The Tenant Owner system role includes `base.labels.view`, `base.labels.manage` and `base.labels.customisations.view`.

## Agent setup guide

With `base.labels.customisations.view`, search for **Customise my tenant** (`base.labels.customise`) for a worked setup, review, verification and recovery path. The guide includes [delegated tenant settings](../settings_editor/README.md#tenant-agent-operations). Its operation contracts and plan limit are generated at read time. For watcher reviews, read the installed automation vocabulary for tenant limits.

## Customisations pages

Two pages list customisations, so each person reviews their own and an administrator reviews the company's.

| Page | Address | Access | Lists |
| --- | --- | --- | --- |
| **Administration › Customisations** (Company customisations page) | `/admin/customisations` | `base.labels.customisations.view` | Label overrides, active and archived custom fields, shared list views and workspaces, company settings, menu order, print layouts, templates and [installation branding](../branding/README.md#change-it) where access allows. |
| **My settings › Customisations** | `/settings/customisations` | any signed-in person | Your own pins, landing page, dashboard arrangement and display currency (when `core/currency` is composed). |

The company page lists every customisation with its undo action in one table. The title row's [History](../audit_views/README.md#history-of-a-page) lists the kinds each section declares in `audit_kinds`, each to whoever may edit that section. Each entry is headed by its section's title and the record it changed, such as the setting's key. A kind shared with other records counts only the section's own changes: Company settings takes `base/settings` changes at tenant scope, Brand its three keys and Shared workspaces its company setting, so a person's own preferences stay out. Undo stays on the rows; the agent read `base.labels.receipts` still returns grouped receipts.

Use **Restore default** on a label override, **Archive** on an active field or **Restore** on an archived field, **Restore standard setting** on a company setting, **Restore standard order** on a menu group, **Withdraw workspace** on a published layout, **Remove pin** on a shortcut or **Restore default** on a personal landing page, dashboard region or display currency. Each action requires the owning module's write permission. A notice names any sections you lack permission to read.

A row returns a customisation to its standard setting. Three undos have no row and go through an AI bot, which reads them from [customisation receipts](#customisation-receipts): returning a label, custom field, setting or menu order to an earlier value, discarding an initial watcher draft and restoring an earlier watcher activation.

The company page shows the recorded change time when [Audit can match the current revision](../audit/README.md#record-revision-attribution). Its **Changed by** column names the person to whoever may edit that section or holds `admin.audit.log.list`, and otherwise displays **Restricted**. A person's own page has no **Changed by** column. Use the owner’s editor or agent operations to create or edit a customisation.

A module contributes one `CustomisationSection` under `SECTIONS` for each kind of customisation it owns. Declare the `audit_kinds` its changes are recorded under (empty when `personal`, or when another section already declares the same changes, as Archived custom fields does): `AuditKind::every(kind, name)`, or an `AuditKind` with a `filter` of field values when the owner records other changes under the same kind. `name` lists the recorded fields that say which record changed (`&["record_type", "key"]`). Add `.by_company("company_id")` when a change can be for one company and the section's permission does not reach every company, as Templates does: an editor then sees the workspace's changes and those of the companies they reach. Set `personal: true` only when every row is the signed-in person's own preference (the owner's read returns only the caller's rows); any other section shows on the company page. The section has two parts and declares at least one:

| Part | Feeds | Declares |
| --- | --- | --- |
| `undo` (`Undo`) | The page's rows: the company page's, or My settings › Customisations when `personal` is set | The read operation and input, row projection, and an optional `UndoAction` for a reviewed write |
| `changes` (`Changes`) | [What can be changed](#what-can-be-changed-agents) | Purpose, limits, guide, the reads that list every choice, and the change, preview, verify and restore operations |

Each page row supplies a stable audit kind, record ID and revision. A section with no `UndoAction` supplies inspection-only rows. For a section with an action, each row also supplies the versioned input for the write. The page retains that input server-side and accepts confirmation only for the displayed action, record and revision. The confirmation shows the action's `detail`, followed by the `summary` of the write's dry-run preview when the owner gives one. The preview's other facts are for agents and are never shown in the dialog, except `deletion_phrase` (and optional `deletion_title` and `deletion_detail`): when the preview gives `deletion_phrase` (for an unrecoverable deletion such as withdrawing a shared workspace), the page opens [`ConfirmDialog::typed_with_key`](../ui/README.md#typed-confirmation) and keeps a refused phrase inside the dialog. The confirmed action presents any typed phrase on the request scope to `PageContracts::commit`, then reads the sections again. For a section with an action, register the event and write contract with a [contributed page binding](../agent_api/README.md#shared-pages-with-contributed-owner-contracts) for `base/labels.customisations`. Project rows through the owner's read operation so its access checks apply.

For a private document preview, contribute a `PreviewLink` under `PREVIEW_LINKS` against the section's override read. The page renders the relative link beside Restore. The owner's `DOWNLOADS` service proves access again when opened.

## What can be changed (agents)

**One read answers "what can I change here?":** `base.labels.customisations.discover`, for any signed-in person's agent. It adds no page.

| Input | Meaning |
| --- | --- |
| `on_page` | The exact page path, such as `/companies` |
| `record_kind` | A kind of record by any stable ID its owners know it by (`company`, `companies`); given with `on_page`, the choice must match both |
| `purpose` | A few words such as `rename column` matched against the choice’s name, ID and purpose terms |
| `page`, `page_size` | A bounded page of choices: 25 unless asked, at most 100 |

The answer holds:

- **`choices`:** one page of what may be changed, whether or not the tenant has changed it. Each has its section, subject, title, `on_page`, `record_kinds`, `target` (`tenant`), the value in effect, default, `source`, `customised`, `version` and any choice-specific `limits`. Use `input` for the choice's identifying write fields, `verify_input` for the verify operation, and `available_writes` for the write operations supported for the choice and caller. A value that may not be read (a secret) is `{"restricted":true}`.
- **`sections`:** for each section with a match, its purpose, target, limits, guide and its read, change, preview, verify and restore operations, with `available` based on the operation’s capability and channel. Planning a change operation as a dry run is always a preview; `preview` names an extra read when the owner has one.
- **`meta.page`:** the page, page size and total number of choices.

Permissions are the owners' own. The read takes one capability snapshot, then calls each section's read operations through `Registry::call_on` on the caller's connection, so every owner applies its capability, tenant scope and field restrictions, and the response omits unreadable sections. Nothing is read from another tenant, and no scope, tenant or actor comes from input.

Contribute `changes` with the section. Boot refuses a section whose reads are missing, are not reads or need a transaction, whose change or restore operation is not a reviewed write, or whose guide is not registered. `choices` projects the read results into `Choice` rows: fill `page` and `record_kinds` with what the owner knows and give each choice `keywords` for the actions and subjects it covers, and leave `value` as `None` when it must not be read.

| Section | Owner | Choices |
| --- | --- | --- |
| Labels | `base/labels` | Every menu item, record type and field that may be renamed |
| Custom fields | [`base/custom_fields`](../custom_fields/README.md) | Every kind of record that takes fields, then each field |
| Shared list views | [`base/grid`](../grid/README.md) | Every list page the caller may open and its visible saved views |
| Company settings | [`base/settings_editor`](../settings_editor/README.md) | Every setting delegated to tenant administrators |
| Menu order | [`base/menu_order`](../menu_order/README.md) | Every sibling group of the staff menu |

Shared views can be removed from the Company customisations page. An initial unapproved watcher draft is discarded through an AI bot (`base.watchers.discard_draft`). Setup-pack additions appear under their owners.

## Customisation receipts

`base.labels.receipts` returns audited label, custom field, delegated setting, shared view, initial watcher draft, watcher activation and menu order changes to an agent. The Company customisations page lists current rows. Each receipt shows who made the change, the recorded before and after, and the effective result. For impersonation, the operator appears first, followed by the account they acted as. The Customisations grant and each owner's access and redaction rules determine which changes are visible.

Each page of results holds whole trace groups. Pass `next_before` as `before` to continue through retained history. A receipt whose change is still current has `can_undo` and names its correction under `undo`: the owner's reviewed operation and its input. The agent plans that operation like any other write, and the owner rechecks access and freshness. Undo is refused when it would withdraw a condition an approved watcher uses. Shared views are removed from their row on the Company customisations page. Encrypted settings have receipts without an undo.

An owner contributes a `ReceiptSource` under `RECEIPT_SOURCES` with the audit kind, required capability, optional audit subject filter and authorized projection of current and historical values. The filter excludes unrelated records before paging. Corrections use an existing reviewed owner operation.

Shared view changes appear only for lists that register page metadata.
