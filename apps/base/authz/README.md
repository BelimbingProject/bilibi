# Authorization owner contract

**Use it for:** declaring capabilities, checking them, roles and grants (including roles a group you own, such as a team, gives its members), how far a grant reaches into its records (mine, my team's or all), and masking fields some readers must not see.

**Not for:** role tables, permission flags in code or `is admin` checks of your own.

The field restriction catalog combines owner contributions for the same table. Sources must agree on the table label and audit record types, and field IDs must be unique across the composition. This lets a record owner expose restrictions for an Extension-owned field without Authz depending on that Extension.

Authz owns capability vocabulary, decisions, grants and field withholding.
Party relationship roles are unrelated to authorization roles. Base never queries
Core account/company tables: Tenancy's account verifier supplies live account
eligibility at the authenticated edge and for grant targets.

Register a `VocabularyContribution` through the registry's `VOCABULARY` consumer.
Contribute domains, verbs, capability keys (each with an audience: `CapabilityDefinition::tenant`,
`platform` or `portal`), role definitions/extensions, and named system-principal capability bounds.
`Vocabulary::from_catalog` validates the complete vocabulary. Installed Authz also
validates route, embed, menu and settings capability references during boot.
Duplicate capability/principal keys, conflicting role definitions, malformed keys,
and undeclared domain/verb/grant references refuse installation. Capability entries
carry contributor provenance. Two-part keys (`domain.action`) remain valid; new
owners should use the source's `domain.resource.action` form.

To extend a contributed system role, contribute the same code, canonical name
and grant-all flag, with additional capability keys. Capabilities are unioned
across owners; Authz's built-in definitions retain their canonical metadata
regardless of the extensions' catalog order.

Use `RoleDefinition::extension` to add capability keys while leaving the role's name, description, and grant-all flag to its owner. The extension grants nothing when the module that defines the role is absent.

**Staff** (`staff`, `bilibi_authz::STAFF_ROLE`) covers personal activities, bot chats, documents shared with the person, record links, search, shared reports and the approval inbox. Each owner still checks the record, file grant or decision. A desk selects a workplace. Editing its company record requires a separate permission ([Core Company](../../core/company/README.md#capabilities-and-reach)).

**Job roles** add the permissions for a particular task. Define a role with `RoleDefinition::job` in its owner's vocabulary and extend it from other modules. Reserve `RoleDefinition::staff(&[..])` for self-service or access already limited to the reader. Check the [assignment and upgrade guide](../../../docs/staff-roles.md) for the Platform roles and the operations that call them.

Boot refuses (`Vocabulary::validate_references`) a Staff key that an item under the Administration menu (`bilibi_menu::ADMIN_ROOT`), the page it links, a page below that page's path or a setting's `manage_capability` (which opens `/system/settings` under Administration) asks for, and a Staff key that `tenant_owner` lacks (giving a role needs every permission it grants, so the tenant owner could not give Staff). `cargo run -p bilibi-web --example staff-role` checks the ten Platform keys, lists mounted contributions and proves both refusals. Run it with your Domain mounted. The Invite User form, and the agent invitation when it leaves out both `roles` and `role_ids`, start with Staff when the inviter may give it; the inviter can clear it (an empty list for the agent), and an invitation sent with no role carries none ([Core User](../../core/user/README.md#membership-invitations)).

**Tenant Owner** (`tenant_owner`) administers the roles of its own tenant: it holds `admin.authz.role.*` and `admin.authz.capability.list`. A customer tenant's owner therefore opens Roles, gives any role whose every permission they hold (Staff always, by the boot rule above), makes a custom role or a copy, and finds Staff selected on the Invite User form.

**Tenant Admin** (`tenant_admin`) runs the tenant's people and desks. Each module contributes its permissions with `RoleDefinition::extension("tenant_admin", &[..])`.

- `tenancy.tenant.view` opens the tenant's own details.
- `admin.user.list`, `admin.user.view`, `admin.user.update` and `admin.person.list` open Users, allow [account maintenance](#administering-another-account) and let the administrator find a Person to link.
- `admin.user.desk.manage`, `admin.company.view` and `admin.company.tenant-wide.manage` open the Access panel and manage [desks](../../core/user/README.md#desks) independently of the account edit check. Desk assignment checks the desk permission on the target company. It does not require or grant `admin.company.update`.
- Tenant Admin can edit and publish [workflows](../workflow/README.md#tenant-definitions). It cannot administer roles, change ownership, delete the tenant, change billing or plans, impersonate users, configure SCIM or SSO, or manage credentials and secrets.

The launcher updates built-in roles after a successful build and migration. Server installation and upgrades update them through `bilibi-web seed-production`. Both report the result before the new program serves. For an explicit repair with the installed program, run `bilibi-web authz-reconcile`.

Each update synchronizes built-in roles by code and records the exact added and removed capabilities. Role IDs, assignments, existing grant reach, field restrictions, custom roles and direct grants or denies are preserved. A built-in role whose name or code another role already uses is skipped and reported, so that role gains no permissions and every other built-in role is still updated. An unchanged role produces no new audit entry.

For first-owner bootstrap, Authz reconciles system roles and audits the assignment on a system-attributed transaction for the target tenant. `Grants::grant_first_administrator_in` assigns the grant-all Core Administrator role for the platform operator. `Grants::grant_first_tenant_owner_in` assigns the contributed Tenant Owner role for a customer tenant. `Grants::grant_operator_staff_in` gives the Staff role to an operator who joins the tenant they are creating; it takes Tenancy's `CreatedTenant` receipt, so it never reaches an existing tenant. Ordinary assignments use `assign_role`, which checks the actor and requires step-up.

The schema keeps one role
instance per tenant; a custom role is owned by a company of that tenant
(`roles.company_id`, migration `011-role-company`, K15). Base holds the bare
column and Core Company contributes the scoped foreign key; `create_role`
requires a company and reproves it through Tenancy's `PartyProofs` on the
write's transaction (missing, cross-tenant or archived are field errors), the
lists apply the company-visibility rule with the ids Tenancy's
organisation directory names, and a custom role created before ownership was
bound stays listed as "Unowned". Base never queries Core tables for this.

Tenancy sits below Authz, so Authz declares Tenancy's `admin.tenancy.tenant.*`
keys (`bilibi_tenancy::{LIST, CREATE}`) and binds `OperatorAuthorizer`
into `base/tenancy.authorization` at boot (`base/authz.operator`), the one
`authorize_operator` decision Tenancy's tenant create (and Core Tenant
Administration's list) make. A new module below
Authz that needs a decision extends that seam; it does not import Authz.

Use `authorize_key` (or the compatibility `Capability` enum) for enforcement and
`decide` for a reasoned decision. `authorize_any(client, scope, keys)` is the same
enforcement for a combined page (`Access::AnyOf`): it opens for any one live key and
writes no denial row for the others while one opens it. Unknown keys deny even grant-all holders.

`CapabilityDefinition::platform` requires the persistent `platform_operator` identity and a grant. `CapabilityDefinition::owner` derives access exclusively from live [installation-owner proof](../tenancy/README.md). Grant administration rejects direct allows and role grants for owner-only keys. Named principals cannot hold those keys. A direct deny still takes precedence. `CapabilityDefinition::platform_or_owner` also accepts ordinary operator-tenant grants. Failure to prove standing for an owner-only key yields `denied_owner_standing` after the scope and audience checks. Calls through `authorize_operator` first reject requests outside the operator tenant with `denied_platform_scope`.

**Audiences** ([ADR 16](../../../docs/architecture/decisions/16-customer-accounts-and-portal.md)). A customer account holds only portal capabilities and staff never hold one: `decide`, `decide_proof`, `holds_proof` and the effective sets deny a capability outside the actor's audience (`Actor::kind()`) with reason `denied_audience`, before any direct grant, role grant or grant-all. Grant-all never satisfies a portal capability: a customer needs a direct allow or a role that lists the key. `Grants` administer staff only: it refuses a customer account, a portal key as a direct allow or on a custom role, and assigning a role that lists a portal key. Boot refuses a contributed role that mixes portal and staff keys, a grant-all role with portal keys, and a system principal that declares a portal key. `holders` lists tenant capabilities only; its caller keeps only staff accounts. `effective_capabilities_of` reads another account as staff, since only staff administration screens read another account. A Domain's portal facade asks for its key with `authorize_portal(client, &PortalScope, key)`, which refuses a key that is not a portal capability before deciding it. A customer's portal role is assigned only by the portal's owner: `Grants::assign_portal_role_in` gives a contributed, all-portal, non-grant-all role inside Core Portal's transaction when an invitation is redeemed, and `Grants::set_customer_portal_role_in` lets staff (through Core Portal behind `admin.portal.manage`, audited as the staff member) give or remove a contributed, reconciled, non-grant-all, all-portal role on a customer account while keeping every audience rule intact (`Grants::portal_roles`, `Grants::portal_role` and `Grants::customer_portal_roles` inspect them).
Direct deny wins over direct allow, role grants and grant-all. Permission reads
are fresh, but for [one page load](#one-page-load-asks-once).

An impersonated scope holds only the live intersection of permissions for the viewed account and operator in the same company. Logged decisions, proof-only checks and effective capability lists all apply this rule, so a permission granted to the viewed account or revoked from the operator cannot widen an open impersonated session; a direct deny on either account wins.

**Taking access away is bounded too.** Only a full-access actor removes a role from, or directly denies a capability to, an account that holds full access (`Error::Forbidden` otherwise), so a narrower role administrator cannot lock out the tenant's administrators. Removing a tenant's last tenant-wide full-access assignment held by a live staff account (not deleted, suspended or still invited) is refused (`Error::Refused`); give another administrator full access first. The last tenant-wide Tenant Owner is kept the same way, whoever removes it, the owner included: removing it is refused ("This is the last Tenant Owner in this workspace. Give another person Tenant Owner first.") unless another live staff account holds Tenant Owner directly (not through a team) or full access. A direct deny of `admin.authz.role.update` is kept the same way, because clearing a direct deny needs that key: it is refused ("This is the last account that can change roles and permissions in this tenant. Give another person that permission first.") unless another live staff account holds the key tenant-wide with no deny of its own. Removals and direct rules take the tenant's grant lock, so two at once cannot each leave the other as the one that remains. Proof: `apps/web/examples/role-assignment-bounds.rs`. Reauthenticate/revalidate a retained Scope at every request/event/job
edge; the sealed scope is identity for one unit of work, not a permanent login.
Decisions record reason and principal kind using the caller's connection; decisions
inside an owner transaction follow that transaction's commit/rollback.

**Decision Logs** (`/authz/decision-logs`) names each actor through `base/principal_directory` (one it cannot name keeps "User 7"), links a name to the person's page only when the reader may open it and shows each reason code as a plain sentence (`decision_logs::reason_text`). Search and the Reason sort follow those sentences. A new reason code adds its sentence there.

**Role detail** (`/authz/roles/{id}`) names each principal holding the role the same way: the person's name, linked only when the reader may open their page, or the durable "User 7" when nobody can name the account.

On **Create role**, select the **Company** the role is for and enter a **Label**, such as Sales Manager. The **Code** follows the label, for example `sales_manager`, until you edit it. Use lowercase letters, digits and underscores for the code. Both the label and the code must be unique across companies in the tenant. You can add a description and select permissions before saving. Search filters the permission list and keeps your selections.

The copy icon on a role's page (custom or system, for someone who may create roles) opens Create role at `/authz/roles/create?copy=<id>` with that role's permissions selected and the label empty. Saving is the same create, so the copy is an editable custom role that reconciliation never changes: copy a built-in job role such as Sales into Sales HOD, then adjust it. Like every created role, the copy grants each permission with `all` reach.

- **No copy icon** on a full-access role or a role holding a portal permission (Portal customer): Create role makes neither.
- **What is selected:** only the permissions the picker offers you, which are the ones you hold with `all` reach. The rest of the source role is left out, so everything selected is visible and can be unticked.
- **Who may copy:** `admin.authz.role.create` to open the page and `admin.authz.role.view` to read the source role.

The role and selected permissions are saved in one audited transaction. Initial permissions are granted with `all` reach and use the same authorization and reach checks as a role grant. Creating a role with permissions requires one role-capability step-up check. The create transaction rechecks authorization and grant bounds. The page and AI Connect both call `base.authz_agent.role.create`.

A custom role's page reads first and edits in place for someone who may change roles (`admin.authz.role.update`). Click the **Label** or **Description** to change it; the code stays as created, because tenant policy settings name roles by code. Each capability chip, and each option of the permission picker, names the permission as Automation access and Data Mutations do (`Vocabulary::capability_name`), with its key beneath. **Change permissions**, under the capability chips, opens the same permission picker as Create role. Saving is one audited transaction with one `base.authz.role_capability.set` step-up check: it applies only your own ticks and unticks to the role as it is stored then. Added permissions reach all records, kept ones keep their reach, and a permission the picker does not offer you, or that someone else changed meanwhile, stays as it is. Proof: `apps/base/authz_agent/examples/role-permissions-walkthrough.rs`. Someone who may delete roles (`admin.authz.role.delete`) sees **Delete role** while nobody holds the role (no user, invited user, team or sign-in provider) and no shared list view, shared report or report subscription names it (the server refuses with what to stop first); a confirmation deletes it with its permissions and the field restrictions that name it. No step-up is asked, because nobody loses access. System roles stay read-only. The page calls `base.authz_agent.role.update` and `.delete`, the same contracts as AI Connect.

`base/authz.grants` exposes audited custom-role creation, role assignments, custom-role capability
changes, direct overrides, and system grants. It checks the administrator and
live principal through the owner verifier; a role assignment alone also accepts a tenant's identity-less `invited` staff account so Core User can preassign access before membership acceptance. System roles are immutable through
interactive role-grant writes; only the built-in role update above changes them.
Capture failure or cancellation prevents commit. No browser-provided actor ID is
accepted as attribution. Callers cannot pass a SystemScope to grant administration.

Administration → Security → Access → **Automation access** (`/authz/automation`) is the tenant-facing page for installed system-principal grants, including the `scheduler` and `domain-events` groups. The generic declared-principal door is `base.authz_agent.system_principal.list` / `.set` (input and concurrency contract in `base/authz_agent/README.md`). The schedule/event browser controls and agent key both call `base.authz_agent.automation_consent.set`, which reaches `Grants::set_system_in`; the existing grant bounds, 2FA policy and audit record remain the owner contract.

A named system principal holds what its installed declaration lists, in every live tenant, until a saved deny ([ADR 47](../../../docs/architecture/decisions/47-an-installed-module-works.md): installing a module is the approval). `SystemScope::rehydrate` is a trusted worker, maintenance or verified-webhook ([inbound webhooks](../integration/README.md#inbound-webhooks)) edge, never a browser constructor. `SystemAuthentication::for_system(client, &SystemScope)` (SP1) seals a declared principal into a Tenancy `Scope` (`Authentication::for_principal`), so owner facades that take `&Scope` serve a worker: `decide`, `decide_proof`, `authorize_key`, `authorize_any`, `effective_capabilities` and `explicitly_granted` on that scope apply the named-principal rule (live tenant, declaration, platform gate, saved `authz_system_grants` rule, deny wins), log `system` with the principal, and never consult roles or grant-all. `effective_system` lists what a principal holds. `Grants` refuse a principal scope as the administrator. Tenancy's `Authorization::authorize_scope` is bound here (`authorize_proof`) for modules below Authz. Anonymous system identities always deny, as do keys the principal does not declare. Removed declarations make old rules inert. Named identities hold no user roles, gain no grant-all bypass, and obey platform gates. Decisions stay tenant-scoped; company ownership of custom roles (K15) and the account binder (K9) use Tenancy owner proofs. An owner adapter that holds only Tenancy's sealed proof connection (`OrganisationDirectory`, Media `SubjectOwner`, Artifacts `Owner`) decides through `decide_proof` / `authorize_proof`: the same rules and decision log as `decide`, on that connection. `holds_proof` reads the same decision without logging it, for display and for reach checks that run on every page or authentication (the company switcher's listing and a chosen current company's reach); an operation still decides with `decide_proof`. Queue execution must rehydrate at execution, rather than retaining a Scope captured when enqueued.

`Grants::set_system_for_companies` and `set_system_for_companies_in` also store a sorted, de-duplicated list of live unarchived companies of the actor's tenant on an `allow` row (`authz_system_grants.company_ids`, migration `base-authz-018-system-grant-companies`); `set_system` and `set_system_in` leave an existing allow's list alone, and deny or clear clears it (refusing a non-empty list). `system_grant_names_company` and `system_grant_companies` read that list for owners such as Core Documents that accept a named filing company from a system principal without inferring one from a desk; capability decisions themselves remain tenant-wide. A principal with no saved allow names no company, so filing a document under one is setup a person does.

**Default and deny** (ADR 47). With no `authz_system_grants` row a declared key is held (decision reason `system_principal_default`); a platform key only in the operator tenant. `Grants::set_system(.., Some(false))` denies it, `Some(true)` saves an explicit allow (needed only to name filing companies), and `None` removes the row, so the key is held again; removing a deny therefore needs what an allow needs (grant authority and the key without a company bound) on top of revoke authority. Migration `base-authz-019-withdrawals-stay-denied` saves as a deny each grant an administrator had withdrawn before the default turned on, read from the audit trail.

**Optional capabilities** (#428) let a principal hold a key of a module its owner calls only while that module is mounted, such as a connector behind a port: the connector depends on the core module, so the core module's declaration cannot name the connector's key. The module that declares the principal contributes `OptionalCapabilities { principal, module, capabilities }` to `OPTIONAL_CAPABILITIES` (one entry per principal and module). While `module` is installed, the keys join the principal's declared bounds, so Automation access, `Grants::set_system` and every decision treat them like declared keys. While it is absent, the entry grants nothing and its keys are not checked. Boot refuses an entry from a module that does not declare the principal, a `module` that is the declaring module or one of its dependencies (declare those keys on the principal), and, with the module installed, a key that module does not contribute, or a key that is not a tenant capability. The keys never enter a role. Do not have the connector accept the core module's capability instead. Executable proof: `cargo run -p bilibi-web --example optional-capabilities -- --catalogs`.

**Offered capabilities** (ADR 31) let the owner of a capability add it to another module's principal, so a Base principal can act on a Domain's records without Base naming the Domain: Base Watchers' `watchers` reads and routes a Domain's cases because that Domain offers it the keys. The owner contributes `OfferedCapabilities { principal, capabilities }` to `OFFERED_CAPABILITIES` (one entry per principal and module). The keys join the principal's bounds and are held like declared ones until a tenant denies one on Automation access; they never enter a role. Boot refuses a key the contributor does not own, a platform or portal key, a principal its own module declares or one of a module it does not depend on, a key already in the bounds, and a second entry for one principal and module.

`holders(client, tenant, key, limit)` lists the accounts of a tenant that hold a tenant capability (direct allow, grant-all or role grant, no direct deny), in id order, for an owner that must tell them about work only they may do (Media's quarantine notices). It logs nothing; prove each account live before writing to it.

`/authz/field-restrictions` (Administration › Security › Access › Field Restrictions,
`src/restrictions_web.rs`) is the operator's
screen for `base/authz.field_restrictions`: one row per restricted field, a
dialog that asks for the roles, then the tables, then the fields as chips and
commits the fields picked together as one transaction, a smaller dialog per row
to change its roles or remove it, and the shared confirmation before removal.
The route and every live event require `admin.authz.field.manage`; the service
re-checks it inside each write, so a grant revoked while the page is open is
refused and the host clears the page. Rows whose table the installed catalog no
longer offers (a restriction on a table its module stopped contributing) stay
listed by id, can be removed and cannot be re-restricted. The page and AI Connect share the reviewed field-restriction operations described in [Authz Agent](../authz_agent/README.md#field-restrictions-and-2fa-policy).

**Mask mode (ADR 05).** A restricted field has one mode for all its roles (migration `base-authz-013-field-masks`): `withhold`, as above, or `mask`, offered on the screen only for fields the catalog marks personal (`CatalogField::personal`). A role that withholds wins over one that masks. `restrictions_for` and `fields::restricted` still return masked fields too, so a caller that only removes restricted fields never shows a masked value in full. A caller that shows partial values asks `fields::masks_for(table)` (or `fields::masked`, `fields::masked_by_record_type`) for each masked field's kind and uses `fields::partial(kind, value)` or `fields::apply_masks`. Writes and searches refuse a masked field like a withheld one. Revealing a full value is `base/privacy`'s (`apps/base/privacy/README.md`).

`fields::restriction_modes(client, scope)` reads effective `mask` and `withhold` modes grouped by table and field on the supplied connection. Use it when a caller needs to detect a mode change across several tables.

`restrictions_for` and `fields::restricted` read restrictions for any table ID;
any held restricting role masks, even alongside an admin. For an impersonated scope the restrictions of the operator's roles apply as well as the viewed account's, so the session never reads or writes a field the operator could not. `fields::mask` removes
restricted fields before JSON serialization, including arrays, audit old/new
objects and headless projections. `fields::refuse_attempts` refuses any submitted
restricted key regardless of its value. Owner-typed read models must also clear
those values before rendering (Companies already does). A named system
principal holds no roles, so it fails closed: every restriction in its tenant
applies to it, and it never sees or writes a role-restricted field. P8 owns the
protected-field catalog contract and restriction administration; Grid supplies
that catalog as data, with no Authz→Grid dependency.

**Tenant fields.** A tenant's custom fields are data, so they cannot be in the deployment snapshot. `base/custom_fields` binds the one `field_catalog::TenantFields` hook, and `field_catalog::tenant_catalog(client, scope)` (what the Field Restrictions screen and `put_many` check against) adds the tenant's active `cf_<key>` fields to their tables. They are withheld only: none is personal, so mask mode is refused. An archived field's restriction stays listed and can be removed.

A `CatalogField` may declare alternate restriction identities for the same record value. Each alias names its target table, field and that table's audit record types. A restriction on either identity withholds both names, including a protected target field that cannot itself receive a new restriction. Use `restrictions_for` for one table, or use `fields::for_table` to resolve aliases from restrictions already loaded with `fields::restricted` or `fields::restricted_read`. For audit views, `withheld_by_record_type` resolves the same aliases by audit record type.

## One page load asks once

**While a page opens, each access question goes to the database once. A permission removed meanwhile counts from the next click or load; a save always asks again.**

| Work | Access answers |
| --- | --- |
| Opening a page, or a live page mounting, moving to another address or refreshing itself | Asked once, kept until that load ends |
| What a live page draws around an action: the read that finds the field's version, then the page, its panels and the shell | Asked once per drawing. Each drawing ends before the action starts or begins after it ends |
| A live action or upload itself, a posted form, a download, an agent call, a webhook, a job, a command | Asked every time |
| Any write, also one inside a page load: from its start until it ends | Asked every time, in its transaction |

- **What tells two answers apart** is everything they depend on: the tenant, account, person, desk, session, impersonator, agent connection and its permission, system principal, and then the capability, company or record asked about. Two people, or one person at two desks, never share an answer.
- **A write forgets them.** What the same load asks after a write is asked again.
- **The first question about an account reads everything granted to it**, and the load decides its other keys from that ([src/account.rs](src/account.rs)). Outside a load a decision reads its own key only. Both give the same answer; keep them equal when you change what a grant means.
- **A page that draws itself after handling its event** runs that drawing in `bilibi_database::page_load::redraw`, as the company page does ([events.rs](../../core/company/src/web/events.rs)). The host does the same for the panels and the shell. Never wrap the event: its checks must ask the database.
- **Errors are not kept.** A refusal is an answer and is kept.
- **The decision log** gets one row per identical decision within one page load or drawing, allowed or denied. Every check that acts (a live action, a posted form, a save's transaction, an agent call, a job) writes its row each time, as does every other logged check outside a load.
- **To keep an answer of your own**, declare a `bilibi_tenancy::AccessQuestion` that names all it depends on and ask through `Scope::remembered`. It is for access answers only, not for names, lists or totals. Settings keeps saved values by the same rule ([Settings](../settings/README.md)). Never keep one in a field, a static or a page's state: it would outlast the load.
- **Read with `Db::get_mut_to_read`, not `get_mut`**, when a page needs one snapshot: `get_mut` counts as a write, so the load forgets its answers.

The web host marks a load with `bilibi_database::page_load::during`; [`page_load.rs`](../database/src/page_load.rs) holds when an answer may be used again. Proof: `apps/web/examples/page-load-answers.rs`, and `apps/web/examples/live-save-answers-walkthrough.rs` for a live save.

## What a page shows

**To decide whether a page, panel or search hit appears for a reader, prove the reader once with `ProvenViewer` and ask it. It is display only: the route, panel or operation authorizes again when used.**

| You need | Use |
| --- | --- |
| Any page or panel, by its `Access` | `ProvenViewer::prove(client, scope)`, then `viewer.admits(access)` |
| The same, without operator and owner reads nothing asks for | `ProvenViewer::prove_for(client, scope, accesses)`; judge only those accesses with it |
| The panels other modules contribute to your record page | `record_panels(kind, prefix)` in your service factory, then `admitted_panels(client, scope, &panels)` on each load and `panel.spec(path)` for the host |

- A refusal hides the item. Any other error, such as a session that has ended, is returned.
- Nothing is written to the decision log.
- `record_panels` returns the panels registered for exactly `kind`, never those registered for every kind (`*`).

Proof: `apps/web/examples/page-load-answers.rs` compares every capability, the operator and the owner with their own checks for each account.

## Company and engagement assignments

Give a role for one company and, when needed, a limited period on the account's Roles & Permissions card. The same role can have separate assignments in several companies. Each assignment keeps its purpose and inclusive start/end dates. Dates are days where the assignment's company works, or its tenant for a tenant-wide one ([Company days](../datetime/README.md#company-days)); access ends after the end date, without a scheduled job. Future and expired assignments remain visible for inspection and removal.

The page calls `base.authz_agent.principal_role.set`, just as an agent does. Assignment company scope is nested separately from the acting account's workplace, so giving a role never switches the grantor's company. Its optional `assignment` object contains `company_id`, `valid_from`, `valid_until` and `purpose`. Omit the company for tenant-wide capability grants, still subject to ordinary company reach. Omit the start date to make access effective now. Omit the end date for no expiry; this is the page default, including for an engagement role. Dates are opt-in limits. A new assignment at the same company replaces that assignment's bounds atomically. Removing it names that same company; an omitted company removes only the unscoped assignment. Provider-managed memberships remain separate.

**A company grant never adds a desk.** Company A’s grant applies only in A, even for someone with desks in A and B. Operational owners prove the target company under [ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md). `decide` and effective capability reads use the current company for ordinary requests. See [Web route admission](../../web/README.md#desk-context) for navigation. `decide_in_company` uses an owner's explicit target and still counts a company-bound role only for a company-scoped key, so that assignment does not open a tenant-wide list or an agent operation. `authorize_company_proof` uses the same target and also counts a role bound to that company for every key the role lists; Core Company's `authorize_work_target` pairs that proof with operating-company standing, desk access and SSO policy. `companies_holding_any` and `holds_any_in_companies` check whether the actor currently holds at least one of a set of capabilities across candidate companies in one unlogged SQL query (applying the same live-tenant, audience, direct-deny, company-scope, `grant_all` and impersonator-intersection rules). `companies_reaching`, `keys_reaching` and `reaches_any_in_companies` are the same checks in the same statement plus the company-bound roles that those ignore for a tenant-scoped key. Callers still prove operating-company standing and desk access through Core Company (`work_companies`, `reaches_work`, `work_keys`). Unknown keys, audience checks and direct-deny precedence retain their rules. Direct grants remain tenant-wide and must be reviewed separately. `effective_capabilities_in_company_many(client, scope, users, company)` is `effective_capabilities_in_company` for a list of accounts, in order, reading all their grants in one statement; `authorize_company_proofs(client, scopes, company, key)` is `authorize_company_proof` for a list of scopes, with one decision-log row per account.

A capability owner opts into company assignments with `CapabilityDefinition::company(key)` only after every data path proves its target company. Tenant-only, platform and portal keys cannot appear on a company-scoped role; scoped grant-all is refused. This default prevents a company grant from opening an existing tenant-wide list. Adding a tenant-only key to an already scoped custom role is refused. A caller who holds a capability only in one company cannot turn it into a tenant-wide direct grant, unscoped role assignment, provider role policy or named-principal grant.

A role owner can require a company and a nonblank purpose by contributing `EngagementRole { role: "role_code" }` to `ENGAGEMENT_ROLES`. The contributor must also define or extend that role, and every granted key must support company scope. Reconciliation saves the requirement on the role. All grant doors refuse an incomplete assignment, and live membership excludes incomplete grants or automatic provider memberships for such a role. An appointment reference is evidence supplied by the grantor; this policy does not establish legal appointment or independence.

The shared `authz_roles_for(tenant, user, company)` SQL function is the target-aware role read; a NULL company includes unscoped roles only. `effective_principal_roles` is an administrative view of all currently dated memberships and includes their `company_id`; do not use it alone as proof of target-company authority. Authz decisions, effective sets, agent discovery and named-role eligibility use the shared function. Tenant-wide report shares and subscriptions accept only unscoped memberships. Existing field restrictions remain conservative: any currently held restricting role withholds its fields across the tenant, including alongside another grant. A company assignment never relaxes a field mask.

Revocation and date changes are audited in the same mutation transaction as the grant. Every subsequent authorization re-reads current membership; retained scopes are identities, not saved permissions. Grant dates are judged at the time of each statement, including inside a transaction that began before expiry. Data already delivered or exported cannot be recalled. Record owners must still reauthorize retained artifacts and queued work, and recheck writes inside their transaction.

Run the native proof on an empty disposable migrated database after production seeds in Dev mode:

```sh
BILIBI_ASSIGNMENT_PROOF=disposable cargo run -p bilibi-web --example role-assignment-bounds
```

It uses real grants, desks and Company authorization for two people with desks in two companies. It proves different company grants, exact-company revocation, future and expired dates, direct denies, incomplete engagement refusals, scoped grant-all and tenant-only-key refusals, another tenant, preserved unscoped behavior and audit capture. Finance supplies the source, report, retained-download and authenticated MCP proofs for its roles.

## Tenant setup from the operator console

**A capability marked `.setup()` is one the platform operator may use on any tenant from the operator console; every other capability is the tenant's business data and stays closed to it ([ADR 36](../../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md)).**

- Mark it in the owner's own `VocabularyContribution`: `C::tenant(INVITE).setup()`. Boot refuses the mark on a platform, portal, company-scoped or record-reach capability.
- One platform capability opens all of it: `admin.tenancy.tenant.setup.manage` (`bilibi_tenancy::SETUP`), held in the operator tenant.
- For a tenant-setup scope (`Scope::setup_operator`, [Tenancy](../tenancy/README.md#tenant-setup-from-the-operator-console)), `decide` admits a marked capability while the operator holds the setup capability (reason `operator_setup`), decided on the operator's own grants so a direct deny there wins, and denies everything else with `denied_tenant_business_data` before any grant is read. `effective_capabilities` returns the same set.
- Grants lets the operator give any of the tenant's roles and change any account's roles there: deciding who administers the tenant is setup, and the operator holds no grant in it to compare. A role's own rules (staff capabilities only, company scope, the last full-access or Tenant Owner holder) still apply, and the operator's own account is never a grant target there. Neither is another role or direct permission for the membership the operator's own sign-in holds in that tenant, unless it already owns it: that is its Tenant Owner's decision.
- A tenant-setup scope holds no role in the tenant, so it takes the principal branch of every field-restriction read: a field the tenant restricts from any role stays withheld from the operator, for reads and writes.
- An owner whose records are partly setup bounds the scope itself: Core Company admits only the tenant's own companies ([Core Company](../../core/company/README.md#tenant-setup-from-the-operator-console)).
- Mark only what configures who works in the tenant and how it is set up; never a capability that reads or changes business records.

## Ordinary jobs

A job is ordinary for account maintenance only when its definition and **every** extension explicitly agree. Leave Finance, Payroll, HR, People manager, administration and roles that grant access, handle pay, bank or personal identity data, publish or export in bulk unmarked.

1. Review the permissions of the job in your `VOCABULARY` contribution. Add an `ORDINARY_JOBS` contribution with the same module and contribution ID. List only the ordinary role codes that this entry defines or extends.
2. Repeat for each contribution that adds permissions to the job. Recheck the classification whenever you change those permissions.
3. Run `cargo run -p bilibi-web --example staff-role` with the deployment's modules mounted. Check the resulting list against [Staff and job roles](../../../docs/staff-roles.md).

```rust
inventory::submit! { Contribution::new(bilibi_authz::ORDINARY_JOBS, "core/company", provenance!(),
    &bilibi_authz::OrdinaryJobs(&[SALES_ROLE, SUPPLY_CHAIN_ROLE]),
) }
```

Boot rejects an unmatched declaration or an unknown or repeated code in that contribution. An extension of an absent role stays inert. Full access and roles with non-tenant permissions never qualify. The marker grants no permissions and needs no database change.

## Administering another account

`holds_owner_authority(client, scope, target)` protects account names, Person links and password recovery. Tenant Admin and User Editor hold `admin.user.update`. They may maintain accounts whose active roles are all Staff or ordinary system jobs, including jobs held through groups or sign-in providers. A Person lookup still needs its own permission.

A protected role, a custom copy, a direct allow or an unexpected stored job permission keeps the existing comparison for the whole account. The actor must hold every effective permission outside the tenant's Staff baseline with full reach in the same companies. A full-access target also requires a full-access actor. Core User returns `AccountError::Outranked` when the actor falls short.

`holds_everything_of(client, scope, target)` checks every permission, including Staff and ordinary jobs, tenant-wide, in the actor's current company and in each company where the target has a company role. Use this stricter check for removal, impersonation and any operation that would give control of another sign-in. Named system principals compare their own grants and never cover a full-access account. Neither comparison logs a decision.

Role assignment still uses `Grants::validate_assignment`. Core Administrator can give staff roles. Tenant Admin and User Editor have no role administration permission. The [tenant admin walkthrough](../../web/examples/tenant-admin-role-walkthrough.rs) exercises both comparisons and the verified recovery mailbox.

## Step-up on grant changes

Authz is a Base Step-up consumer (`src/step_up.rs`, `apps/base/step_up/README.md`). These operations are declared on by default, and each tenant may change them:

| Operation | `Grants` method |
|---|---|
| `base.authz.principal_role.set` | `assign_role`, give or remove |
| `base.authz.grant_all_role.assign` | `assign_role` giving a full-access role such as `core_admin`, in addition to the above |
| `base.authz.principal_capability.set` | `set_direct` |
| `base.authz.role_capability.set` | `set_role_capability` |
| `base.authz.system_principal.set` | `set_system` |

- Each method calls `StepUp::require` after its capability check and before the write. The target names the user, role or capability.
- For the full-access role, the doc suggests "ask every time".
- `/authz/step-up` (Administration › Security › Access › Step-up 2FA, `src/step_up_web.rs`) is the policy page for every discovered operation. It needs `admin.authz.step-up.manage` (contributed to `tenant_owner`).
  - Two tabs, kept in the address as `tab`: **Settings** (the default) and **Actions**.
  - Settings: the tenant's window ("Minutes before asking again") and cap ("Hours before always asking again") as inline facts that save when committed; for the installation owner, the installation maxima ("Longest time any organisation may choose").
  - Actions: one FlexTable row per declared operation, with module, label, default, this tenant's state and the floor lock. Confirmed changes: off, on, ask every time, back to default; for the installation owner, the floor.
  - Every change acquires the policy locks, rechecks `admin.authz.step-up.manage`, compares the reviewed snapshot, passes step-up (`base.step_up.policy.update`), and rechecks that capability under the grant lock before the setter. The page and AI Connect share `base.authz_agent.step_up_policy.set`, with a snapshot that refuses stale changes.
- `examples/p6-authz.rs` changes grants from a console. Run it only on a disposable database whose saved instance role is Dev; `BILIBI_ENV=development` supplies that role during its first install seed.
- Agents reach the same writes: `base/authz_agent` adds reviewed-plan agent operations over the `*_in` variants (`assign_role_with_in` for role assignments, `assign_role_in`, `set_direct_in`, `set_role_capability_in`), which run inside the plan's transaction. See `apps/base/authz_agent/README.md`.
- The account page (`core/user`) passes `Error::StepUpRequired` up, so the host sends the browser to confirm and back.

## Display reads

Use `holds` on a page connection (or `holds_proof` on a proof connection) to decide whether to show an action without logging. The action itself still authorizes and logs its decision.

## Running evidence

The pure rules (`src/judge.rs`, reach, audiences and withheld fields) have small tests, which `./bilibi check` runs. For the rest, use a private migrated database and run:

```sh
BILIBI_AUTHZ_DEMO=disposable cargo run -p bilibi-web --example p6-authz
```

This explicit runtime walkthrough prints role/direct grant decisions, live
revocation, extension of the fixture manager role, unknown-key denial, admin-plus-viewer masking
on Companies and a second table, restricted-null refusal, operator/grant
independence, named/anonymous/cross-tenant system decisions and an audit-failure
rollback. It uses the walkthrough fixture, whose tenant 1 is the operator, and installs an audit
refusal trigger, then removes both; never run against a real database. Decision
and audit rows remain as evidence. It requires the real installed owner services.
Compile with the workspace discovery/fmt/clippy checks; do not add a test runner.

## External identity roles

Keep provider-managed roles separate from administrator assignments.

`Grants::configure_identity_roles_in` authorizes and audits a company-scoped source's complete role bound, using ordinary role-update capability and Step-up checks. `apply_identity_roles_in` can then apply only roles in that stored bound for an account proved to belong to the policy's company. Both use the caller's `MutationTransaction`; the identity owner supplies verified claims or provisioned memberships and calls the latter after proving the account live. Narrowing a bound removes obsolete grants immediately.

Automatic memberships live in `authz_identity_roles`, while manual memberships remain in `principal_roles`; group memberships are under "Group roles". `effective_principal_roles` combines them for decisions, masking, role displays, agent reach and shared-layout eligibility. Use the Authz read APIs or that view for effective memberships. Never write the view or delete manual assignments to reflect a provider group change. Direct denies retain precedence over both kinds of role grant.

`Grants::revoke_identity_source_roles_in` removes only one authenticated system identity source's automatic grants, even when the target account is frozen. Its caller proves the source credential; the system attribution must name that same source. It cannot add grants or touch manual roles.

## Group roles

A group another module owns (a Core team) can carry roles; its members hold them while they are members. Authz keeps the group's label, company, roles and members in `authz_groups`, `authz_group_roles` and `authz_group_members` (migration `base-authz-016-group-roles`). The owner writes them only through `Grants`, inside its own `MutationTransaction`, so Base never reads the owner's tables.

| Method | What it does |
| --- | --- |
| `set_group_role_in`, `validate_group_role` | Give or take away one role of a group |
| `set_group_members_in`, `validate_group_members` | Apply a membership change: additions and removals |
| `sync_group_in`, `validate_group_move` | Record a new name or company |
| `group_role_choices` | The roles this actor may give a group in a company now, for a picker |
| `grants::group_roles`, `roles::group_assignments` | The roles a group carries; the roles an account holds through groups |

- A `Group { source, id, label, company }` names the group: `source` is the owner's noun ("team"), `label` its name now.
- **A grant check guards every widening.** Giving a role, adding a member to a group that carries roles, and moving such a group to another company each need `admin.authz.role.update`, every permission the roles give in the group's company (the subset rule of `validate_assignment`) and step-up `base.authz.principal_role.set`. Taking a role away needs role-update permission and step-up. Removing a member is never checked: it only narrows.
- **Never grant-all, never engagement.** A group cannot carry a full-access role or an engagement role, and `effective_principal_roles` ignores one that became so later.
- **Company scope (ADR 20).** A group with a company grants its roles there only (`company_id` on the effective row), so its roles may hold only keys that support company scope.
- **Live.** Decisions read the rows ([once in a page load](#one-page-load-asks-once)); there is no job or sign-in step.
- **Explainable.** `effective_principal_roles` and `authz_roles_for` carry `via` ("team:12", the group's source and id, never its name; null for manual and provider memberships). A decision only a group's role allowed logs reason `group_role_capability` with `via`. The decision log resolves it when shown: the group's name when the reader works in its company, otherwise "a team in a company you do not work in".
- Direct denies win over group roles, as over every other grant.

## Record reach

A role gives a capability with a reach: **mine** (`own`), **my team's** (`team`) or **all** (`all`, the default) ([ADR 30](../../../docs/architecture/decisions/30-record-reach-on-grants.md), #683). It is the `reach` of the role's grant (`role_capabilities`, migration `base-authz-017-grant-reach`), or of a direct allow (`principal_capabilities`).

| Reach | Records it admits |
| --- | --- |
| Mine | Owned by the account |
| My team's | Mine, owned by someone who shares a Core team with the account, or filed under one of its teams |
| All | Every record the capability opens |

- **Opt in.** Only a key declared `CapabilityDefinition::tenant(KEY).with_reach()` may carry less than all; `Grants` refuses the rest ("always reaches all records"). Opt in only after every read of the records applies the reach and every write rechecks it.
- **Widest wins.** An account's reach is the widest grant that gives it the key, in the same company context as the decision. Grant-all reaches all; a team role carries its role's reach.
- **A restriction on the user wins over the team.** A direct deny removes the key. A direct allow's reach is the account's reach for the key: it caps what roles and team roles give, and gives the key at that reach.
- **Reach only narrows.** It applies on top of the owner's tenant and company filters ([ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md)), never instead of them. Read live, [once in a page load](#one-page-load-asks-once).
- **Apply it.** A Grid table names its owner field (`TableDecl::owner`, optional `team`) and Grid filters every read (`apps/base/grid/README.md`, "Record reach"). Your own SQL uses `Reach::predicate(owner, team)` with tenant `$1` and reader `$2`, after `reach_proof(client, scope, key)`; a write rechecks `reach_admits(client, scope, key, owner, team)` in its transaction. `effective_grants` returns the held keys and `Effective::reach_of` for a catalog.
- **A grant gives no more reach than the actor holds.** `set_role_capability_in` (`grant: Option<Reach>`), `set_direct_in` (`Direct::Allow(reach)`), `validate_assignment`, group roles, new members of a group that carries roles, and provider role bounds need the actor to hold each key at least as far as it reaches (`Effective::reaches`). Giving a role (`validate_assignment`, group roles, provider role bounds, and the role choices the invite form and a user's page offer) checks `Effective::may_give`, which also passes a platform key outside the operator's tenant: it grants nothing there, so a customer tenant's owner can give Tenant Owner to a second owner. A system principal's grant needs all.
- **Joining a team gives the member the team's reach.** Team management defines who shares "my team's" records; a membership change is not a grant and runs no reach check. A direct deny or a narrower direct allow on the user caps what the team gives.
- **One rule for a user's direct rule.** An allow needs the actor to hold the key as far as it reaches. Clearing a direct rule on a key that supports reach (an allow, a deny or none) needs the actor to hold the key as far as the account reaches once it is gone, on their own account too, so neither a cap nor a deny-then-clear lifts it; a clear that leaves the key unheld needs nothing more (`Grants::validate_direct`, also run by the agent review). For other keys, removing a deny requires the same authority as allowing the key. Setting a deny only narrows and checks no reach.
- **Taking over an account needs all.** `holds_everything_of` treats a key the actor reaches only partly as covering nobody else's grant of it.
- **Impersonating:** a key that supports reach is held only when the operator reaches all of it (`denied_impersonation_reach`), with the viewed account's reach.
- **System principals** reach all of what they are granted; `reach_proof` holds nothing for them, as `holds_proof`.
- **Where it shows.** The role page lists each grant's reach beside its key. `base.authz_agent.role_capability.set` and, for an allow, `base.authz_agent.principal_capability.set` take `reach` (`own`, `team`, `all`).
- Proof: `BILIBI_RECORD_REACH=disposable cargo run -p bilibi-web --example record-reach` (`scripts/run-walkthroughs.sh record-reach`).

## History of a page

**Every page that edits saved records says once whose changes its History shows and who may edit them. A person who may edit sees the changes; the build fails for an editable page that says nothing.**

```rust
bilibi_authz::page_history!("core/person", SERVICE, ["detail"], Shows::Record {
    kinds: &["person"], id: "id", editors: Editors::AnyOf { keys: &[UPDATE], table: "persons" },
});
```

| `Shows` | For | Who sees it |
| --- | --- | --- |
| `Record { kinds, id, editors }` | A page of one record. `id` names the route parameter | `Editors::AnyOf`: a holder of one of the permissions the page's writes need, for a row `table` still holds. `Editors::Owner`: whoever the owner says may edit this record now |
| `Sets(&[HistorySet…])` | A page that edits a list in place | Each set to whoever holds one of its permissions |
| `Owner { owner, query }` | Anything the two above cannot say: a company's departments, settings by level | What the owner's `HistoryOwner::trail` returns for this reader |
| `None("reason")` | A page with nothing to show: each row opens its own page, or it holds only the person's own choices | Nobody |

- Use `AnyOf` only when the permission covers every such record in the tenant. A permission held for one company or with a reach needs `Editors::Owner` or `Shows::Owner`, and the check refuses it in `AnyOf`.
- An owner treats the address as request input: it checks the tenant, the company and the record, as the write would, and answers `false` or `None` for one the reader may not edit.
- Decide what the write decides, not only its permission: an address needs every company that uses it, an account administrator may not touch an owner's account. `Trail::hiding(fields)` leaves out what the page itself never shows, such as a recovery address. For every reader alike, end the declaration with `hiding: ["request_id"]`; it works with each `Shows`. A hidden field may still be the one a set is found by.
- `TrailSet::of(id)` limits a set to one record and `holding(field, value)` to changes whose values hold the pair. Name each record with the fields its audit values carry.
- A set of live rows, each `of(id)`, loses the changes of a removed row. End the list with a set that finds them by the parent their values hold: `TrailSet::new(kind, "Line", &["item"]).holding("order_id", order)`. A kind whose values do not hold the parent needs it added to them.
- Return `Trail::listing(sets)` once the reader may edit the page, so a page without a record yet has its History too. `Trail::sets(sets)` refuses when the list is empty.
- `overriding()` opens an added row, for one that people look for when it is added, such as a dated price. It reads **Added**. `replacing_default()` is for a row that replaces a default, as a renamed label does: the first one reads **Set**. Settings always do.
- `Reader::Auditor` skips only the edit permission. The audit permission keeps opening everything the page's History covers.
- `bilibi-web page-writes`, which CI runs on every change to code, checks Platform pages: an editable page without a declaration, a declaration of a page that does not exist, and a permission none of the page's writes needs are refused. A Domain or Extension page is checked once it declares one.

### Names behind ids

**A field that holds another record's id shows the record's name once the module that writes the audit kind says which table it points at.**

```rust
bilibi_authz::history_names!("core/company", ["company.department"], [("department_type_id", "company_department_types")]);
```

- Accounts, companies, people and kinds `base/records` registers are [named without it](../audit_views/README.md#how-a-value-reads) when the key ends in their name.
- The table's owner says once how a record is named and to whom, for lists and History alike: [`owned_table!`](../table_columns/README.md#say-only-what-the-database-cannot). `users` is the accounts. Until the owner does, or when the reader may not see the name, the number shows.

### Rows beside another module's record

**A module whose rows belong to another module's record, under ids of their own, adds them to that record's History without a change to the page.**

```rust
bilibi_authz::history_part!("factory/routing", "product", &Publishes);
```

`Publishes` is a `PartOwner`: for one record and reader it returns the `TrailSet`s this person may see now, or none. It is asked wherever a page shows that record by id, after the page has admitted the reader, and it checks its own permission and company. Rows that share the record's id use [`HISTORY_KINDS`](../audit_views/README.md#kinds-other-modules-add-history_kinds).

The panel, its AI read and what a reader sees of other modules' rows are in [Audit views](../audit_views/README.md#history-of-a-page).

## Restrictions on a caller's read connection

`fields::restricted_read(client, scope)` reads the same live field restrictions as `fields::restricted`, using `&dyn bilibi_tenancy::ReadClient`. Use it when a reviewed preview or another owner's transaction supplies that connection. Any restricting role wins, including alongside a grant-all role; named principals receive every restriction in their tenant. The function acquires no pooled connection.

## Approval eligibility reads

`has_effective_role` checks named-role membership in the scoped tenant, including provider-managed memberships. A grant-all role never substitutes for membership in another named role. `holder_page` enumerates a bounded capability-holder page after an account ID, with direct denies applied; callers must still prove account eligibility, company reach and owner visibility. `role_page` returns bounded role labels for an owner-authorized policy editor and grants no administration permission.

The `effective` implementation module is private. Import its public types and reads from the `bilibi_authz` crate root; no authorization rule changes with that path correction.
