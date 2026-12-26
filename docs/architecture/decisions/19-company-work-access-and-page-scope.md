# ADR 19: Company work access, page scope and background work

**Document Type:** Architecture Decision Record
**Status:** Accepted. Writes, imports, exports, bulk updates and operating-company page reach follow it (see [What is built](#what-is-built)).
**Agents:** codex/gpt-6 (author), grok-build/grok-4.7-high (revision, implementation), claude-code/opus-5.5-high (accepted revision), antigravity/gemini-4-neon-high (bulk export and bulk update amendment)
**Scope:** Assignment to a company's work, the company switcher, page scope and the company captured by background jobs
**Last Updated:** 2026-12-27

The owner agreed this design on 2026-10-31 and directed its revision on 2026-12-05: let the user do things; company is just a data point about the user. On 2026-12-08 the owner decided the one-company default, shared data across a tenant's companies, and a separate tenant for true separation. Amended 2026-11-08: an archived company stays readable to the people with desks there (see [Archived workplaces stay readable](#archived-workplaces-stay-readable)).
Amended 2026-12-11: the owner asked that staff always get a desk, so no staff member is left without one.
Amended 2026-12-26: the owner decided that an active staff account without a desk is a misconfiguration. Administrators see it as an error, with a button that adds the desk.
Amended 2026-12-27: desks belong to users (`user_desks` is keyed by `user_id`), not contacts. Assigning a desk does not create a contact. SSO and SCIM still provision a Person with a new account; that Person is not the desk key.

## Company is a field, not a session gate

Company is a field on a record. A missing desk or current company never blocks a write or a page.

- Authorization is the tenant plus the role. A desk is not a grant.
- A role reaches only the tenant's operating companies: the companies in the primary company's hierarchy, and every other live company of the tenant that is not a current customer, vendor or prospect. A trading partner is refused. Another tenant's company and a soft-deleted company are not found. Company 0 is invalid and is not queried.
- The check is `authorize_work_target`. Lists and routes use `work_companies`, `reaches_work` and `work_keys`, one batch over `companies_holding_any` plus company-bound roles, not one query per company.
- A browser session still satisfies a company that enforces SSO. So does an AI connection, with the company sign-in the person used when they approved it (amended 2026-12-25: an AI connection can do only what its person can do). A company withheld from a connection for that reason is never replaced by another as its default: a write that would default to it is refused, with no fallback to the sole operating company or to the whole tenant. A job, a principal and an impersonator do not.
- A write whose record belongs to no single company (a company record, a contact, a link between them, an import run) needs no desk.
- A write whose record belongs to one company takes the company from the record. When the record names none, it defaults to the session's desk, or to the sole operating company the role reaches. With neither, that owner refuses in its own preview, in words.
- A list shows every operating company the actor can reach. Company is a column and a filter on that list. The filter's empty choice is all of those companies.
- A create form carries an explicit company field. When the session has a current desk and that company is reachable, the field defaults to it.
- The current desk remains a default and a convenience only. The top bar may still show it and switch it. The switcher is still the user's desks, not a grant.
- A tenant with one company uses that company automatically. Nobody sees or chooses a desk there, invited members included.
- A tenant with several companies shares its data among them. Each record is labelled by company (a field, defaulting to the desk) and lists filter by it.
- "This person works only for company X" is the role-assignment company limit ([ADR 20](./20-company-role-assignments.md)), not a desk.
- True separation means a separate tenant: one tenant per sharing boundary. There is no segregated mode inside a tenant.
- An archived operating company stays readable; the write still holds `require_writable`. The host does not create a Person or a desk so that a page can open.

A queued job records the company on the work it was given, or none. It does not refuse because the browser later has another desk or none. Re-proving the actor's tenant and role stays. The job does not need a browser session to satisfy SSO.

Rejected:

- Keeping the session desk as a gate keeps blocking an invited account that has a role and no desk.
- Exempting operations from the gate one by one: each report produced one more exemption, and the next operation along still failed.
- A segregated mode that keeps one tenant's companies apart: a separate tenant already does that, with its own users and data.
- Hiding company-scoped menu items until a desk exists hides pages that can name a company themselves.
- Creating a Person and a desk on invitation, so a gate can pass, invents a workplace the invitation did not assign. Superseded 2026-12-11 and amended 2026-12-27: the owner asked that staff always get a desk, and desks belong to users without creating a contact. The invitation names (or defaults to) the company it seats. When the inviter may not give desks, that is the inviter's own company, or else the primary company.

### What is built

- **Agent plans.** The door asks no write for a desk. A plan re-proves the company its input names (`company_id`, when the person works there) or, for a write that acts in the session's desk (`WriteHandler::uses_selected_work_company`), that desk; with neither, the plan runs on the tenant.
- **Imports.** A run, its dry run and its history need no desk. Runs belong to the tenant; Bulk Data's capabilities say who sees and works them. A run of a company-scoped record type is for the company its upload names, else the desk's, else the sole company the person's role reaches for importing it (a tenant with one company is the simplest case; when the role reaches several, the upload asks), and is worked from any desk by a person with access to that company. Any other run's file is filed under the starter's desk company, or the tenant's primary company, and that filing grants nothing ([Bulk Data](../../../apps/base/bulk_data/README.md#a-run)).
- **Exports and bulk updates.** Exports (`/exports`) and bulk updates (`/updates`) are tenant-scoped and need no desk for tenant-wide record types. A tenant-wide export or bulk update is filed under the starter's desk company or the tenant's primary company (storage only), and runs on the tenant when started without a desk. A company-scoped export targets the `company_id` named in the request, else the starter's desk, else the sole live operating company (archived included, since export is read-only) the caller reaches for exporting that type (when several are reached and none is named, it refuses and asks for `company_id`). Exports stay visible only to their starter across every operating company they reach; Artifacts proves operating-company `admin.export.view` access without requiring a desk ([Bulk Data](../../../apps/base/bulk_data/README.md#an-export)).
- **Files.** An Artifacts owner whose own grants decide access waives the filing company's desk check for those operations (`Owner::requires_desk`).
- **Pages.** Dashboard panels, consent and suppressions, shared workspaces, approvals and prepared exports use `authorize_work_target` (or the batched list check). A route opens for an actor who holds its capability in one operating company and has no desk. A sentence that still has to be written is a `TODO(copy)` comment, not new copy.

Follow-up: a notice when a second company is created that its data is shared with the existing companies. Domains change their lists, filters and create forms when they adopt this record. Per-company roles are not introduced.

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

**Contacts you trade with, workplaces you work in.** A company becomes a workplace when people have desks there; the switcher lists your desks only; the top bar always means “I am working in X”.

A company's existing record page has a Staff section (`Access` tab) listing staff who may work in it. Someone with desk-management and company-manage authority ([Core User: Desks](../../../apps/core/user/README.md#desks)) can add or remove a user, including assigning themselves a desk. Every change is audited. The user's existing page presents the same relationship as Desks. These entry points and agent actions call one operation contract.

The switcher's workplaces come from explicit desks within the same tenant. A customer or supplier without desks remains a trading-contact record and does not appear in anyone's switcher.

Work assignment does not create company-specific roles or decide whether a membership can use a tenant-wide operation. Company-record administration retains its current reach rules; permission to edit a record does not itself assign the editor to work there.

### Offer only assigned companies

The switcher offers the user's explicit desks. `admin.company.tenant-wide.manage` no longer expands that list.

Tenancy accepts a chosen company only while the user has a desk there and the company remains live. The proof runs on every authenticated request. Removing a desk assignment revokes that company's provider-sourced roles and ends the user's sessions in the same transaction. The next sign-in selects another valid desk. A staff member's last desk cannot be removed, and every path that makes a staff account active leaves it with a desk. A staff member without a desk lands on the home page (`/dashboard`) with an error saying so (and an **Add a desk** link when they may manage desks). Existing protection against live events acting under a different company remains in force.

Cross-tenant companies and customer portal accounts remain outside the staff switcher. Impersonation continues to use the viewed person's access and keeps the operator's parked choice separate.

### Archived workplaces stay readable

Amended 2026-11-08. An archived company's records, reports and books must stay available for audit and statutory retention, so archiving changes the company's status and nothing else about who may work there:

- Archiving keeps every desk, the provider-sourced roles and the sessions working there.
- A desk at an archived company is read access: `authorize_work_target` passes, so reads and exports work as before.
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

Bulk Data import runs, bulk updates and tenant-wide exports are the tenant's and need no desk; company-scoped exports target the company named in the request (else the starter's desk, else the sole reachable operating company) and their jobs capture that company; see [What is built](#what-is-built). Exports and bulk updates continue through their existing operation contracts and field restrictions.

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
