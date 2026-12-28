# ADR 19: Company work access, page scope and background work

**Document Type:** Architecture Decision Record
**Status:** Accepted. Writes, imports, exports, bulk updates and operating-company page reach follow it (see [What is built](#what-is-built)).
**Agents:** codex/gpt-6 (author), grok-build/grok-4.7-high (revision, implementation), claude-code/opus-5.5-high (accepted revision), antigravity/gemini-4-neon-high (bulk export and bulk update amendment; desk-is-access enforcement), claude-code/opus-5.6 (company records amendment), codex (Bulk Data desk declaration)
**Scope:** Assignment to a company's work, the company switcher, page scope and the company captured by background jobs
**Last Updated:** 2026-12-29

The owner agreed this design on 2026-10-31 and directed its revision on 2026-12-05 and 2026-12-08. Amended 2026-11-08: an archived company stays readable to the people with desks there (see [Archived workplaces stay readable](#archived-workplaces-stay-readable)).
Amended 2026-12-11: the owner asked that staff always get a desk, so no staff member is left without one.
Amended 2026-12-26: the owner decided that an active staff account without a desk is a misconfiguration. Administrators see it as an error, with a button that adds the desk.
Amended 2026-12-27: desks belong to users (`user_desks` is keyed by `user_id`), not contacts. Assigning a desk does not create a contact. SSO and SCIM still provision a Person with a new account; that Person is not the desk key.
Amended 2026-12-27 (desk is access): the owner decided that a desk is the access gate for company-scoped work, not a default only. A person works only in the desks they are given, with their role; all desks is an explicit grant (`users.all_desks`, default `false`, no backfill); a different role on one desk stays possible ([ADR 20](./20-company-role-assignments.md)); this applies across screens, links, API and AI; contacts and trading companies stay shared tenant-wide; a single-company tenant sees no change; a complete wall is a separate tenant.
Amended 2026-12-28 (company records): the owner decided that a desk is what a user has by default, and that managing the organisation's companies, customers and vendors each comes from a right somebody assigns. The built-in Sales and Supply chain roles hold the customer and vendor rights. See [Company records](#company-records).

## Desk is the access gate for company-scoped work

A person works only in the operating companies they hold a desk in (or every operating company when granted **All desks**), with their role. The rule applies across screens, direct links, API, background jobs and AI.

- **One gate:** `bilibi_company::authorize_work_target` (and `PartyProofs::work_target` for Base) checks four facts together: the role holds the capability at that company (tenant-wide or via an [ADR 20](./20-company-role-assignments.md) company-bound role), the company is a live operating company of the tenant (never a trading partner), the staff account holds a desk there or an explicit all-desks grant (`users.all_desks = true`), and the browser session or AI connection satisfies that company's SSO policy. The primary company and its hierarchy count as operating companies. A current customer, vendor or prospect outside that hierarchy counts as a trading partner. Company 0 is invalid and is not queried. Another tenant’s company and a soft-deleted company are not found.
- **Batched list and route reach:** `work_companies`, `reaches_work` and `work_keys` (and `PartyProofs::work_organisations`) restrict the candidate operating companies to the person's desks (or all operating companies when `all_desks = true`) and to companies whose sign-in policy the request satisfies, before intersecting with `bilibi_authz::companies_reaching`. Lists and records show only the person's desks.
- **All desks is an explicit grant.** It covers every live (non-archived) operating company, including companies added later; it never opens an already-archived company, and provider-pinned AI connections stay bounded to their single provider company. See [Managing desks](../../../apps/core/user/README.md#desks) for permissions and what happens when the grant is removed.
- **Different role on one desk stays possible:** a [company-bound role](./20-company-role-assignments.md) grants its capabilities for one company, subject to desk access.
- **Impersonation never widens desks:** runtime desk checks intersect the viewed account’s workplaces with the operator’s. The operator can help at a shared desk even if the viewed account works in additional companies.
- **System and setup scopes:** named system principals (`Scope::principal()`, bounded by `authz_system_grants`) and tenant-setup operators (`Scope::setup_operator()`, [ADR 36](./36-operator-runs-tenant-setup-not-business-data.md), bounded by `.setup()` and own companies) have no staff desks and keep their existing operating-company bounds.
- **Contacts and trading companies stay shared tenant-wide:** a write or read whose record belongs to the tenant (a company record, a contact, an affiliation, a tenant-wide import, export or bulk update) needs no desk. A complete wall between businesses is a separate tenant.
- **Single-company tenant sees no change:** every active staff account is seated at the sole operating company when created or accepted, so all-desks off changes nothing in a one-company tenant.
- **Create defaults and filters:** the current desk (`Scope::current_company()`) defaults the company field on a create form and the list filter when reachable; when a record names no company, a write defaults to the current desk or to the sole operating company the person holds a desk and role in, and refuses in words when several apply or none do.
- **An archived operating company stays readable** strictly to people who already hold an explicit desk there (access only narrows; turning on `all_desks` never opens an already-archived company), while every write still holds `require_writable`. The host never invents a Person or desk to open a page.

A queued job captures the target company for company-scoped work. A tenant-wide [Bulk Data type](../../../apps/base/bulk_data/README.md#keeping-the-starters-desk) can declare that its jobs keep the starter's selected desk when present. This lets the owner check company-specific rights, as Company does for administration, while the records stay shared. Other tenant-wide work captures no company. Every attempt re-proves the actor's tenant, role and desk (or all-desks) for the captured company; losing that desk stops the job rather than running it in another company. The job does not need a browser session to satisfy SSO.

Rejected:

- Treating desks as a UI default only while letting tenant-wide roles read and write every company of the tenant through screens, links or AI (superseded 2026-12-27: the owner directed that a desk is the access gate and all desks must be an explicit grant).
- Backfilling `all_desks = true` on existing accounts or tying all-desks to a `grant_all` role capability (an explicit grant must be a deliberate choice, never inherited automatically).
- Keying desks to contacts (superseded 2026-12-27: desks belong to staff user accounts).
- A segregated mode that separates contacts and trading companies inside one tenant: a separate tenant already provides a complete wall, with its own users and data.

### What is built

- **Desk management.** See [Core User](../../../apps/core/user/README.md#desks) for the controls and agent operations.
- **Agent plans.** A plan re-proves the company its input names (`company_id`, which requires a desk or all-desks and role there) or, for a write that acts in the session's desk (`WriteHandler::uses_selected_work_company`), that desk; with neither, tenant-wide operations run on the tenant.
- **Imports, exports and bulk updates.** Tenant-wide record types (contacts, companies, affiliations) run, list and download across the tenant without needing a desk. Company-scoped record types require a desk (or all-desks) and role at the target company for discovery, upload, run reads, history lists, exports and artifact downloads ([Bulk Data](../../../apps/base/bulk_data/README.md#a-run)).
- **Pages and Grid.** Operational pages, dashboard panels, consent, approvals, teams and prepared exports enforce desk reach through `authorize_work_target`, `work_companies`, `reaches_work`, `work_keys` and Grid sources.

Domains that already authorize every company-scoped read and write through `bilibi_company::authorize_work_target`, `work_companies`, `reaches_work` and `work_keys` inherit desk enforcement automatically; any Domain path that checks only `authorize_key`, filters only by `tenant_id`, or runs custom SQL against `user_desks` without `users.all_desks` must adopt `authorize_work_target` / `work_companies` (and `all_desks` in raw SQL).

## Context

The operator runs Bilibi for tenants. Each tenant is a walled-off customer of Bilibi, with its own users, data, customers, suppliers and customer portal. The tenant's own business may be one company or a group of legal entities.

Desks switch between that group's own companies. Customer and supplier records are contacts the group trades with, never switch targets. Accountants serving separate clients will switch tenants when tenant switching is built (issue 147); the desk switcher does not cross those walls.

A staff user account belongs to its tenant. A user's desks are their links to workplaces; there is no separate own company and contacts play no part in desk logic. A new account gets a desk in the company where it is created. One desk gives a plain company label; several give a switcher that remembers the last desk used.

The previous switcher offered the account’s affiliation company, or every live company with `admin.company.tenant-wide.manage`. Creating a supplier record could therefore make it appear as a workplace.

The top bar also shows the chosen company on pages that do not use it. A company directory or administration page can look filtered to that company even though it covers the tenant.

Background work has a third mismatch. Queue captures the account's affiliation company, and Artifacts normally requires that company. Bulk Data therefore refuses imports, exports and bulk updates when the session has chosen another company.

ADR 10 established background operation contracts. This decision replaces its affiliation-only job rule, and the earlier rule that the current company is a session choice whose reach decides work. The account's identity, existing capabilities, audit attribution and tenant boundary remain authoritative.

## Decision

### Give people desks in workplaces

**Contacts you trade with, workplaces you work in.** The top bar shows the selected workplace.

A company's existing record page has a Staff section (`Access` tab) listing staff who may work in it. Someone with desk-management and company-manage authority ([Core User: Desks](../../../apps/core/user/README.md#desks)) can add or remove a user, including assigning themselves a desk. Every change is audited. The user's existing page presents the same relationship as Desks. These entry points and agent actions call one operation contract.

The switcher follows the account’s effective desk access and [omits trading partners](#desk-is-the-access-gate-for-company-scoped-work).

Work assignment does not create company-specific roles or decide whether a membership can use a tenant-wide operation. [Company records](#company-records) have their own reach rule; permission to edit a record does not itself assign the editor to work there.

### Company records

Amended 2026-12-28. **Your desk opens your own company. Customers, vendors and the organisation's other companies each need a right somebody assigns.** `bilibi_company::authorize_record_target` decides who may change a company's own record: its details, status, departments, addresses, contacts, links and attachments. The person needs the operation's permission, and one of:

| Company | What opens it |
| --- | --- |
| The company at the current desk | The desk |
| A customer or prospect | `admin.company.customer.manage` (Edit customers) |
| A vendor | `admin.company.vendor.manage` (Edit vendors) |
| Both a customer and a vendor | Either right |
| Outside the organisation and linked as neither | Either right |
| Any company of the tenant | `admin.company.tenant-wide.manage` |

- **The organisation's own companies never open with the customer or vendor right**, even when someone links one as a customer or vendor. They are the ones [ADR 36](./36-operator-runs-tenant-setup-not-business-data.md) names: the primary company, its hierarchy, and every company where staff have an explicit desk.
- **Roles are named by job.** The built-in **Sales** role (`sales`) edits customers and **Supply chain** (`supply_chain`) edits vendors. Each also holds the company, address and contact permissions the work needs. A Domain adds its own rights with `RoleDefinition::extension(bilibi_company::SALES_ROLE, &[..])`.
- **Staff holds no company permissions.** A desk supplies reach for someone with an assigned permission. Give Sales or Supply chain to people who add and maintain trading partners. Assign deletion separately.
- **A company nobody has linked opens with either right**, so the person who adds one can finish it. Its links from the organisation's own companies decide after that.
- **Only links from the organisation's own companies count for partner reach.** A company counts as a customer, prospect or vendor for `admin.company.customer.manage` and `admin.company.vendor.manage` only when a current link with that role starts at one of the organisation's own companies (the primary company, its hierarchy, or a company with an explicit staff desk).
- **Managing customer, prospect and vendor links requires the matching right.** Assigning, changing dates on, ending or unlinking a `customer` or `prospect` link requires `admin.company.customer.manage` (or `admin.company.tenant-wide.manage`), and a `vendor` link requires `admin.company.vendor.manage` (or `admin.company.tenant-wide.manage`), on top of company update reach. If an edit changes the role, both the old and the new role need the matching right. Other relationship roles follow the ordinary company-update rule, and system principals keep their existing behaviour. Pages hide or disable controls and role choices a person lacks the right for.
- **Changing the organisation's own hierarchy requires `admin.company.tenant-wide.manage`.** Creating a company under one of the organisation's own companies, or changing a company's parent when the company itself, its current parent or its new parent is one of the organisation's own companies, requires tenant-wide reach (or a system principal). Creating and moving companies wholly outside the organisation's own group stays open to the partner rights under `authorize_record_target`.
- **An address belongs to the record of every company that uses it.** Changing one needs reach over each of those companies, because the change shows on all of them. Someone who reaches only one of them unlinks the address there and adds a new one. An address no company uses needs the address permission alone.
- **Setting a company up keeps the narrower rule.** Desks, sign-in, settings (the time zone included) and the primary company use `authorize_target`: the current desk or the tenant-wide permission.
- **A group company without a desk counts as outside until it gets one.** This applies to a company of the group that is not in the primary company's hierarchy and where nobody has an explicit desk; **All desks** does not count. Give it a parent in the hierarchy or a desk, and it is the organisation's own.

Rejected:

- Letting the existing company permissions open every outside company: custom roles and direct grants would silently reach more.
- One right for customers and vendors: sales and purchasing are different jobs, often kept apart.
- Requiring a link first: a person who adds a company would be locked out of it until someone links it.

### Offer only assigned companies

The switcher offers the user's explicit desks, or every live operating company when the user holds an explicit **All desks** grant (`users.all_desks = true`). `admin.company.tenant-wide.manage` never expands that list.

Tenancy re-proves the selected workplace on every authenticated request. See [Core User](../../../apps/core/user/README.md#desks) for the effects of changes to desk access and [Missing desks](../../../apps/core/user/README.md#missing-desks) for repairs. Live events remain bound to the company where they opened.

Cross-tenant companies and customer portal accounts remain outside the staff switcher. Impersonation intersects the viewed person's desks with the operator's desks and keeps the operator's parked choice separate.

### Archived workplaces stay readable

Amended 2026-11-08. An archived company's records, reports and books must stay available for audit and statutory retention, so archiving changes the company's status and nothing else about who may work there:

- Archiving keeps every desk, the provider-sourced roles and the sessions working there.
- The usual work-access proof still allows reads and exports at an archived company.
- Every write into an archived company is refused by its owner's `require_writable` check with a plain "company is archived" refusal (`WriteError::Archived`, a Domain's `CompanyArchived`), never as unauthorized.
- Access only narrows. An archived company takes no new desk on any path (assignment, a new account, provider provisioning), and an existing desk there can still be removed.
- The switcher lists an archived desk with an Archived badge. The default desk prefers an unarchived one.
- Company sign-in policy applies to an archived company as to any other.

The original rule (archiving removed every desk there, revoked its provider-sourced roles and ended sessions working there) made the archived company's records unreadable to everyone but a system principal.

### Declare what a page covers

Every route and menu contribution declares whether it covers one chosen company or the tenant. Base and Core administration and settings pages normally cover the tenant. Domains declare company scope wherever the records belong to the chosen company, such as a Finance book.

The top bar shows the company label or switcher on company-scoped pages. Tenant-wide pages keep the chosen company label and mark the page as applying to all workplaces, with a tooltip explaining that the page covers all companies the person may access. The label does not grant access or bypass the page owner's authorization.

The route declaration determines the shell's presentation; changing a label alone does not filter data. Page owners must use the chosen company in their queries and continue checking their operation capabilities. Official Domains adopt the contract through companion changes. DESIGN.md and the existing Domain authoring guides describe the declaration.

### Keep queued work in its chosen company

Queue captures the sealed request's chosen company separately from the account's tenant and person identity. A later switch in the browser does not move an existing job.

Every attempt re-proves the account and its captured identity, and the captured work company when there is one. Losing that desk refuses the attempt rather than silently running it in another desk. Work captured with no desk runs on the tenant. Transactional revalidation retains the same company proof before effects commit.

Artifacts accepts a company the person may work in, subject to the owning module's existing authorization. Reads and downloads re-prove access as well as the owner's rules. Retention and system-principal work keep their existing authority model.

[Bulk Data](../../../apps/base/bulk_data/README.md#a-run) owns the filing and access rules for import runs, exports and bulk updates.

## Alternatives

- Keeping tenant-wide management as work access would continue to put unassigned customer and supplier records in the switcher.
- Giving every company its own roles would expand this change beyond assignment; existing capabilities already govern actions.
- Showing the switcher on every page would continue to imply that it filters tenant-wide pages.
- Falling back to the affiliation company inside a queued job could execute reviewed work under a different company.
- Backfilling assignments from management grants would preserve the unwanted access.

## Consequences

Assignment changes are audited through MutationBoundary. Schema changes use new migrations; no applied migration is edited and no compatibility path is introduced. As a narrow owner-approved exception to the no-conversion rule, the new migration turns existing development staff company links into first desks so local development workplaces are preserved. It converts no grants. Migration `core-user-053-user-keyed-desks` is the later exception: it rekeys an existing desk from the contact onto each non-deleted staff account linked to that contact, and it does not backfill an account that has none ([Core User: Desks](../../../apps/core/user/README.md#desks)). No other conversion or compatibility path is authorized.

Implementation must preserve a distinct proof for company-record administration and company work. A desk assignment must make ordinary company-scoped work possible with its existing action capability, without accidentally granting administration of that company's record.

Runtime proof covers an administrator without customer or supplier entries, a group company appearing after desk assignment, a staff person’s assigned group companies, removal with provider-role and session revocation, tenant-wide labels, and light, dark and phone layouts. Under Company 002, proof includes switching, exporting, downloading and performing a bulk update.
