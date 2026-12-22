# Tenant

Create a customer's tenant and companies together, search the platform tenant directory, rename a tenant, and suspend or reactivate it.

For example, an operator can create **Acme** with **Acme Trading** as its primary company and **Acme Industrial** and **Acme Auto** as additional companies. The Tenants page and agent doors call the same contract. A failed write creates none of them.

## Operations

Every contract serves every channel through the operation registry.

| Key | Input | Permission |
| --- | --- | --- |
| `core.tenant.tenant.list` | Optional `search`, `page`, `page_size` (at most 100) | Operator standing and `admin.tenancy.tenant.list` |
| `core.tenant.tenant.get` | `tenant_id` | Same list permission |
| `core.tenant.tenant.detail` | `tenant_id` | `tenancy.tenant.view`, own tenant or operator standing |
| `core.tenant.tenant.rename` | `tenant_id`, `name`, `version` | `tenancy.tenant.rename`, own tenant or operator standing |
| `core.tenant.tenant.create` | `name`, `primary_company`; optional `additional_companies`, `parent_id`, `owner_email`, `join_as_staff` | Operator standing and `admin.tenancy.tenant.create`, plus Base Step-up policy |
| `core.tenant.tenant.add_owner` | `tenant_id`, `owner_email` | Same as create, plus its own Base Step-up policy; only for a tenant with no account |
| `core.tenant.tenant.suspend` | `tenant_id`, `reason` (required, at most 500 characters) | Operator standing and `admin.tenancy.tenant.suspend`, plus Base Step-up policy |
| `core.tenant.tenant.reactivate` | `tenant_id`, `reason` (required, at most 500 characters) | Operator standing and `admin.tenancy.tenant.reactivate`, plus Base Step-up policy |

The create review shows normalized tenant input, parent facts, company names, generated company codes, status and the primary assignment. A tenant is always created active; to stop its access, suspend it afterwards with a reason. At most 99 additional companies may be supplied. All names obey their owning module's validation; matching code suggestions receive `_2`, `_3` and so on within 12 characters.

An agent runs the dry-run check, shows the review to its person, waits for explicit approval and commits the unchanged operations. If the commit answers `step_up_required`, retry that same write with the person's current 2FA code as `step_up_code`. The step-up key is the create operation key; its declaration is on the installation floor by default. Normal window and tenant policy rules apply.

### First owner

By default a new tenant has no account, so nobody can sign in to it. The create input's optional `owner_email`, or `core.tenant.tenant.add_owner` later for a tenant that still has no account (`needs_owner` in the list and get output), names its first owner:

- **The caller's own sign-in email** makes that sign-in an owner member of the tenant at once (one identity, one membership per tenant, [ADR 21](../../../docs/architecture/decisions/21-one-sign-in-several-tenant-memberships.md)). The top-bar tenant switcher then lists it, and an AI connection can follow with `core.agent.tenant.switch`. Person, affiliation and a desk in the primary company are created at the first entry: a browser sign-in or switch, or the AI connection's first request there. To seat yourself at once, pass the new `tenant_id` to `core.user.desk.set` with the owner's `user_id` and the primary `company_id`; `core.user.desk.list` shows who has a desk. The commit's `owner.desk` says which company it is in and when it is given.
- **Any other address** gets an owner invitation by email, as the [server command](../../../docs/server-install.md#the-first-owner-of-a-customer-tenant) sends it; an address that already has a sign-in is refused.

The review names the owner by name and email, never as "me". [Core User](../user/README.md#customer-tenant-owner) writes the account, the `tenant_owner` role and the audit row (`user.tenant_owner.self_added` or `.invited`) on the same transaction, so a refused owner creates no tenant. A tenant with any account refuses both; its owner is invited from its setup page.

### Join as staff

`join_as_staff` on `core.tenant.tenant.create` (**Join as staff** in the dialog) adds the operator to the tenant they are creating, while the customer's own person owns it:

- The operator's sign-in gets the built-in Staff role, the role an ordinary invitation gives by default, and a desk in the primary company at their first visit, or from the setup page while it holds the Staff role. The commit's `staff.desk` says so.
- It works with an invited owner or with no owner yet; the setup page's **Invite owner** adds one later. With the operator's own address as `owner_email` it is refused on that field, because they would be the owner. The Add Tenant form refuses its own owner choice with Join as staff on in the same way.
- **Only the transaction that creates the tenant can do it.** [Core User](../user/README.md#customer-tenant-owner) and Authz need Tenancy's `CreatedTenant` receipt, so no operator joins an existing tenant this way; there, an administrator of the tenant invites them.
- The tenant's administrators see the account on Users, and change its role or remove it like any other. `user.operator.joined_as_staff` is recorded in both tenants' audit trails.
- The operator cannot give their own account another role or permission from the setup page or with `tenant_id`; its Tenant Owner does.

### Rename

Read `core.tenant.tenant.detail` with the target `tenant_id` for the current `name_version`, then review and commit `core.tenant.tenant.rename` with that version. The name is trimmed and must be nonempty and at most 255 characters, as at creation. The transaction checks the version, current permission and target again and records the old and new names in the audit trail. Tenant owners and administrators with `tenancy.tenant.rename` can rename their own tenant; an operator with that capability can rename any tenant.

### Suspend and reactivate

`suspend` and `reactivate` are reviewed writes. The review names the tenant, the status it moves to, the reason and what the move does; the commit rechecks everything on its own transaction. A tenant moves only between `active` and `suspended` ([Base Tenancy](../../base/tenancy/README.md#tenant-data-and-provisioning) owns the enum, the one transition function and the CHECK), the platform operator's own tenant cannot be suspended, and every move needs a reason that is kept in the audit trail and, while suspended, on the tenant. Suspending ends every session of the tenant in the same transaction (`Sessions::end_tenant`, audited per session, and every open page of the tenant is told after the commit); nobody can sign in, connect an agent or run a job as that tenant until it is reactivated. Reactivating restores sign-in and agent connections; ended sessions and jobs cancelled meanwhile are not restored. The tenant's data is kept. Both moves declare Base Step-up on the installation floor, like create.

## Browser

### Parent oversight consent

Administration → Tenancy → **Oversight** (`/tenancy/oversight`) shows the child's recorded parent, table levels, withheld/personal fields, expiry, status and latest reads. Editing requires `admin.tenancy.oversight.manage`; reading requires `.view`. Setup 2FA is offered before granting. Reviewed narrowing and **Revoke all access** remain available without enrollment. **Oversight received** (`/tenancy/oversight-received`) requires `tenancy.oversight.view` and shows only consenting direct children, never siblings or an unconsenting child's name.

The shared browser/agent contracts are `core.tenant.oversight.given`, `.received`, `.catalog` and reviewed `.update`. Update accepts `version`, `active`, optional `expires_at` and a bounded `tables` array of `{table, level, withheld, personal}`; levels are `aggregates` or `rows`. Every commit revalidates live catalog fields and consent version. Grant changes use the child's mutation boundary and audit; the sealed read proof grants no child write or record-page access.

Only fully classified sources enter the consent catalog ([Grid's classification contract](../../base/grid/README.md#parent-oversight)). Core Contacts, accounts, affiliations, addresses and companies are unavailable until their owners finish classification and required privacy/store contracts. An existing grant or forged personal opt-in cannot enable them, and masking/withholding unknown fields does not make a source eligible. The editor and report builder state this limitation instead of presenting unknown personal data as safe to share.

Administration → Tenancy → Tenants (`/tenancy/tenants`) keeps the list, sorting, parent picker and Add Tenant dialog. The dialog also collects the primary company, one additional company per line and the **First owner**: No one for now (the default), the signed-in person by name and email, or someone else by email invitation, whose address goes in **Owner email** (an address typed with another choice is refused, not ignored). **Join as staff** adds the signed-in person as [staff](#join-as-staff); it adds nothing for someone who chose themselves as owner, who gets a desk anyway. A row of an active tenant with no account offers **Choose the first owner** (an icon button, to an operator who may create tenants), whose dialog makes the same choice through `core.tenant.tenant.add_owner`. When the person made themselves the owner or joined as staff, the page reloads so the top-bar tenant switcher lists the tenant. While it is open the address carries `new=1`: a dropped live socket's remount keeps it open with what was typed, and a return from 2FA step-up reopens it with the typed values for one more Create, instead of closing it unsaved. The page calls the bounded directory contract through `PageContracts::read` and calls the create contract through `PageContracts::submit`. Its business write events are `save_field`, `create`, `confirm_owner`, `confirm_suspend` and `confirm_reactivate`; `PageWrites` has no pending allowance. A row offers **Suspend** (an active tenant other than the platform operator's own) or **Reactivate** (a suspended one) as an icon button, only to an operator who holds that move's capability. Each opens a confirmation whose Reason is required; Escape and Cancel close it. The **Suspension** column shows when and why a tenant was suspended. The Name is editable in place in the grid through the shared inline editor and rename contract. Tenant owners with view access open their own page instead (Core User's `/tenant`, the **Staff & Desks** menu item); this list is the platform operator's, and its menu item needs the tenant-list capability. Provision-existing actions do not exist.

The default columns are ID, Tenant name, Primary company, Parent tenant, Sub-tenants, Desks and Status. The Desks column counts each tenant's desks, counts only and never names: Core User reads it under the operator proof, so a tenant's records stay private. Primary company is read from the explicit company assignment. Additional companies live on the tenant setup page. For operators with setup access, the pencil opens the tenant page, where the lifecycle buttons and suspension details live. A lifecycle operator without setup access can still change status from the directory.

On a fresh disposable database, `BILIBI_TENANT_DEMO=disposable cargo run -p bilibi-tenant --example tenant-rename-walkthrough` shows operator and own-tenant renames, rejected unauthorized and stale writes, and audit evidence. On another fresh disposable database, `BILIBI_TENANT_DEMO=disposable cargo run -p bilibi-tenant --example tenant-suspension-walkthrough` suspends and reactivates a fixture tenant through the reviewed operations and prints the refusals (blank reason, the operator's own tenant, an unknown tenant, a move the status does not allow), the ended session, the refused sign-in, Queue's two identity checks refusing and then admitting the tenant, and the audit rows.

## Identity and atomic writes

- [Base Tenancy](../../base/tenancy/README.md) owns tenant data and proves the person's live operator standing. Creation preserves today's operator-plus-capability permission; installation ownership is not required.
- Base Tenancy inserts the tenant in the write transaction and returns a sealed `CreatedTenant` receipt. It proves only this transaction's new tenant and original actor.
- [Core Company](../company/README.md) accepts that receipt to insert companies and the primary assignment. No request supplies a tenant to act as, and no scope is retargeted.
- Each owner rechecks authorization on the mutation transaction and returns every affected row as a `Change`. Tenant, companies, primary assignment, audit and plan consumption commit or roll back together.
- The actor remains the person. The committed action records the agent connection, and the shared trace links all mutations to it. Revoking the grant immediately ends further calls, including a previously reviewed plan.

Creating a tenant never moves the caller: they stay in their current tenant, and without a [first owner](#first-owner) or [joining as staff](#join-as-staff) nobody has access to the new tenant's business data. See [first-owner setup](../../../docs/server-install.md#the-first-owner-of-a-customer-tenant) for the server command. No general cross-tenant company operation is exposed. The ChatGPT plugin stays a thin adapter and discovers these contracts through the registry.

## A tenant's setup from the operator console

**The platform operator opens another tenant from Tenants (`/tenancy/tenants/{id}`, the row's Open action) and runs its setup there, without a membership and without switching ([ADR 36](../../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md)).**

The page opens on one platform capability, `admin.tenancy.tenant.setup.manage`.

| Section | What the operator does |
| --- | --- |
| Owner | Sees who holds the tenant's Tenant Owner role; Invite owner when nobody does |
| Members | Lists accounts and open invitations with their email delivery; + Invitation with roles; Send again or Revoke an invitation |
| Roles | Lists the tenant's roles, their access and how many hold each |
| Companies | Edits the name, legal name, registration number and tax ID of the tenant's own companies (primary, its hierarchy, companies with desks) in place; trade organisations are not shown |
| Settings | Edits or restores the settings the tenant's administrators manage |

- Every read and write runs under the tenant-setup scope Tenancy seals per request, through the owners the tenant's own pages use: Core User's `list_users` and the `core.user.invitation.create`, `core.user.invitation.resend` and `core.user.invitation.revoke` contracts, Authz's role list, Core Company's `save_as`, and the `base.settings_editor.tenant.*` contracts. The Invite dialog keeps its place in the address (`invite`), so a dropped socket or a 2FA return draws it again with what was typed.
- Writes land in the tenant's audit trail as the operator ("User #7 of tenant #1"). Step-up asks for the operator's own code.
- The operator's own tenant and a suspended tenant say why they cannot be set up here. The page shows no business records.
- An agent does the same through the owners' contracts with `tenant_id` (guide `core.tenant.setup`): `core.user.invitation.*`, `base.authz_agent.role.*`, `core.company.update` (own facts), `base.settings_editor.tenant.*`. Resend, revoke and company facts on this page call those contracts; inviting still calls Core User's facade, as its own invite page does, because it gives roles by id and the contract names them by code.

## Where to go next

See [operation contracts](../../base/agent_api/README.md), [Base Step-up](../../base/step_up/README.md) and [ADR 01](../../../docs/architecture/decisions/01-agent-first-operations.md).

The tenant setup page groups delegated settings and shows both the effective value and the value that Reset to default would restore. The mail sender default is the actual installation sender name when one is configured. Secret values remain masked. **Switch tenant to add company** is available to members and uses the ordinary tenant-entry and company-creation policies, not operator setup authority. Creating a company does not assign a desk.
