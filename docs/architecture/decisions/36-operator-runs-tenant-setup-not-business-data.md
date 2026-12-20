# ADR 36: The platform operator runs a tenant's setup, never its business data

**Document Type:** Architecture Decision Record
**Status:** Proposed
**Agents:** claude-code/opus-5.5, claude-code/opus-5.5 (joining as staff at creation, #1769)
**Scope:** What the platform operator may change in another tenant without a membership, and how it is recorded
**Last Updated:** 2026-12-21

## Decision

**The platform operator runs any tenant's setup from the operator's own workspace, without a membership there and without switching. A tenant's business data stays closed to the operator unless the tenant grants access.**

The boundary is one property of a capability, declared by the module that owns it, and, where one kind of record holds both, a bound its owner applies:

| | Setup | Business data |
| --- | --- | --- |
| What it is | Who works in the tenant and how it is set up | The records the tenant's work produces |
| Today | Accounts: list, view, invite and revoke an invitation, and desk assignment (`admin.user.list`, `.view`, `.invite`, `.desk.manage`). Roles and who holds them (`admin.authz.role.list`, `.view`, `.create`, `.update`, `admin.authz.capability.list`). The tenant's own companies, its workplaces: the primary company, the companies in its hierarchy and the companies its staff have desks in, with their own fields (name, legal name, registration number, tax ID) (`admin.company.list`, `.view`, `.update`, `admin.company.tenant-wide.manage`, bounded to own companies by Core Company). Settings the tenant's administrators manage (`base.settings.tenant.view`, `.manage`) | Everything else: invoices, journals, pay, people, activities, documents, a company's operational records; the tenant's trade organisations (customers, vendors, prospects, partners), company relationships, relationship roles and the persons linked to them; and any capability not marked setup |
| Operator console | Allowed, while the operator holds `admin.tenancy.tenant.setup.manage` | Refused (`denied_tenant_business_data`, or the owner's own refusal) |
| Who decides | The operator, on the operator's own grants | The tenant, through [ADR 18](18-child-granted-parent-oversight.md) oversight consent or by inviting the person |

- **Marked, not listed.** `CapabilityDefinition::setup()` marks a tenant capability as setup. Every other capability is business data. Boot refuses the mark on a platform, portal, company-scoped or record-reach capability.
- **One platform capability.** `admin.tenancy.tenant.setup.manage`, held in the operator tenant, opens all of a tenant's setup; there is no per-section split. A direct deny there wins.
- **Own companies only.** A company record is setup only for the tenant's own companies. Core Company bounds a setup scope to them in every company read, list, update, and refuses it relationships, relationship roles, duplicate matches and hierarchies outright, so a customer or supplier the tenant records stays closed although it lives in the same table.
- **Tenant field restrictions bind the operator.** The operator holds no role in the tenant, so a setup scope is treated like an unattended principal: a field the tenant restricts from any role stays closed to the operator, for reads and writes, in every restriction read (`fields::restricted`, `restriction_modes`, `restricted_read`, `restrictions_for`). The setup page shows such a company field as "Restricted by this tenant" and not editable.
- **A sealed setup scope.** `Authentication::for_tenant_setup(client, operator, tenant)` proves operator standing live and seals a `Scope` for the target tenant whose actor is the operator's own account, with no Person, company or desk there. `Scope::setup_operator()` holds the operator's own scope. It is sealed per request; `reprove` proves the operator and the tenant again. It refuses impersonation, a system principal, a customer, a suspended tenant and the operator's own tenant.
- **Authz decides it in one place.** For a setup scope, `decide` admits a capability only when it is marked setup and the operator holds the setup capability (`operator_setup`); everything else is denied before any grant is read. `effective_capabilities` returns the same set. Self-service (`SIGNED_IN`) contracts are refused to a setup scope: it has no account in the tenant.
- **Recorded as the operator, in the tenant.** `Scope::mutation_context` names the operator as the actor and the operator tenant as `Context::actor_tenant`. Audit records it as `actor_tenant_id` on both ledgers (actions since `010-actor-tenant`, mutations since `017-mutation-actor-tenant`), so the tenant's own audit trail shows "User #7 of tenant #1". Step-up asks for the operator's own second factor under the same declared operations as in the tenant.
- **Same owners, every door.** The owners' existing facades and contracts run unchanged under the setup scope. The browser uses `/tenancy/tenants/{id}`; an agent passes `tenant_id` to `read`, `plan` and `commit` (MCP) or the same field in the `/api/v1` body, and reaches invitations (`core.user.invitation.*`), roles (`base.authz_agent.*`), the tenant's own company facts (`core.company.update`) and settings (`base.settings_editor.tenant.*`) through the same contracts the tenant's administrators use.

## Why

The operator owns the installation and onboards each customer: someone must create its owner, invite its first people, set its company registration and tune its settings before anyone in the tenant can. Switching into the tenant would need a membership there, and a membership is governed by the tenant's own roles, so it would either be the tenant's to grant or give the operator its business data. Setup is configuration of the tenant, not the tenant's work, so the operator can do it without either.

A marked capability puts the boundary where the knowledge is: the module that declares `admin.company.update` knows it edits the company record itself, and a module that adds invoices adds no mark, so its records are closed by default. Deciding it in Authz means every owner's existing checks apply as they are, and no owner can forget the boundary.

## Alternatives

- **A membership for the operator in each tenant.** Rejected: the tenant's roles would govern it, and a role that gives setup capabilities is held in the tenant, so the operator would either depend on the tenant or hold its business data. It also puts the operator in the tenant's member list. An operator may still choose to join the one tenant they are creating (see Consequences); setup never needs it.
- **Explicit target-tenant methods on every owner facade** (`invite_member_for(tenant, …)`, the `CreatedTenant` receipt pattern widened). Rejected: each nested owner (settings reads, role grants, mail) would need the same variant, a second code path per action, and each owner would carry its own copy of the boundary.
- **Cross-tenant grants on the operator's account** ([ADR 21](21-one-sign-in-several-tenant-memberships.md) rejected them). Still rejected: the setup scope grants nothing in the tenant. Authz decides it on the operator's own grants in the operator tenant, and the account is never stored as one of the tenant's accounts (an invitation the operator sends names no inviter; the audit trail names the operator).
- **A platform capability per setup section** (members, roles, companies, settings). Rejected: the operator owns the installation and onboards each tenant whole; one capability is the decision people actually make, and every section check and forbidden state it added was cost without a use.
- **Every company record as setup.** Rejected: Core Company's table holds the tenant's customers and suppliers too, so a capability mark alone would open its trade. Core Company bounds the setup scope to the tenant's own companies instead.
- **A named system principal acting for the operator.** Rejected: audit would name the principal instead of the person, and grant administration and invitations refuse principals by design.

## Consequences

- An operator who can invite can create an account in the tenant. The operator console refuses to invite the operator's own sign-in, and every invitation and role the operator gives is visible to the tenant's administrators on Users and in their audit trail; entering the tenant's business data stays the tenant's decision.
- **An operator may join a tenant as staff only while creating it** (`join_as_staff`). The tenant is empty then, so no existing data is opened, and the customer's own person can own it from the start. The membership holds the Staff role, shows on the tenant's Users and in its audit trail, and is the tenant's to change or remove. The authority is Tenancy's `CreatedTenant` receipt, which no later request can produce.
- **The operator never raises their own membership from setup.** A setup scope is refused when it gives a role or a direct permission to an account of the operator's own identity, unless that account owns the tenant today (an ownership whose dates have passed does not count). Otherwise joining as staff, or being invited with a narrow role, would be a way to any role.
- A field the tenant restricts from any role stays closed to the operator, like an unattended principal, so the operator cannot read or edit a tax ID or registration number the tenant has restricted.
- An operator who names their own sign-in as a tenant's first owner, or joined as staff while creating the tenant and still holds the Staff role, may give that account its first desk from setup, in the primary company, instead of on its first visit. That creates the account's own contact record and nothing about anyone else; every other account without a contact record stays closed to setup, because linking one needs `admin.user.update`.
- A setup scope reaches no desk, so company-scoped work (`authorize_work_target`) refuses it, and a queued job started under it cannot re-prove its person.
- The audit hash chain covers the actor id, not `actor_tenant_id`; the column is protected by the evidence guard like other non-chained facts.
- A new setup capability is a review decision: mark it only when it configures the tenant and reads or changes no business record.
