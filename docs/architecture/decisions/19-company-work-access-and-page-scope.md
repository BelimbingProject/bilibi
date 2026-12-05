# ADR 19: Company work access, page scope and background work

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented. A revision is proposed and not yet built (see [Proposed revision](#proposed-revision-company-is-a-field-not-a-session-gate)).
**Agents:** codex/gpt-6 (author), grok-build/grok-4.7-high (revision)
**Scope:** Assignment to a company's work, the company switcher, page scope and the company captured by background jobs
**Last Updated:** 2026-12-05

The owner agreed this design on 2026-10-31. The Platform implements it. Official Domains adopt the route, menu and workplace contracts through companion changes. Amended 2026-11-08: an archived company stays readable to the people with desks there (see [Archived workplaces stay readable](#archived-workplaces-stay-readable)).

## Proposed revision: company is a field, not a session gate

**Status of this revision:** Proposed. The owner directed it on 2026-12-05: let the user do things; company is just a data point about the user. It is not built. The sections below stay the implemented record until this revision is accepted and the code follows it.

This revision replaces the rule that a company-scoped page or a write is gated on the session's current desk. Desks, the switcher, archived workplaces and the company a queued job records stay as written below, except where this revision says otherwise. The host does not create a Person or a desk so that a page can open.

Company is a field on a record. A missing desk or current company never blocks a page.

- Authorization is the tenant plus the role. A desk is not a grant.
- A list shows every company the actor can see. Company is a column and a filter on that list.
- A create form carries an explicit company field. When the session has a current desk, that field defaults to the desk's company.
- A write does not need a current desk. The company is the value on the form or the record.
- The current desk remains a default and a convenience only. The top bar may still show it and switch it.
- Restricting a role to one company is possible later. It is not part of this revision.

A queued job records the company on the work it was given. It does not refuse because the browser later has another desk or none. Re-proving the actor's tenant and role stays.

Rejected for this revision:

- Keeping the session desk as a gate keeps blocking an invited account that has a role and no desk.
- Hiding company-scoped menu items until a desk exists hides pages that can name a company themselves.
- Creating a Person and a desk on invitation, so a gate can pass, invents a workplace the invitation did not assign.

Pages and reads that still refuse or show an empty state when there is no desk are follow-up. This revision does not rewrite their copy. Domains change lists, filters and create forms when they adopt it. Until then they keep their current queries. Per-company roles are not introduced.

## Context

The operator runs Bilibi for tenants. Each tenant is a walled-off customer of Bilibi, with its own users, data, customers, suppliers and customer portal. The tenant's own business may be one company or a group of legal entities.

Desks switch between that group's own companies. Customer and supplier records are contacts the group trades with, never switch targets. Accountants serving separate clients will switch tenants when tenant switching is built (issue 147); the desk switcher does not cross those walls.

A staff user account belongs to its tenant. A person's desks are their links to workplaces; there is no separate own company. A new account gets a desk in the company where it is created. One desk gives a plain company label; several give a switcher that remembers the last desk used.

The previous switcher offered the account’s affiliation company, or every live company with `admin.company.tenant-wide.manage`. Creating a supplier record could therefore make it appear as a workplace.

The top bar also shows the chosen company on pages that do not use it. A company directory or administration page can look filtered to that company even though it covers the tenant.

Background work has a third mismatch. Queue captures the account's affiliation company, and Artifacts normally requires that company. Bulk Data therefore refuses imports, exports and bulk updates when the session has chosen another company.

ADR 09 established the session choice; ADR 10 established background operation contracts. This decision replaces their company-reach and affiliation-only job rules. The account's identity, existing capabilities, audit attribution and tenant boundary remain authoritative.

## Decision

### Give people desks in workplaces

**Contacts you trade with, workplaces you work in.** A company becomes a workplace when people have desks there; the switcher lists your desks only; the top bar always means “I am working in X”.

A company's existing record page has a Company access section listing staff who may work in it. Someone with desk-management and company-manage authority ([Core User: Desks](../../../apps/core/user/README.md#desks)) can add or remove a person, including assigning themselves a desk. Every change is audited. The person's or user's existing page presents the same relationship as Company access. These entry points and agent actions call one operation contract.

All workplace access comes from explicit desks within the same tenant. A customer or supplier without desks remains a trading-contact record and does not appear in anyone's switcher.

Work assignment does not create company-specific roles or decide whether a membership can use a tenant-wide operation. Company-record administration retains its current reach rules; permission to edit a record does not itself assign the editor to work there.

### No desk or contact-link prerequisite for tenant-wide work

The signed-in tenant membership is the actor. A link to a Person record is profile data and is not a prerequisite for an otherwise authorized tenant-wide operation. Require a desk only for operations that need a workplace. For example, creating a Person without a company affiliation works for a membership with no linked Person or desk. The owner still checks the tenant, the membership's capability and any field restrictions. A mixed plan that includes company work still requires its company proof. Do not create a Person or grant a desk to make a tenant-wide operation pass.

### Offer only assigned companies

The switcher offers the person's explicit desks. `admin.company.tenant-wide.manage` no longer expands that list.

Tenancy accepts a chosen company only while the person has a desk there and the company remains live. The proof runs on every authenticated request. Removing a desk assignment revokes that company's provider-sourced roles and ends the person's sessions in the same transaction. The next sign-in selects another valid desk, or no desk. Existing protection against live events acting under a different company remains in force.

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

Every attempt re-proves the account, its captured identity and its access to the captured work company. Losing work access must refuse that attempt rather than silently run it in another desk. Transactional revalidation retains the same company proof before effects commit.

Artifacts accepts a company the person may work in, subject to the owning module's existing authorization. Reads and downloads re-prove access as well as the owner's rules. Retention and system-principal work keep their existing authority model.

Bulk Data files runs and artifacts under the selected company, and its jobs use that company. The affiliation-only switch-back refusal can then be removed. Exports and bulk updates continue through their existing operation contracts and field restrictions.

## Alternatives

- Keeping tenant-wide management as work access would continue to put unassigned customer and supplier records in the switcher.
- Giving every company its own roles would expand this change beyond assignment; existing capabilities already govern actions.
- Showing the switcher on every page would continue to imply that it filters tenant-wide pages.
- Falling back to the affiliation company inside a queued job could execute reviewed work under a different company.
- Backfilling assignments from management grants would preserve the unwanted access. Development databases are disposable, and the project has no production users during this change.

## Consequences

Assignment changes are audited through MutationBoundary. Schema changes use new migrations; no applied migration is edited and no compatibility path is introduced. As a narrow owner-approved exception to the no-conversion rule, the new migration turns existing development staff company links into first desks so local development workplaces are preserved. It converts no grants and authorizes no other conversion or compatibility path.

Implementation must preserve a distinct proof for company-record administration and company work. A desk assignment must make ordinary company-scoped work possible with its existing action capability, without accidentally granting administration of that company's record.

Runtime proof covers an administrator without customer or supplier entries, a group company appearing after desk assignment, a staff person’s assigned group companies, removal with provider-role and session revocation, tenant-wide labels, and light, dark and phone layouts. Under Company 002, proof includes switching, exporting, downloading and performing a bulk update.
