# Core Company

`apps/core/company` owns the Organisation of the approved party model
(`apps/core/party/CONTRACT.md`): the `companies` table, its reference catalogs
(legal entity types, department types), a company's departments, the tenant's
primary company and the provisioning commands. The public API is the
`core/company.companies` service (`CompanyService`) and what the crate root
exports: the functions other owners call on their own connection or
transaction (`authorize_record_target`, `authorize_target`, `require_writable`, `lock_account_company`,
`create`, `create_department`, `apply_lifecycle`, `assign_relationship`, the primary-company
functions, ...) and the types they take and return. Every module is private, so
table layout and SQL stay private too. The module-owned pages (`web.rs`, `web/views.rs`) serve
`/companies`, `/companies/create` and `/companies/{id}`, and
`web/relationships.rs` serves `/companies/relationship-types`,
`/companies/{id}/relationships` and the `company.relationships` embed,
through shared UI components.

## Record facts

The Company page offers bounded counts of departments and direct sub-companies through the record facts port, shown on **Structure** with the records they count. Each count checks `admin.company.view`, is scoped to the tenant and reads at most 1,001 rows; counts above 1,000 display as `1000+`. The strip above the tabs instead shows the company's own phone and email, each a link, followed by any other contributed company facts; a blank or restricted value is left out.

## Schema (K1, `migrations/004-organisation.sql`)

Additive over the frozen original migration: every existing company keeps its id, tenant and `/companies/{id}` URL, and `OrganisationId` is that id. `companies` gains these columns (`parent_id`, `code`, `legal_name`, `registration_number`, `legal_entity_type_id`, `jurisdiction`, `website`, `scope_activities`, `metadata`, `updated_at`). Creation suggests a code of at most 12 characters using whole name words and omitting trailing legal forms such as Sdn Bhd, Berhad and Ltd. It truncates the first word only when needed to fit the limit. For example, `BLUE HERON RUBBER (M) SDN. BHD.` becomes `blue_heron`, and `Globex (MSC) Berhad` becomes `globex_msc`. Taken suggestions get `_2`, `_3` and so on within the limit. A person can replace the form's suggestion with a code up to 255 characters, including an imported code. If they clear the field, Bilibi chooses the code. The shared rule lives in `bilibi_party::default_code`. The code stays fixed after creation and is **unique within a tenant**, because a constraint spanning tenants would let one tenant learn another's codes. A parent is a company of the same tenant (`(tenant_id, parent_id)` foreign key) and never the row itself.

`company_legal_entity_types` and `company_department_types` are global
catalogs with no tenant column (code unique, `version` for optimistic
updates). A type's code holds only letters, digits, `_`, `-` and `.` (case kept) and is fixed once created. `company_departments` carries `tenant_id` with a scoped foreign key
to its company, one row per type per company, and `head_affiliation_id`: the
head's affiliation with the company under the party model, which K18 binds
with a foreign key and an API. `tenant_primary_companies` is the explicit
tenant → primary company relationship; nothing infers it from an id or the
oldest company. The migration also advances the `companies` identity past
rows inserted with explicit ids.

The production seed `company-legal-entity-types-v1` inserts Belimbing's eleven common legal forms, from sole proprietorship to branch office, each with a one-line description. It uses `ON CONFLICT (code) DO NOTHING`. After the first apply the seed ledger skips that version, so an edit, a deactivation or an added type stays on the next `bilibi-web seed`.

## Capabilities and reach

`contributions.rs` declares Belimbing's keys: `admin.company.view`, `.list`,
`.create`, `.update`, `.delete` and `admin.company.tenant-wide.manage`, with
`admin.company.customer.manage` and `admin.company.vendor.manage` beside them. It
extends `tenant_owner` (all) and `hr` (list and view), and defines the built-in **Sales** (`sales`) and **Supply chain** (`supply_chain`) roles. The walkthrough fixture grants its `manager`
(view, list, create, update, delete and `admin.company.tenant-wide.manage`), `clerk` (view, list, update) and `viewer` (view, list) from the same keys.

**Pick the check by what changes:**

| What changes | Check | Reaches |
| --- | --- | --- |
| A company's own record: details, status, departments, addresses, contacts, relationships, attachments | `authorize_record_target` | The current desk, customers with `admin.company.customer.manage`, vendors with `admin.company.vendor.manage`, and any company with the tenant-wide key |
| Setting a company up: desks, sign-in, settings, time zone, primary company | `authorize_target` | The current desk, and any company with the tenant-wide key |
| Operational records a workplace owns | `authorize_work_target` | Companies where the person has a desk |

- **Sales** holds the customer key and **Supply chain** the vendor key, each with the company, address and contact permissions to add and keep a partner. Neither key is part of Staff. To add more to either role, contribute `RoleDefinition::extension(bilibi_company::SALES_ROLE, &[..])` or `SUPPLY_CHAIN_ROLE`. Review the [ordinary job declaration](../../base/authz/README.md#ordinary-jobs) for each extension. An unmarked extension keeps the whole role protected for account edits.
- A prospect counts as a customer. Only a current link whose source is one of the organisation's own companies makes a company a customer, prospect or vendor for the two partner rights. A company linked as both, or as neither, opens with either key. Neither key opens one of the organisation's own companies, which are the ones [Tenant setup](#tenant-setup-from-the-operator-console) lists. [ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#company-records) has the rule, its reasons and the case of a group company without a desk.
- Assigning, changing dates on, ending or unlinking a `customer` or `prospect` link also requires `admin.company.customer.manage` (or `admin.company.tenant-wide.manage`), and a `vendor` link requires `admin.company.vendor.manage` (or `admin.company.tenant-wide.manage`). Other relationship roles keep the ordinary company-update rule, and system principals keep their existing behaviour.
- Creating a company under one of the organisation's own companies, or changing a company's parent when the company, its current parent or its new parent is one of the organisation's own companies, requires `admin.company.tenant-wide.manage` (or a system principal). Creating and moving companies wholly outside the organisation's own group stays open to the partner rights under `authorize_record_target`.
- Staff holds no company permissions. Assign list and view to company readers and add update for people who maintain their current company. Keep deletion and tenant-wide management with Tenant Owner or a role assigned for those duties.
- A tenant that already has its own role named Sales or Supply chain, or with that code, keeps it unchanged and does not get the built-in one ([Base Authz](../../base/authz/README.md)). Its owner ticks **Edit customers** or **Edit vendors** on that role instead, with the company, address and contact permissions the built-in role holds: the two rights say which companies a person reaches, not what they may do there.
- A page asks `may_change_record` whether to offer a change and shows `record_refusal`, which names the permission to ask for, when it may not. A plan step on a company the same plan creates asks `authorize_new_record`, and the commit checks the real company.
- Proof: `cargo run -p bilibi-web --example staff-company-reach-walkthrough`.

Extra desks do not widen either record check. A named system principal's scope
(`Scope::principal()`, SP1) is affiliated with no company: once granted the
capability in the tenant it reaches every live company of that tenant, in
`authorize_record_target`, `authorize_target`, `Directory::selectable` and `Directory::target` alike;
`require_writable` is the same archived check for it. The pages and Grid catalog ask these same durable keys. List and detail use
`.list` and `.view`; field saves and lifecycle commands use `.update` plus
company reach. The generic field editor never accepts `status`.

## Tenant setup from the operator console

**The platform operator's tenant-setup scope (`Scope::setup_operator`, [ADR 36](../../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md)) reaches only the tenant's own companies, never its trade.**

- Own companies for setup and record management include the primary company, its ancestors and descendants, and companies with a retained explicit desk row (`WorkAccess::staffed`, answered by Core User). A retained desk row can protect a company record even after the account is deleted. [Workplace eligibility](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#desk-is-the-access-gate-for-company-scoped-work) uses `WorkAccess::staffed_for_work`.
- For such a scope `authorize_record_target`, `authorize_target`, `detail`, `require_writable` and the directory admit only own companies, and `list`, `list_by_name` and `core.company.list` list only them (`src/setup.rs`). Their own fields are setup; addresses stay with the tenant.
- Customers, vendors, prospects and partners, company relationships, relationship roles, duplicate matches and hierarchies are the tenant's business data: their facades refuse a setup scope outright.

## The current company

**Contacts you trade with, workplaces you work in.** The top bar’s **Switch desk** lists reachable operating companies. Core User owns [staff desk assignments](../user/README.md#desks) and their audit. Workplace access grants no action capabilities.

See [which companies count as workplaces](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#desk-is-the-access-gate-for-company-scoped-work) when companies in the same group trade with each other.

`Scope::current_company()` is the chosen desk while the user still reaches it, else their remembered or first valid desk, or none. It is the default company on a create form and a list filter. Tenant-wide management still permits managing company records but adds no desks. Use the record and setup checks in [Capabilities and reach](#capabilities-and-reach) for a company itself, and `authorize_work_target` plus the owner's capability for company-owned operational records. `authorize_work_target` implements the [work-access rules in ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md). It accepts the caller’s object-safe `ProofClient`, so owner transactions and proof callbacks keep the same connection. Use `work_companies`, `reaches_work` and `work_keys` to check role grants across the eligible workplaces. For a list of candidate accounts, `authorize_work_targets(client, authentication, scope, company, capability, accounts)` returns one result per account in input order, authenticating each as live staff of the caller's tenant and applying the same operating-company, desk/All desks and sign-in rules in batched reads; a refusal for one account never hides another's answer.

| Piece | Owner | Contract |
| --- | --- | --- |
| `bilibi_company::reachable(client, scope, id)` | Company | `true` for a live operating company of the tenant the account reaches: one assigned through an explicit desk (including an archived one, read-only) or a non-archived operating company under an explicit all-desks grant. Never an error for a missing or other-tenant id |
| `Directory::reachable` (`OrganisationDirectory`) | Company | The same desk access, listed: what the top bar's switcher offers (every non-archived operating company when `all_desks` is on plus any explicit desks), an archived company flagged `archived`. No capability is asked, because the list is the reach alone |
| `sessions.company_id` and `Sessions::choose_company` | Base Session | The stored choice; `NULL` lets Tenancy select the remembered or first valid desk. See [Base Session](../../base/session/README.md#current-company) |
| `ActorVerifier::reaches_company` | Core User, through `reachable` | Proves the stored choice on every authentication; a choice the account no longer reaches is dropped from the scope and the session edge forgets it |
| `UserService::choose_company` | Core User | [Desk selection contract](../user/README.md#current-company) |
| `POST /session/company` | Web | The top bar's form ([Web README](../../web/README.md)) |
| `core.company.reachable` | Company | Operating companies where the caller holds a desk (or all-desks for non-archived ones) and `admin.company.view` (`work_companies`); an archived one with an explicit desk stays listed read-only |

The dashboard's Current company card follows `current_company()`. The switcher lists every live desk by name, with a type-to-find box past eight. While viewing as another account, choices follow the desk intersection in [ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#desk-is-the-access-gate-for-company-scoped-work). Leaving restores the operator's choice. Switching desks never crosses a tenant.

### Archived companies

**An archived company is read-only, not locked out.** Its records, reports and books stay available for audit and statutory retention ([ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#archived-workplaces-stay-readable)).

| Who | Reads | Writes |
| --- | --- | --- |
| A person with an explicit desk there and a role that holds the owner's capability | Allowed: `authorize_work_target` passes | Refused by `require_writable`: `WriteError::Archived`, a Domain's `CompanyArchived` |
| A role that does not reach it | Refused | Refused |

- Archiving changes the status and keeps desks and sessions. The roles the company's sign-in provider gave stay with people who have a desk there; anyone who reached it only through **All desks** loses them.
- No new desk is given in an archived company, on any path. A desk there can still be removed.
- The switcher shows an archived desk with an Archived badge; the default desk prefers an unarchived one.
- Every write into a company holds `require_writable` in its own transaction. `authorize_work_target` alone never refuses an archived company.

## Public company summaries

`organisation::Directory` returns `bilibi_tenancy::NamedOrganisation` with the company's `id`, display `name`, full `status` and existing `archived` flag.

| Field | Meaning |
| --- | --- |
| `status` | Stored lifecycle state: `active`, `pending`, `suspended` or `archived` |
| `archived` | `true` exactly when `status == "archived"`; retained for existing readers |

All the naming directory methods (`in_scope`, `named`, `selectable`, `target`, `lookup`) carry the status. They retain their existing tenant, capability and reach rules. `selectable` excludes archived companies but still includes pending and suspended companies when otherwise permitted. Status grants no authority and does not change account eligibility.

Base Records picker search uses `CompanyRecords::select_many`, which leaves archived companies out and still includes pending and suspended ones. `select` and `authorize` still accept an archived company, so a reference already stored stays named and a save that keeps it still passes. Global search still finds archived companies.

Domains that need an active-company chooser can carry `summary.status` through their own summary and filter with `summary.status == "active"`. Keep authorization at the existing directory or owner boundary; do not query Company's tables. This Platform change supplies the status only; each Domain owns its chooser policy.

Existing readers can keep using `archived`. A custom `OrganisationDirectory` implementation that constructs `NamedOrganisation` must also set `status` from its company lifecycle state and keep `archived` consistent. Exhaustive destructuring must include `status` or `..`.

## Reads in another module's transaction

**Pass your existing connection to Company when previewing or saving a Finance customer.** These reads take `&dyn bilibi_tenancy::ReadClient`, so an operation preview and a mutation transaction use the same API. They never acquire a pooled connection or commit the caller's transaction.

| Function | Result and access |
| --- | --- |
| `preview_create(client, scope, new)` | Normalized company fields and `CreateMatches` under `admin.company.create`, using the create page's validation, references, restrictions and matching rules. Returns `Ok(Ok(CreatePreview))`, `Ok(Err(Vec<FieldError>))` for invalid fields, or an outer access/database error |
| `preview_create_with_fields(client, scope, new, fields)` | The same preview with Extension fields, including their restrictions and current active pick-list choices |
| `create_matches(client, scope, new)` | Duplicate suggestions under `admin.company.create`: `likely` remains available without list access; `candidates` is `None` unless the caller also holds `admin.company.list` |
| `duplicates(client, scope, query)` | Scored duplicate candidates under `admin.company.list`, with the same bounds and matching settings as the create page |
| `detail(client, scope, company_id)` | Company facts and restricted field names under `admin.company.view`; masks match the ordinary detail page, including Extension field aliases. A missing, deleted or other-tenant company is `NotFound` |
| `details(client, scope, ids)` | `detail` for a list, such as the rows of a page, with one permission check and one read. A company `detail` would refuse or not find is left out |
| `relationship_role_by_code(client, scope, code)` | `Option<RelationshipRole>` under `admin.company.view`. The tenant comes only from `scope`. Retired entries remain visible with `retired_on`; this read never installs defaults |
| `current_relationship(client, scope, source, target, role)` | `Option<Relationship>` for that directed pair and role under `admin.company.view`. Both dates include their endpoints; null dates are unbounded. Future, ended and unlinked intervals do not qualify. Overlaps choose the latest start, then highest id. Role retirement keeps existing links effective |
| `current_relationships(client, scope, source, targets, role)` | `current_relationship` for a list of targets, with one permission check and one read: at most one for each target |

A relationship grants no access. Company facts and relationship reads retain the existing view capability and tenant boundaries; writes still require company reach. Use [`bilibi_address::billing_address`](../address/README.md#billing-address-in-another-modules-transaction) to freeze an address for a document date.

**Preview on the connection you already hold, then pass the reviewed input to `create` in your mutation transaction.** `CreatePreview::company` contains trimmed values, the chosen or generated fixed code and initial status; `CreatePreview::matches` contains duplicate suggestions. The preview for `core.company.create` shares this validation and matching code. Uncommitted companies, reference changes, restrictions and settings are visible through the caller's transaction.

The facade preview returns a proposed code and matching companies. At save, `create` rechecks authorization, references, code uniqueness and the [duplicate rules](#duplicate-candidates) under its existing locks. `CompanyService::create_matches` and `CompanyService::duplicates` remain convenient when the caller holds no connection; use the crate-root functions when you already hold one.

`bilibi_company::create(tx, scope, new)` composes company creation in the caller's `MutationTransaction`. It keeps validation, duplicate review (`NewCompany::create_anyway`), field restrictions, reference checks, locks and audit capture. The caller commits or rolls back the whole operation. There is no second transaction.

To inspect uncommitted reads, rollback, dates, masking, direct denies and reads with every pool connection held, use a freshly migrated disposable database. Initialize its Dev instance role through the production seeds before running the walkthrough; ordinary grant changes otherwise require an enrolled second factor:

```sh
BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production
BILIBI_CALLER_READS=disposable cargo run -p bilibi-company --example caller-reads-walkthrough --locked
```

## Writes

Every write takes the sealed scope, checks its capability at the moment of
the call and records its rows through the caller's `MutationTransaction`
(`tx.mutate`); the service opens one transaction per call and commits only a
saved outcome. A refusal (`CreateOutcome::Refused`, `Outcome::Refused`) lists
`FieldError`s in the source's wording and is an outcome, never an `Error`;
`WriteError` names `NotFound`, `Archived`, `InUse` and `Stale`.

- `organisation::create` / `preview`: trims and defaults (`status` active, code from
  the name), refuses a field the actor's role restricts, proves the parent,
  legal entity type, jurisdiction (`bilibi_geonames::country_known`, so only
  a country Geonames holds is recordable) and code
  uniqueness on the write's transaction under a per-code advisory lock. Automatic suggestions are allocated under the tenant lock. An email that fails its shape is reported together with a typed code another company already holds. A phone follows the Person owner's rule (`bilibi_person::phone_shaped`: at least one digit, only digits, spaces and `+ - ( ) .`); a website is a host name with a dot, optionally after `http://` or `https://` and before a port or path. The same rules apply to an inline edit and `core.company.update`; the strip above the tabs links a phone saved before the rule only when it is one.
- `bilibi_company::require_writable` is the one archived check: a live company
  whose status is `archived` is read-only for good, for its own facts and
  every record it owns. With locking enabled it uses `FOR NO KEY UPDATE`: this
  holds the judged status through commit and remains compatible with Queue's
  `FOR KEY SHARE` workplace proof. Reads never ask it.
- Company's field, primary and eligibility writes lock with `FOR NO KEY UPDATE`, so a queued job holding its `Execution::begin` fence can make them. Archiving keeps `FOR UPDATE` on purpose: it waits for jobs fenced on that company, so none keeps writing into a company being archived. A queued job therefore cannot archive the company its own fence covers. Changing a company code is not fence-compatible (`code` is a unique key column, so its update waits on the fence's `FOR KEY SHARE`): a job working on that company is refused at once with a message pointing to the company page. Saving other fields with an unchanged code works.
- `organisation::Provider` is the `OrganisationProvider` Tenancy's
  `PartyProofs` proves targets with: a live, unarchived company of the
  actor's tenant, bound at the service factory.
- `bilibi_company::Directory` is Tenancy's `OrganisationDirectory` (K15), bound
  beside it: the companies a Base picker may offer (`in_scope`: every live
  company, archived flagged; `selectable`: the unarchived ones the actor may
  target with a capability, current company or tenant-wide, filtered in SQL
  so an actor without the tenant-wide reach reads only its current company),
  `named`: the live ones among given ids (Authz asks only about the companies
  that own a role), `find`: the unarchived ones whatever the actor's reach,
  for a write that proves its company itself (a role's owner), and `target`,
  the `authorize_target` rule on the sealed proof connection. `selectable` and
  `find` take an `OrganisationSearch` (text over name, legal name and code,
  optional ids, a limit) applied in SQL, so a picker reads at most one page of
  companies, never every company of the tenant. The settings editor's company
  picker, the Authz role create and grant pickers, the privacy request picker
  and the account and desk pickers read it; Base never queries `companies`. Migration `006-authz-role-owner` contributes the
  scoped foreign key behind Authz's `roles.company_id`.
- `files` (K15) is the private-file owner: the Media attachment subject
  `core.company` and the Artifacts owner `core.company` (`bilibi_company::FILES`).
  Attachment metadata inspection and downloads need `admin.company.view` and a live company of the tenant; writes
  need `.update` (purge `.delete`), the actor's reach and an unarchived
  company; a document's reference must name the company it is filed under.
  Use these, not a hand-rolled check, for any file attached to a company.
- `reference_types` and `departments` own the rules for [reference-type and department changes](#reference-type-and-department-pages-k4).
- `primary::assign` locks the tenant row, then the company row, judges the
  company under that lock (archived refused) and assigns or transfers.

Inline edits on the original detail page (`save`) now accept code, legal name,
registration number, jurisdiction and website with the same rules; `status`
is read-only there; K3 adds the lifecycle dialog. Forged generic status
edits are rejected in the domain too.

## Agent operations

`agent_operations.rs` registers `core.company.list`, `core.company.get`, `core.company.reachable` (the companies the caller may work in, see [The current company](#the-current-company)), `core.company.duplicates`, `core.company.lookup` (at most two companies with a registration number or name, ignoring case, punctuation, spacing and how Sdn Bhd is spelled; imports use it to find duplicates) and `core.company.hierarchy` (see [Duplicate candidates](#duplicate-candidates) and [Company hierarchies](#company-hierarchies)).

`core.company.create` validates the draft, previews [duplicate candidates](#duplicate-candidates) and reserves the proposed code within the plan. It saves scalar, contributed and custom fields along with the optional JSON objects `scope_activities` and `metadata` in the plan's transaction.

The module also exposes `core.company.update` (a reviewed
write using the supplied Company version, a nonempty `fields`
patch, null to clear an optional field, and commit-time reach, restriction,
version and value checks). Its `fields` take the Company's own facts (`name`, `code`, `legal_name`, `registration_number`, `tax_id`, `jurisdiction`, `email`, `phone`, `website`, `revenue`), `legal_entity_type_id`, `metadata`, `business_activities` for a list of names, and `scope_activities` for structured data beside contributed and custom fields. The record page's legal entity picker and business-activity controls call this same operation through `PageContracts`. For Company metadata, use the operation. Each own fact goes through the page's inline edit (`edit_in`) on the plan's transaction, structured and reference details go through `save_detail_in`, and contributed fields follow at the resulting version. Preview refuses a `code` another company holds or an earlier step of the plan reserved, an unknown Legal Entity Type, or malformed structured data. Preview requires Company view permission before it
shows before/after values;
the result returns the Company ID, new version and path for Get readback; Get also returns `metadata` and `scope_activities`. [The details walkthrough](examples/company-details-parity.rs) checks that the page and an authenticated AI Connect connection record the same history for these writes. The
`core.company` guide documents both. A restricted
field arrives as `{"restricted": true}`. The handlers read through a pool
bound once by the service factory.

`core.company.company.change_status` is the reviewed operation behind **Status** on the Company record page's Administration tab. Read the current `version` with `core.company.get`, then supply the company record `id`, that `version`, the `operation` (`activate`, `reactivate`, `suspend` or `archive`) and an optional `reason`. The operation keeps the selected desk. Preview requires Company view permission and checks the [lifecycle rules](#lifecycle-and-customer-account-freeze-k2). Commit rechecks the transition and returns the company ID, new status, version and record path.

The [department and reference-type pages](#reference-type-and-department-pages-k4) and [platform-operator setup](#platform-operator-setup-and-dashboard-panels-k17) share reviewed writes with AI Connect through `PageContracts`. Use the `core.company.administration` guide and the live operation schemas to find inputs. Permanent department removal (`core.company.department.delete`) requires a person typing the confirmation phrase on the page; AI Connect calls are refused, while department status changes remain reversible. Administration writes may share a plan with each other, and each change is recorded under its own operation key; a plan that adds any other write is refused. A plan reserves the company, department and reference-type rows it changes and locks them in id order before any owner commit, and previews take no write locks. [The administration parity walkthrough](examples/company-administration-parity.rs) compares history from the live page handlers and an authenticated AI Connect connection. It uses Chromium to submit the Add Department, department head, reference-type New/Edit and both primary-company forms, and to submit or click the department status, removal and reference-type availability and deletion controls. It also proves the lock order, mixed plans and field restrictions.

Use separate plans when changing the same company's status and parent, repeating either change, or combining either change with a field edit that advances the version. Read the new version before submitting the next plan. A field update with nothing to save can precede a status or parent change. Put work that requires a writable company before archiving it.

`core.company.list` reads the search text as Base Search does for a normalized kind (`bilibi_search::normalized_terms`, [accents and punctuation](../../base/search/README.md#what-a-search-does)): each word as a prefix of a word in the name, code or legal name, all words required, `"a phrase"` in order and `-word` excluded, and a plain lookup also as PostgreSQL parses the whole text, so `Amazon.com` or `PO-2024-001` typed in full is found. It matches through the indexed `search_vector` (`core-company-015-search-normalize`); email and jurisdiction are not searched. It reads in one read-only transaction under Grid's `BOUNDS` (2 s per statement, 500 ms lock wait), so a search the server cannot finish in time is refused as temporarily unavailable instead of holding a pooled connection. `bilibi_company::search` is the same read on the caller's connection, which sets its own bounds.

## Own companies and relationship roles in the list

**One list, three ways to narrow it: own companies, relationship role, and the Relationship column.** A group with thousands of customers and vendors finds its own companies in one step; no second page or menu item exists for them.

- **Own** is [`tenant_own`](#tenant-setup-from-the-operator-console): the primary company, its hierarchy and every company where staff hold a desk. The **Own companies** filter keeps those, **Other companies** keeps the rest.
- **Relationship** keeps companies that a current link from an own company gives that role (`customer`, `vendor`, `prospect`, `partner` or a role the tenant added). An ended, unlinked or not yet started link does not count, nor does a link from a company that is not an own company. This is the rule the [partner rights](#capabilities-and-reach) use.
- The **Relationship** column is on by default and in the table tab. It shows **Own company** and each role by name, or `—`. It is not sortable, because a company can hold several roles.
- Both filters and the column need `admin.company.view`; a reader with only `admin.company.list` sees the list as before, with no filter, no column and no `own` or `relationships` in the answer. A tenant-setup scope keeps only `own` (filter and field) and omits `relationships`, because relationships stay closed to it. The filters only narrow: no company becomes visible that the list did not already show. An address that carries `own` or `relationship` for a reader without that right, or an unknown role code, drops it.
- The address keeps them as `own=own|other` and `relationship=<role code>`; saved views carry them with the other filters.
- `core.company.list` takes `own` (boolean) and `relationship` (a role code) and returns `own` and, when roles are readable, `relationships` (`code` and `name`) on each company. A filter the caller may not use is refused.
- In Rust, `Params` and `SearchQuery` gain `own: Option<bool>` and `relationship: String`, and `Page` and `Entry` gain `standing`. A caller that builds them field by field adds the new fields or uses `..Default::default()`.
- Proof: `BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example own-vs-partners-walkthrough --locked` (20,000 partners).

## Static Extension-owned fields

Company accepts build-time `CompanyFieldContribution` entries on
`core/company.company_fields`. An Extension depends on Company and contributes
stable, globally unique lowercase field IDs and labels; Company never depends
on the Extension. Discovery rejects duplicate IDs, built-in collisions and
unsupported lengths before the app starts. The contract supports optional text fields up to 10,000 characters so JSON-escaped values fit in a Company live-form event frame, and optional calendar dates stored by the contributing Extension as PostgreSQL `DATE` values and passed as canonical `YYYY-MM-DD` strings.

The Extension owns its field table and migration. Its Grid contribution declares
the tenant-scoped source and a direct `One` link with an `On` join from
`companies`; its `RecordFields` contribution supplies the direct
`extension_table.field` Grid path and detail label. Company
uses the static field declaration for create and detail controls, and calls the
owner's scoped read callback for Company pages and agent reads. The callback
receives the read-only `OperationClient`, so reviewed previews use the plan's
existing transaction rather than checking out a second database connection.
The owner must bind the sealed scope's tenant in every read and write. Direct links let Company
join each contributor source once for list sorting and filtering. Each contributor table must enforce a unique Company key (for example, `UNIQUE (tenant_id, company_id)`); otherwise the join can duplicate Company rows and inflate counts.

Create and update callbacks run inside Company's mutation transaction through a
borrowed SQL transaction and return field values before and after their write. Company
captures those values as a `company` audit change; an inline update also
increments the Company record version. Callbacks do not open or commit a
transaction and do not record audit rows themselves. Company rechecks reach
and current field restrictions before invoking a write. A restriction on either
the Company field ID or its Extension table field ID masks the Company value and
refuses writes. Authz maps both identities to the Company's audit kind and the
Extension table's declared audit kinds, so the same value is withheld under
either record identity, including when the target field is protected from new
restrictions. Grid prunes the corresponding dotted path from each fresh scoped
catalog.

Contributed inline saves call `core.company.update` through `PageContracts`, the same operation agents use. Empty controls send `null` to clear an optional field. Agent text and choice inputs also normalize an empty string to `null`.

The same fields appear in the reviewed `core.company.create` and
`core.company.update` schemas (`format: date` for dates) and are accepted by
their preview and commit handlers. The update schema nests only installed
field IDs under `fields`, declares optional fields nullable for explicit
clearing, and never allows built-in Company facts in that patch. Unknown keys,
empty patches and invalid values are refused. A choice field names a standalone tenant pick-list declared by that same Extension; dependent lists are rejected at discovery because Company has no parent selector for them. Company stores only the stable code and uses `base/picklists` for fresh tenant-scoped choices, defaults, localized labels and transactional write checks. The agent schema describes the stable code and pick-list key without freezing tenant values. Create, inline updates and reviewed agent updates recheck assignments in Company's mutation transaction; retired current values remain readable with a retired marker, unchanged retired choices may be retained, and retired codes cannot be newly assigned. Grid projects the stored code and renders its current pick-list label. Choice sorting and filtering are described below. Date fields use the shared date input on create and detail; both show dates as `6 Nov 2026` while the editor and agent API use canonical `YYYY-MM-DD`. List and detail agent output uses
the same field IDs, with restricted values replaced by the shared restricted
marker. Runtime tenant-defined fields, JSON storage and reference fields are
not part of this static contract.

### Upgrade notes for field contributors

`CompanyFieldKind` now includes `Date` and `Choice`. Update exhaustive matches. Date contributions use canonical `YYYY-MM-DD` calendar dates backed by PostgreSQL `DATE` columns. A choice contribution names a standalone tenant pick-list declared by the same Extension; add the `base/picklists` dependency, declare the list with stable codes, and contribute its Production reconcile seed. Company stores those codes and resolves their current labels through the PickLists facade; do not add a field-owned options table or freeze tenant codes into the agent schema.

Read callbacks now receive `&dyn bilibi_agent_api::OperationClient` instead of
`&Client`. Use its read methods and do not check out another pool connection;
the adapter keeps reviewed preview reads on the plan's existing transaction.

Existing callers of `CompanyService::create_with_context` must pass the new
`CompanyFieldValues` argument between `new` and `activities` (use an empty map
when no contributed values are supplied). Owners constructing Authz
`CatalogField` values must also populate `restriction_aliases` with the actual
target table, field identity and that table's `record_types`; for linked Grid
paths, resolve the path instead of treating its first segment as a table ID.
Write callbacks must return exactly the values supplied by Company; callbacks
that normalize a reviewed value are refused and rolled back. Callers of Grid's
`PageColumns::with_record_slots` must handle its `Result` and propagate or map
invalid and duplicate slot errors. Callers that construct `InlineField` with a
struct literal must initialize `display_value` and `input_type`; prefer
`InlineField::new` with its builder methods. Contributed field IDs must not use Company
form transport keys or Company agent request/response envelope keys; discovery
rejects those names before the app starts.

## Tenant-defined custom fields

Company is a `base/custom_fields` record type (`company`): an administrator adds the field types offered by Base Custom Fields without a release, several choices (a JSON array of pick-list codes) and record fields (a Base Records kind, stored as the record's id) included, ([Custom Fields](../../base/custom_fields/README.md), ADR 21). Values live in `companies.custom_fields` (migration `core-company-011-custom-fields`), keyed by the field's stable key.

- **One map, one door.** Custom values travel in the same `CompanyFieldValues` map as contributed fields, under the reserved key `custom` (an object of key to value). The page, `core.company.create` and `core.company.update` all end in `organisation::create_with_fields` and `field_contributions::update`; there is no second write path.
- **Checked in the write.** Both call `CustomFields::validate_locked` on the write transaction with the values the record holds (`validate` on the read connection for a reviewed preview). A key that is not an active field, a bad number or date, text over the tenant's limit or a pick-list code that is not offered is refused on `cf_<key>`. A retired code the record already holds stays valid.
- **Audit.** A change records the keys that changed, before and after, under one nested `custom_fields` key beside `version`, so privacy erasure clears them by that one declared field (see Privacy requests).
- **Page.** The record page shows the active fields as facts that edit in place (`save_custom_field`, through `core.company.update`, with the same draft recovery and stale-version refusal as every fact); the create form shows them under "Custom fields" and posts `cf_<key>`. An archived field disappears from both and its values stay.
- **Several choices** read as their labels (`CustomFields::choice_text`, a retired one marked) and edit in place as a `MultiSelect` inside `InlineChoice` (the ticks save joined by commas, sent as `values`); the create form posts one `cf_<key>[]` value per tick.
- **Record fields** show the record as the shared pill, named once per page with the reader's own access (`Records::resolve`); a record the reader cannot see shows as unavailable, never its name or id. An editor gets a `RecordPicker` (search `custom_reference_search`, events `pick_custom_reference` and `clear_custom_reference` with the field as `key`): a pick saves the field at once at the company's current version, Remove clears it (the create form says Change and saves on submit), and a refusal shows under the picker. The create form keeps the chosen record and posts its id.
- **Agents.** `core.company.create` and `core.company.update` (inside `fields`) take `custom` as a list of `{key, value}` or `{key, values}` pairs: the input dialect has no free-form object, gives each property one type, and each tenant's keys differ. `value` is a string or null (a record field's record id); `values` is a several-choices field's codes (an empty list clears it); a pair with both or neither is refused. `core.company.get` returns `custom` as a list of `{key, label, type, value}` for the active fields, with `target` (the Base Records kind) on a record field; `value` is the stored JSON (an array for several choices, an id for a record, unnamed: use `base.records.resolve`). Find the keys with `base.custom_fields.list`.
- **List.** Each active custom field (the first 50, in the order they were defined) is a column the person adds in the table tab, named `cf_<key>`; the arrangement rides in the address (`cols=…`). A column sorts (`sort=cf_<key>`: a number as a number, a date as a date, a pick-list by its code; several choices and record fields do not sort) and filters through the same field filters as contributed fields (text contains or equals; number and date compare; yes/no and pick-list equal; several choices hold one chosen code, `custom_fields @> jsonb_build_object($key, jsonb_build_array($code))` on the `jsonb_path_ops` index; a record field has no filter). `list_fields.rs` reads `companies.custom_fields ->> $key` with the key as a bound parameter, never in the statement text, and the sort key is bound only in the page statement so the count statement has no unused parameter. An archived field, or a choice field whose pick-list is not mounted, leaves the table tab, the sort and the filters at once; a stale `cols`, `sort` or filter naming it is dropped with a notice.
- **Watchers.** Company offers `admin.company.list` to the `watchers` principal for conditions that read a linked company. The principal holds it as installed; a tenant administrator can deny it in [Automation access](../../base/watchers/README.md#authority). Grid applies field restrictions when it reads these values.
- **Not built.** Required fields (ADR 21).

## Privacy requests

**Companies are personal-data store `core/company.companies`, kind `company`, found only by the request's email or phone and acted on only once the operator confirms them** ([`base/personal_data`](../../base/personal_data/README.md), [ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md), #595). Only a sole proprietorship (legal entity type `sole_proprietorship`) is wholly the person's; any other company belongs to the business and holds at most the person's email or phone.

| Call | Sole proprietorship | Any other company |
| --- | --- | --- |
| Locate | A candidate when its email contains a request email or its phone digits contain a request phone's: id, status, legal form, created date, which identifier matched (email, phone; no values), and whether it is the workspace's own company | Same |
| Export | Every stored value, with custom fields and legal entity type code | Id, name, legal entity type code, and only the email or phone that matches the request |
| Erase | Clears email, phone, tax ID, legal name, registration number, website, `metadata` and custom fields; name `[erased]`, code `erased_<id>` | Clears only the matching email or phone; tax ID, legal name, registration number, website, `metadata` and custom fields stay |

- **Kept on erasure.** Structure, status, revenue, jurisdiction, activities, departments and relationships, so the records that name the company stay whole. A company under a legal hold (its own or the person's) is kept. Values an Extension stores for its contributed company fields are that Extension's.
- **Audit.** Kind `company` declares `email, phone, tax_id, legal_name, registration_number, website, metadata, custom_fields, name, code` (migration `core-company-012-personal-data`); custom values are audited under one nested `custom_fields` key. Erasure clears those fields' earlier values from the confirmed company's history, a business's included, while a business's live identity values stay; amounts, status and Extension fields keep their history.
- **Imports and AI reviews.** When erasing a confirmed Company outside a legal hold, the Company handler also invalidates Bulk Data copies for `core.company.create` ([Bulk Data erasure](../../base/bulk_data/README.md#a-run)) and invokes [AI review erasure](../../base/agent_api/README.md#editable-write-reviews).
- **Grid.** `email`, `phone` and `tax_id` are marked personal, so Authz offers mask mode for them.
- **Walkthrough.** `company-privacy-walkthrough` (`scripts/run-walkthroughs.sh company-privacy`) locates, exports and erases a sole proprietorship and a business holding the person's phone, checks the business keeps its email and identifiers, and leaves an unconfirmed look-alike untouched.

## Contributed field sorting and filters

The Company list sorts contributed text, date and governed choice fields from their headings. Choice order uses stable codes, while cells retain current labels; missing values sort last and Company ID breaks ties. Only declared Company scalar contributions are eligible, not arbitrary linked or aggregate columns.

Add up to ten field filters, combined with AND and the existing search/status filters. Text offers contains (case-insensitive, literal text) and equals; dates offer on, before, on or before, after, and on or after; choices offer equality against a current active code. Retired stored choices remain readable but cannot be selected for a new filter. Date operands must be canonical `YYYY-MM-DD` in years 1–9999. Text operands are limited to 256 Unicode characters. The `field_filters` URL parameter is a JSON array of `{field, operator, value}` conditions, bounded to 16 KiB; `field` is the contribution ID and operators are `contains`, `eq`, `lt`, `lte`, `gt`, `gte` as supported by its type.

Each request resolves current restrictions on both Company and Extension field identities and a fresh Grid catalog. Unavailable fields are omitted from the query with a generic notice, and an unavailable sort returns to name ascending. Invalid drafts remain visible with per-filter feedback and are not executed. Count and row statements each pass Grid's cost admission and run under its two-second statement and 500 ms lock limits. A limited result says the list query hit its bound instead of showing the no-companies message. A disposable walkthrough sorted and filtered contributed fields with 50,062 Companies; larger or more complex queries may be refused by the shared cost and time bounds.

API upgrade: `list` takes `&mut tokio_postgres::Client` to own its read-only transaction and applies its query bounds to all callers. `Params` adds `field_filters` (empty by default); `Page` adds filter feedback, effective sort and the limit-refusal flag. Callers constructing `Params` explicitly must supply the new field or use its default. Contributor storage and field declaration interfaces are unchanged.

Use `list_by_name` for a company list whose search targets the readable display name only. It takes the same parameters and applies the same access checks and query bounds as `list`.

## Provisioning

These commands provision tenant and company data. For the combined customer tenant and owner command, see [Server installation](../../../docs/server-install.md#the-first-owner-of-a-customer-tenant).

```sh
cargo run -p bilibi-web -- tenant-provision --tenant-name "Acme tenant" --company-name "Acme Sdn. Bhd." --company-code acme
cargo run -p bilibi-web -- platform-provision --company-name "Example Operations" --company-code example_operations
```

`provision_tenant` atomically creates a tenant and its primary company. `provision_tenant_in` uses the caller's transaction, which the caller must roll back on a refusal. `provision_platform_operator` resolves or creates the explicitly marked operator tenant and its primary company. A fresh provision records one retained `company.*.provisioned` audit action by the `provision` system principal. PostgreSQL assigns the IDs.

Use `lock_primary_company` when a write must use an active tenant's primary company through commit. Call it before taking any company row locks in the transaction so it follows the same lock order as a primary company transfer. Within one page load `primary_company` is read once per tenant and shared until a write or the load ends ([One page load asks once](../../base/authz/README.md#one-page-load-asks-once)).

## Platform-operator setup and dashboard panels (K17)

`/setup/platform-operator` (`src/web/setup.rs`) is the signed-in counterpart of `platform-provision`. The shell links there as **Operator company not set** while the operator tenant has no primary company. Use `core.company.primary.designate` to choose a writable company in the operator tenant or `core.company.primary.create` to create and assign one in a single transaction. Both require live platform-operator standing and Company update permission. Creating the company also requires Company create permission, and its review shows the generated company code and the initial status. Both operations refuse once the tenant has a primary company, and the setup page sends the reader to that company.

`src/web/dashboard.rs` draws the `dashboard.companies` widget
(`base-dashboard-company-stats`: total and active counts)
and the `dashboard.company` section (`current-company`: name, code, status and
Open company). The current company is the one the session works in
(`Scope::current_company`: the chosen, remembered or first valid desk). An
account with no live desk sees "No company" and is told to ask a tenant
owner for one. No account is shown a guessed company. The Companies widget requires
`admin.company.update`; the Your Company section needs no capability to read; the links
show only to a reader holding `admin.company.list` / `admin.company.view`.

Workplace liveness (`reachable`) checks the operating company before proving desk access on the caller's connection. In a writable transaction, the company row is locked `FOR KEY SHARE` before the desk assignment or All desks account row. Outside a transaction and in a read-only transaction, `bilibi_tenancy::held_row` reads without locking.

## Runtime inspection

Migrate a disposable database, then run

```sh
BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example k1-organisation-walkthrough --locked
```

It prints identities and tenancy proofs for the fixture companies, refused and
accepted creates, the administration search with and without restricted
columns, the reference catalogs, departments on company 1, the archived
refusals, primary assignment, the agent operations and a plan commit with
replay, and both provisioning commands. It creates a tenant and, when none
exists, the platform operator. No unit tests belong here.

## Relationship roles and links (K5)

`migrations/005-relationships.sql` adds the party model's
`company_relationship_roles` and `company_relationships`
(`apps/core/party/CONTRACT.md`). Relationship roles become a
**tenant-local** catalog, and company-to-company links become **directed** links whose target is an
organisation of the tenant or a Person, with scoped foreign keys, an
exactly-one-target check and no cascade. Company therefore depends on
`core/person` (its table must exist first) and on `core/party` for the
wire types; a Person target is proven through Tenancy's `PartyProofs`,
never read from Person's table, and is named through the Principal
Directory.

`relationship_roles`: a role reads from the source company's side
(`name`: what the target is to the source; `inverse_name`: what the source
is to the target) and confers no capability; it is never an Authz role. The
contributed defaults (`vendor`, `customer`, `prospect`, `partner`) are
reconciled **by code** into each tenant: the migration does it for existing
tenants and provisioning for new ones (an audited change per role when Core
Tenant creates the tenant); a read never writes, and the walkthrough fixture
inserts its tenants' defaults itself. An administered role is never overwritten; no default
has a fixed id. Codes are trimmed, lower-cased, 1–64 characters of letters,
digits, `_`, `-` and `.`, unique within the tenant under an advisory lock.
`create` needs `admin.company.create`; `update` (a rename: id and code never
change) and `retire` need `admin.company.update`; `list`/`get` need
`admin.company.list`/`.view`. A retired role refuses new assignments and
keeps every link; `retire` locks the row `FOR UPDATE`, so it waits for an
assignment holding the role `FOR SHARE`.

`relationships`: `source → target: vendor` means the target supplies the
source. `assign` needs `admin.company.update` with reach over the source
(`bilibi_company::authorize_record_target`), locks the source and an organisation
target ascending through `bilibi_company::lock_account_company` (so an archive
on either side serializes with it), proves a person target live and
unretired, locks the role unretired, and refuses a self link, an archived or
missing target and an exact duplicate (same source, target, role and
start); different roles may overlap for one pair and one role may have
separate dated intervals. `update` replaces the inclusive dates, `end` sets
the last day, `unlink` sets `unlinked_at`: every row stays as history and
`list_for_company`/`list_for_person` show it with `history`. Either company
of a link may administer it; a person target confers nothing. Assigning,
updating, ending or unlinking a `customer` or `prospect` link also requires
`admin.company.customer.manage` (or `admin.company.tenant-wide.manage`), and a
`vendor` link requires `admin.company.vendor.manage` (or
`admin.company.tenant-wide.manage`); other relationship roles keep the
ordinary company-update rule, and system principals keep their existing
behaviour.
Each entry carries the link, its direction from the listed party, the other
party's name and the label from that party's side (`name` outgoing,
`inverse_name` incoming). Both lists read one page (`Window`, at most
`MAX_PAGE_SIZE` = 300 links) with the party's total, ordered in SQL by the
other company's name, then label, then id; links to persons, which only
Person names, follow the companies by label and id. Only the persons of the
page are named, so a party with any number of links stays readable.
`read_for_company` reads one link by id from a company's side, for the
page's edit, end and unlink. Refusals are
`Outcome::Refused` field errors; `Stale`, `NotFound` (including an unlinked
link) and `Archived` are `WriteError`s.

`relationship_operations.rs` contributes `core.company.relationship_role.
{list,get,create,update,retire}`, `core.company.relationship.{list,get,
assign,update,end,unlink}` and the `core.company.relationship` guide. Writes
are reviewed safe writes: previews share the owner's checks without locking
or writing, commits write through the plan's audited transaction. Assign
input is flat (`source_organisation_id`, `target_kind`, `target_id`,
`role_id`, optional `effective_from`/`effective_to`); omitted dates are
unbounded. `core.company.relationship.list` answers a page (`page`,
`page_size` up to 100, 25 by default) with the total in `meta.page`, and
takes an optional `search` like the relationships page's (below); a refused
search is a field error on `search`.

```sh
BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example k5-relationships-walkthrough --locked
```

The walkthrough prints the reconciled catalogs of both tenants, refused and
accepted roles, a rename keeping id and code, overlapping and duplicate
assignments, self/archived/cross-tenant/retired-person targets, viewer and
staff refusals, both companies' and the person's pages with inverse labels,
a retirement waiting behind a concurrent assignment, date moves, ending and
unlinking with history, an edit from the target's side, the agent reads and
the reviewed assign/create commits with replay refusal, then bounded audit
counts. It creates persons and companies with `K5`/`k5_`/`wt_` prefixes in
the disposable database only. The screens are described under "Relationship screens (K6)".

`relationship-scale-proof` (`BILIBI_COMPANY_DEMO=disposable`) links one
company to 2,001 persons, more than the Principal Directory names in one
call, and checks that the relationships page, both panels, paging, an edit
past the first page and the agent list still answer, a page at a time.
`relationship-search-proof` (same variable) finds links by the other party's
name on the relationships page and through the agent list: a person linked
last among 2,001, companies by name or code, an incoming link, LIKE
characters taken literally, and the refusal for a company linked to 10,001
people.

## Relationship screens (K6)

`web/relationships.rs` serves the K5 catalog and links through the shared
UI (`core/company.relationship_pages`):

- `/companies/relationship-types` (`admin.company.list`; menu "Relationship
  Roles", `admin.company.relationship-type` under Companies): the
  tenant's roles in a `FlexTable` with code, name, inverse name and status; the toolbar's Status
  filter adds retired roles. "+ Relationship Role" (`admin.company.create`) and the row's edit
  (`admin.company.update`) share one modal; a rename keeps the code, which
  the edit form shows disabled. Retire confirms through the shared dialog
  and acts on the role held when the dialog opened, at that version. The
  page copy says what the model guarantees: a role describes the business
  relationship only and grants no access.
- `/companies/{id}/relationships` (`admin.company.view`): the company's links as the source or the target,
  with the related party (a company with its code, or a person), direction,
  the role's label from this company's side, the inclusive dates and the
  status (`active`, `inactive`, `unlinked`). The History filter's "Current and past" (kept in the address as `history`) brings ended and
  unlinked links back; a retired role stays visible on its links. The
  search box (kept in the address as `search`) keeps the links whose other
  party's name contains the text: a company's name, legal name or code in
  SQL, a person's name through the Principal Directory over the people this
  company links to, matching people in name order. A company linked to more
  people than the directory searches at once (10,000) says so instead of
  answering part of the search. "Add
  Relationship" finds a company or a person of the tenant by name with the
  shared `RecordPicker` (Base Records search under the reader's own
  permissions, so the person kind needs Person's read capability), then an
  unretired role and optional dates. The radio switches the kind and clears
  the choice; no list of every company or person is loaded. Edit changes only the dates, so
  ending a link is setting its last day; Unlink confirms and keeps the row
  as history. Every opening and write asks `bilibi_company::authorize_record_target`
  and `require_writable` again, and enforces the partner-role right for
  `customer`, `prospect` and `vendor` links; role choices and row actions the
  actor lacks the right for are hidden, and a denial, an archived company
  (either side), a stale version and an already unlinked link are flash
  messages, never a fatal error.
- Embed `company.relationships` (slot `record.relationships`, operation
  `panel`, `admin.company.view`): the Relationships card of a record page
  (`ShowLive` section 6), mounted as a panel with path
  `{panel: <element id>, kind: organisation|person, id}`. The company
  detail page mounts it in the [record panel stack](../../../docs/live-pages.md#server-declared-panels-and-background-updates) at
  `#company-relationships` with a Manage link to the
  administration page. The same panel is also registered as
  `company.person-relationships` for record kind `core/person`, which
  Person's detail page discovers and mounts with its own path (`person_id`,
  `kinds: person`), showing the companies that relate to the person with a
  link to each. The card's `FlexTable` targets the panel, so its column and
  zoom events reach the panel's own state.

The pages hold no client-chosen version: edits, unlinks and retirements
carry the version of the row read when the dialog opened, so a concurrent
change is refused as stale rather than overwritten. Rows keep the K5 order
(other company, then label; persons after); none of these tables sorts.
The page and both panels show 25 links at a time under the shared
`Pagination` (25, 50, 100 or 300 rows); the page keeps its page in the
address, a panel in its own state. Edit, End and Unlink read only the link
they act on.

The relationship table and its record panels also offer **Effective From** and **Effective To** as separate columns. Their labels come from the date editor’s shared record fields. The default Effective Period column stays in place.

## Lifecycle and customer account freeze (K2)

Use `CompanyService::{activate_company,reactivate_company,suspend_company,
archive_company}` for explicit business commands, or `transition_company`
with an expected version for a dialog. `apply_lifecycle` shares an existing
`MutationTransaction` for headless/owner composition. The transition table
is `LifecycleOperation`; `lifecycle_operations` returns the offered actions in
activate/reactivate/suspend/archive order. Pending → activate → active;
active → suspend → suspended; suspended → reactivate → active. Archive
accepts pending/active/suspended and is final. Creation still accepts only
pending/active. No generic field edit accepts `status`.

Each command requires `admin.company.update` with reach over the record
(`authorize_record_target`).
An explicit operator identity or admin grant does not bypass tenant scope,
standing checks, field restrictions, or the final archive state. Archive
and suspend refuse the tenant's primary company and the current company.
Archive makes the company read-only and keeps its desks and the sessions working there ([Archived companies](#archived-companies)).
The primary assignment and lifecycle commands both lock the tenant before
the company, so the standing check is atomic with primary transfer. Tenant
locks use `FOR NO KEY UPDATE`, compatible with the `KEY SHARE` needed by a
child insert's tenant foreign key while it already holds the company lock.
Archive follows the [Consent dispatch lock contract](../consent/README.md#eligibility-order).

An optional reason is trimmed, blank becomes absent, and the limit is 500
Unicode characters. A version conflict is `WriteError::Stale`; a disallowed
transition carries its current status in `LifecycleError::InvalidTransition`.
The company row lock covers transition judgment, version increment and the
status write. `tx.mutate` captures the status change and writes a retained
semantic `company.activated/reactivated/suspended/archived` action with
subject, summary, old/new status and reason. `CompanyService::transition_company` opens its transaction with the `company.lifecycle` boundary action. Either audit failure
rolls everything back, even if a caller catches it. The returned company
honors the actor's field restrictions.

`bilibi_company::account_eligibility` supplies the company fact for a business customer account to the User account binder (`bilibi_user::standing`) for portal login, session/bearer validation and reset issue / redeem. Only archived/deleted/missing freezes that customer account; pending and suspended do not. Staff workplaces use desks instead. No role or business relationship confers account eligibility. The binder calls this on every validation and caches no derived account status; impersonation (K14) must do the same. Core remains independent of People.

Account/affiliation/attached-owner writes take the company lock **before**
the child row and retain it until commit. Use `bilibi_company::lock_account_company`
for an account write and `lock_writable_companies` for moves / relationships
whose two companies must both be writable. The latter sorts and deduplicates
IDs before locking; use the same order in either direction. A write that wins
finishes before archive; a write that loses sees `WriteError::Archived`.
`bilibi_company::require_writable(..., false)` alone is a preview, never an
atomic write guard. Existing department writes already hold the company lock.
`bilibi_company::list_tenant_company_ids` includes archived and deleted IDs for
User's historical read model; the caller authorizes the read separately, and
these IDs grant no write/login authority.

For manual runtime inspection (fresh disposable migrated database):

```sh
BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example k2-lifecycle-walkthrough --locked
```

The walkthrough uses an authenticated AI Connect connection and a browser session to activate one pending company each. It checks that each company has one pending-to-active mutation and one retained activation with the trimmed reason. A tenant-wide manager suspends a company at their second desk, while a clerk seated at their first desk cannot preview or commit activation at their second. The walkthrough also checks that a plan can edit one company and suspend another, and refuses incompatible revisions and edits after archive. It also checks that a no-op edit can precede activation. The remaining examples show stale versions, audit rollback, company lock contention and customer account eligibility.

## Company pages (K3)

The list composes shared `FilterToolbar`, `Pagination` and Grid `PageColumns`: Name, Code, Parent, Status, Relationship (when the reader holds `admin.company.view`) and unrestricted Jurisdiction are built-ins. Search matches only readable name/code/legal-name/email/jurisdiction fields. Search, status, `own`, `relationship` ([Own companies and relationship roles in the list](#own-companies-and-relationship-roles-in-the-list)), sort, page and `per_page` live in the URL; the supported sizes are 25/50/100/300. `q` and `size` remain accepted for old links. Column/lens/zoom URL parameters override the account's saved arrangement; resetting forgets it through Grid's `PageViews` service.

Create uses K1 validation (pre-filling `parent_id` when opened from a parent company's **Add subsidiary** action) and records optional business context on the same audited transaction. Detail (`/companies/{id}`) shows the status badge and a **Primary** pill (`dot: false`) in the header alongside Back and the [History](../../base/audit_views/README.md#history-of-a-page) for whoever may edit the company, with the legal entity type as its subtitle rather than the code (no subtitle when it has none), keeps the archive warning banner, parent hierarchy breadcrumb and `RecordFacts` strip above addressable `Tab::patch` tabs (`Overview`, `Structure`, `Access`, `Activity and documents`, and `Administration`), and mounts only the active tab's record panels by their `company.*` slot. **Overview** opens with `company.affiliations` (**Contacts**, where a new contact can be created in place) and holds `Details` (identity, registration and contact facts including `Phone`, searchable `Combobox` choices for legal entity type and jurisdiction, `InlinePicker` for parent company, the shared `TimeZoneField` for time zone, contributed fields, and business activities you can add in place or remove after confirmation), `Custom fields` when active definitions exist, `company.addresses`, and any extra contributed `core/company` record panels. **Structure** holds `Subsidiaries`, `Departments`, and `company.relationships`. **Access** holds `company.desks` (**Desks**). **Activity and documents** holds `company.activities` and `company.documents`. **Administration** holds `Settings` (`/system/settings?company={id}` when the viewer may open company settings), `company.administration.sso` (**Sign-in and provisioning**), and `Status` (when editable) lifecycle transitions (`operations_from`, version-fenced and confirmed in a modal with an optional reason; archive remains final). Record pins use the shell's existing account pin API, with a resolved record label and URL.

**Time zone.** The detail page's Time zone fact is Base Datetime's `localization.timezone` at Company scope. It reads the zone in force as the shared `TimeZoneField` fact (Base UI; no separate Change button or second label): clicking the fact opens the searchable `Combobox` in place with the current zone first and up to 20 zones, searching IANA zones on the server as the person types (events `time_zone_search`, `pick_time_zone`), so the page never carries the whole list. The search is Base Datetime's `timezone_hits`: it matches any part of a zone name, spaces standing for underscores ("new york" finds America/New_York), offers at most 20 zones with their current UTC offset, and lists the zones whose city starts with the text first. Pressing Escape or clicking outside cancels (`keep_time_zone`). The picker calls `core.company.time_zone.set`, the same reviewed operation available through AI Connect. Base Settings checks the target and validates the IANA name when saving the change. System Settings edits the same value. The clear icon (`clear_time_zone`) deletes the company's own value, and the fact then reads "Asia/Kuala_Lumpur (tenant default)" for the tenant's value, or "UTC (system default)" for the built-in one. Top-bar search finds it as the page section "Company time zone", which lands on the Companies list, because a page section cannot target a page whose address carries an id.

Subsidiaries and Departments keep independent `ListColumns` arrangements, including column re-add suggestions and density controls. Subsidiaries show the Name, Status, Legal Entity Type and masked Jurisdiction columns and workspace-aware record links. The list is bounded to the first 300 direct children in ID order; a truncation notice points to the full Companies directory.

Relationship administration also exposes End separately from Edit dates and Unlink, through `CompanyService::end_relationship`. It holds the opened version, retains the start date and records an inclusive end date; ending today does not make the relationship inactive until tomorrow. Invalid dates and stale writes keep the modal draft.

## Department choices

Use `bilibi_company::department_choices(client, scope, company_id, search)` to offer active departments on a form. Pass the returned `(id, name)` pairs and `bilibi_company::DEPARTMENT_PICKER` to `bilibi_ui::RecordPicker::named`. Use `DEPARTMENT_PICKER.picked(record)` to read a choice. When a signed-in person saves, check only a newly chosen department ID against the choices for the record’s company; keep an unchanged stored value without re-checking, and never call this read from a job or automation.

Agents call `core.company.department.choices` with optional `company_id` and `search`. The current desk supplies the default company. Both calls match part of a name regardless of case. An empty search returns all active departments in name order. The ID identifies the department in that company, distinct from its type.

The reader must have a signed-in staff session or AI connection and [desk access](#the-current-company) in that company. Company view permission is unnecessary. The choices list shows which departments are active even where the status field is restricted. The [administration list](#reference-type-and-department-pages-k4) and the Grid table keep their own permissions. The [desk walkthrough](examples/operating-company-walkthrough.rs) checks both calls without company view permission.

## Reference-type and department pages (K4)

The **Legal Entity Types** and **Department Types** pages under Companies manage installation-wide catalogs. Both pages and `core.company.reference_type.list` require platform-operator standing and Company list permission (`admin.company.list`). Each `core.company.reference_type.*` write also checks the permission for its action. The New and Edit dialogs use the same validators as the write. Edits, availability changes and deletion use the current version. To activate or deactivate a type, send the opposite availability as `is_active`. The edit action changes the name and description, plus the category for a department type. Deletion checks before asking for confirmation on the page and is refused while a live company uses the legal entity type or any department uses the department type. A role restricted from a legal entity type's `code` or `is_active` (Grid table `legal_entity_types`) sees the restricted marker on the page and in `core.company.reference_type.list` and reviews; it cannot create a legal entity type, set its availability on create, or change its availability.

To change a new legal entity type or department type more than once in one plan, link each change to the ID from creation and the version from the last change. For example, after creating a type in step 1 and renaming it in step 2, set availability in step 3 with `"id": {"$ref":"1.id"}` and `"version": {"$ref":"2.version"}`. See [plan references](../../base/agent_api/README.md#new-records-and-versions-in-later-steps).

Go to **Structure → Departments → Manage** on a Company record to add a department, change its status, set or clear its head, or remove it. `core.company.department.list` reads the departments and their versions. `core.company.department.available_types` returns the same active types that **Add Department** offers, excluding types already used by the company. When none is available, the dialog says whether none exists yet, none is active, or the company already has each active type, and links to **Department Types** (`?new=1` to add one, or the list to activate one) for a platform operator who may do so. Adding a department requires Company view permission as well as update access to the writable company. Status changes, head changes and removal require the current department version. Archived companies have read-only departments. A role restricted from a department's `type_code` or `status` (Grid table `departments`) sees the restricted marker on the pages, in `core.company.department.list` and in reviews; it cannot change a department's status and adds departments only in the default `active` status.

For Rust callers, `TypeUpdate` now covers descriptive fields. Use `set_legal_entity_type_availability` or `set_department_type_availability` with the current version and the intended `is_active` value. Pass the current version to `delete_legal_entity_type`, `delete_department_type` and `delete_department` as well.

A department's head is an affiliation. Company cannot name one across the
module boundary, so `HeadDirectory` is the seam: the affiliation
owner binds one at boot with `bind_head_directory` (candidates and names,
scoped by the query); `departments::update_head` accepts only an affiliation
the directory offers for that company at the moment of the write, under the
company lock and the row version. Until a directory is bound, the Head column
shows "—", the dialog offers no one and says so, and no head can be stored.
The Grid catalog also exposes `departments` (tenant-scoped through the
company) and the global `legal_entity_types`, with the `legal_entity_type`,
`departments` and `company` links.

## Owner binders walkthrough (K15)

```sh
BILIBI_COMPANY_DEMO=disposable BILIBI_K15_DEMO_ROOT=/tmp/k15-files \
  cargo run -p bilibi-company --example k15-owner-binders --locked
```

On a disposable migrated and seeded database it archives company 4, then
prints the organisation directory (counts, archived flagged and never
selectable, cross-tenant `NotFound`, denied `Forbidden`), a company-scoped
settings write accepted for a live company and refused for the archived one,
the locale bootstrap before and after a Swiss operator address plus its
adoption, company-owned role creation with the blank, archived and
cross-tenant refusals and the visibility rule, and the Media and Artifacts
owners accepting an authorized upload or document and refusing the viewer,
the archived company, the missing person and the other tenant. In the running
app, Administration → System → Settings offers the company picker and
Administration → Security → Access → Roles → Create asks for the owning company.

Company scalar facts share a record-field schema with Grid. Optional columns include Legal Entity Type, Parent Company, Website and the other visible scalar facts. Related columns project readable names; business activities remain on the record and programmatic `metadata` stays API-only.

## Companies in a newly created tenant

`CompanyService::preview_tenant_companies` and `provision_new_tenant_in` compose tenant provisioning with [Core Tenant](../tenant/README.md). Names use ordinary Company validation, short generated codes and the person's field restrictions; duplicate suggestions receive numeric suffixes. The first company becomes primary.

The write requires Tenancy's sealed `CreatedTenant` receipt, bound to the current transaction and original actor. It accepts no arbitrary target tenant id and never changes the caller's scope. Tenant-create capability and live operator standing authorize the complete provisioning action; its contract enforces Base Step-up. Every company and primary assignment is a `Change` on that same transaction. Existing tenant business data remains behind its ordinary scoped facade.

## Postal addresses

Companies and contacts have linked postal addresses, owned by [Core Address](../address/README.md). The `core.address` guide explains saving an office or billing address and attaching it to a company or person. Use `core.address.company.list` or `core.address.person.list` to read those links. Address creation and attachment are reviewed writes; a namecard contact can be created first, then linked to its office address. An affiliation holds a position and work email/phone, not a postal address.

## Duplicate candidates

**Check `CompanyService::duplicates(scope, &DuplicateQuery)` before creating a company.** For example, a new “Acme Sdn. Bhd.” with the website of “ACME Berhad” returns that company at 0.90 with `website` in `matched_facts`. The read requires `admin.company.list`, includes archived companies with their status, excludes soft-deleted companies, and never chooses or merges records. It can exclude one company ID. Results contain only id, name, status, score and matched field names; a supplied criterion on a restricted field is refused before matching.

Migration `core-company-008-match-keys` adds stored generated `name_tokens`, `website_host`, `email_domain`, `phone_digits` and `registration_key`. Names use lower-case alphanumeric words and a GIN index; the other indexes lead with tenant ID and omit empty keys. Website hosts drop the scheme, `www.`, port and path. Registration keys keep only letters and digits, upper case. No PostgreSQL extension is required.

Migration `core-company-016-name-match-key` adds the stored generated `name_key` and its tenant index, so the exact name lookup reads an index instead of folding every company's name on each import row. It is the same fold in SQL and in Rust: letters and digits only, upper case, with Sdn Bhd in its short spelling.

A candidate's score is its best matching fact:

| Fact | Score |
| --- | --- |
| Registration key | 1.00 |
| Website host or non-public email domain | 0.90 |
| Phone digits, at least seven | 0.85 |
| Name after removing configured words | Trigram intersection divided by union |

Name comparison runs in Rust over at most 200 rows preselected by indexed name tokens, the rows sharing the most tokens with the query first. The eight longest distinct query words each read at most 201 of the tenant's companies holding it, in ID order; a word more than 200 companies hold (such as "trading") picks no candidate alone, so the read never sorts every company sharing one common word. When two or more words are that common, or every word is, the companies holding all the common words join the candidates too, the lowest 200 IDs, so a misspelt word beside common ones ("Zenith Trading Services" for an existing "Zenth Trading Services") still finds its company. Matching runs at most ten statements: one per word read, one for the companies holding every common word, and one that scores the candidates. A caller with no statement timeout of its own runs each under 1 second, set and restored on its transaction, so a create under `require_reason` holds the tenant lock for matching for at most 10 seconds in the worst case. The timeout applies only inside a transaction: `CompanyService::duplicates` and `create_matches`, `core.company.duplicates`, the create page and the `core.company.create` preview each run matching in one. A caller of the crate-root `duplicates`, `create_matches` or `preview_create` on an autocommit connection sets its own `statement_timeout` or opens a transaction. Exact-key candidates are selected separately, so the name bound cannot hide a registration match. Results sort by descending score, then ID, at or above the threshold; `limit` is 1–100, default 10. Public email domains such as Gmail never count as an email match.

Create Company shows candidates below the form. **Use existing** opens the record; **Create anyway** submits the current form and shows the matches again while you enter a reason. `NewCompany::create_anyway` carries `CreateAnyway { candidate_ids, reason }` for pages, agent writes and other module callers. The reason is trimmed and must contain 1–500 characters. The create's audit `Change` records the reason and IDs under `create_anyway`; this read-only context does not become a company scalar field.

In `suggest` mode, the override is optional. In `require_reason` mode, Bilibi requires an override when it finds matches. With list access, candidate IDs must come from the current matches. In `require_reason` mode, include every current match. Without list access, enter a reason and leave the candidate IDs empty. If the last match disappears in `require_reason` mode, review the new result and submit without the override. Creates serialize on the tenant before company locks and take an advisory lock on the lower-case trimmed name. A missing reason or changed candidate list returns a `create_anyway` field error.

The create path checks under `admin.company.create`, not `admin.company.list`. `CompanyService::create_matches` returns the scored candidates only to a caller who also holds list; any other caller learns only that likely duplicates exist (`likely`), with no names, IDs or count, and under `require_reason` gives a reason without naming candidates. `core.company.create` previews `duplicate_candidates` (null without list) and `duplicates_likely`. When a reason is required and missing, the interactive dry run sets `duplicate_confirmation_required` so the person can review the matches before adding the reason. The Company write rechecks the duplicate rules inside the save transaction. The browser's **Create company** and **Create anyway** actions call that same reviewed operation through `PageContracts`. `core.company.duplicates` exposes the list-gated read for agents. The `company-create-parity` walkthrough checks that browser and AI Connect duplicate confirmation save the same structured values and history and both refuse a live permission denial.

A queued create preview enforces the override requirement using the matches it just found.

## Company hierarchies

**Use `CompanyService::hierarchy(scope, id)` or `core.company.hierarchy` to read relatives.** Both require `admin.company.view`, use current Company's tenant-wide read visibility, and return id, name, status, level and `parent_id`, so a caller can draw the tree (`None` at the root; outside the list when the limit cut the chain). Ancestors are root first and keep their true depth from the root; when the limit cuts the chain, the nearest ancestors stay with their real levels and `truncated` is set. Descendant levels count the requested company as level 1. The read caps traversal at the tenant's depth limit and the returned relatives at 1,000 nodes, with `truncated` when more exist. The requested company is not repeated in either list. The record page links its parent chain, starting with “… N higher levels” when the limit hid some.

Edit **Parent Company** in place. The clear icon removes the parent, and Escape or clicking outside cancels. The detail picker opens with up to 20 active companies from Base Records and searches under the same permissions. The create form uses the shared `RecordPicker`.

The record page and AI Connect use the reviewed `core.company.company.change_parent` operation. In AI Connect, read the current version with `core.company.get` and use `parent_id: null` to remove the parent. The operation keeps your selected desk. Preview requires Company view permission. The caller needs update access to the company, any chosen parent and the parent it leaves, plus `admin.company.tenant-wide.manage` (or a system principal) whenever the company, its current parent or its new parent is one of the organisation's own companies; creating a company under one of the organisation's own companies likewise requires tenant-wide reach, while creating and moving companies wholly outside the organisation's own group keeps working for the partner rights. Commit takes the tenant lock, then locks the company rows in ID order and rechecks update access, writability and the version. The mutation history records the old and new parent IDs. See [Agent operations](#agent-operations) for changes that need separate plans.

Every ordinary create with a parent and every parent edit shares the tenant lock and the same hierarchy checks. A loop returns `Parent company cannot be one of its own subsidiaries.` The new parent's chain depth plus the moving company's subtree height must fit the limit. The default refusal is `Parent company would make the company tree deeper than 10 levels.` Existing deep trees can remain or become shallower; a move is refused only if it increases depth beyond the limit. The operation returns these field refusals in review and repeats them under the owner lock at commit. On the record page, a refusal closes the picker and clears the search.

A queued create preview checks the caller's reach over the parent and whether the parent can be used before reading references or hierarchy. An archived parent produces a field error. The create transaction repeats the parent check under lock. When reviewing a plan, the hierarchy check includes earlier parent changes and new children in the same plan.

[The company picker walkthrough](examples/company-picker-proof.rs) checks that the page handlers and an authenticated AI Connect connection record the same parent history. It also checks that preview refuses a parent outside the caller's reach and that commit refuses a change when the caller loses access while waiting for the row lock.

The operator can edit these tenant settings under Companies in the shared Settings editor:

| Key | Default | Allowed values |
| --- | --- | --- |
| `company.duplicates.threshold` | 0.80 | 0.50–1.00 |
| `company.duplicates.on_create` | `suggest` | `suggest`, `require_reason` |
| `company.duplicates.ignored_words` | `sdn`, `bhd`, `ltd`, `inc`, `llc`, `gmbh` | Up to 200 words |
| `company.duplicates.public_mail_domains` | Common public mail providers | Up to 200 domains |
| `company.hierarchy.max_depth` | 10 | 2–20 levels |
| `company.identity_image_asset_id` | none | A PNG, JPEG or WebP Media asset uploaded in company settings; shown beside the company in the top bar |

For the fixed code and name of an already authorized linked record, and bounded code lookup across Company and Person, use the [shared party identity facade](../../base/tenancy/README.md#linked-party-identities-and-code-lookup). Company's adapter owns its tenant-scoped SQL and excludes removed companies; contact and legal-identifier reads keep their existing permissions.

## Linked agent steps

`core.company.create` declares its newly created company for same-plan references. Relationship assignment accepts a new source company or target company/person, checks the existing role, dates and reachable records during review, and retains its complete commit checks. See [same-plan record references](../../base/agent_api/README.md#new-records-in-later-steps) for the wire format and owner contract.
