# Base Authz Agent

**Use it for:** shared operation contracts for grants, roles, field restrictions and 2FA policy.

**Not for:** changing grants or roles from your own module.

This module gives pages and agents the same reviewed doors for authorization changes.

- Authz sits below Agent API, so these adapters live in a module above both, as Audit Views sits above Audit.

| Operation | Capability | Owner call | Step-up operation(s) |
|---|---|---|---|
| `base.authz_agent.role.list` (read) | `admin.authz.role.list` | `roles::list` | — |
| `base.authz_agent.capability.list` (read) | `admin.authz.role.list` | installed vocabulary and the actor's effective capabilities | — |
| `base.authz_agent.role.create` | `admin.authz.role.create`, plus `admin.authz.role.update` when it starts with capabilities | `check_role_create` at review, `create_role_in` at commit | `base.authz.role_capability.set` when it starts with capabilities |
| `base.authz_agent.role.update` | `admin.authz.role.update` | `check_role_update` and `check_role_capabilities` at review, `update_role_in` and `set_role_capabilities_in` at commit | `base.authz.role_capability.set` when its capabilities change |
| `base.authz_agent.role.delete` | `admin.authz.role.delete` | `check_role_delete` at review, `delete_role_in` at commit | — |
| `base.authz_agent.field_restriction.read` (read) | `admin.authz.field.manage` | Authz field catalog and restriction snapshot | — |
| `base.authz_agent.field_restriction.set` / `.remove` | `admin.authz.field.manage` | `put_many_mode_in` / `remove_in` | — |
| `base.authz_agent.step_up_policy.read` (read) | `admin.authz.step-up.manage` | Step-up policy and window snapshot | — |
| `base.authz_agent.step_up_policy.set` | `admin.authz.step-up.manage`, plus installation ownership for floors and limits | Step-up policy and window setters | `base.step_up.policy.update` |
| `base.authz_agent.system_principal.list` (read) | `admin.authz.system-principal.list` | installed vocabulary and `effective_system` | — |
| `base.authz_agent.system_principal.set` | list, then grant for allow/deny or revoke for clear (clearing a deny also needs what allow does) | `set_system_in` | `base.authz.system_principal.set` |
| `base.authz_agent.automation_consent.list` (read) | `admin.authz.system-principal.list` | `effective_system` | — |
| `base.authz_agent.automation_consent.set` | `admin.authz.system-principal.list`, then grant or revoke permission inside `Grants` | `set_system_in` | `base.authz.system_principal.set` |
| `base.authz_agent.principal_role.set` | `admin.authz.role.update` | `assign_role_with_in` | `base.authz.principal_role.set`, plus `base.authz.grant_all_role.assign` when giving a full-access role |
| `base.authz_agent.grant_all_role.assign` | `admin.authz.role.update` | `assign_role_with_in` (full-access roles only) | `base.authz.principal_role.set`, `base.authz.grant_all_role.assign` |
| `base.authz_agent.principal_capability.set` | `admin.authz.role.update` | `set_direct_in` | `base.authz.principal_capability.set` |
| `base.authz_agent.role_capability.set` | `admin.authz.role.update` | `set_role_capability_in` | `base.authz.role_capability.set` |

`base.authz_agent.role_capability.set` takes an optional `reach` (`own`, `team` or `all`, the default) for a key that supports record reach; the review names the reach before and after, and the actor must hold the key at least that far (`apps/base/authz/README.md`, "Record reach").

`base.authz_agent.role.create` takes `name`, optional `code` (else the one the Roles page suggests from the name), `description` and `company_id` (else the current company), and starts the role with `copy_from_role_id`'s capabilities at their own reach, the listed `capabilities` at all records, or nothing. A full-access role cannot be copied, and a portal or installation-owner capability is refused. `base.authz_agent.capability.list` lists what the person may grant (the Roles page's permission picker). A key's name does not say whether it is administration, so for "everything except administration" the guide steers an agent to copy a role that already draws that line rather than filter keys.

`base.authz_agent.role.update` takes `role_id` and any of `name` (the label; the code stays as created), `description` and `capabilities`, the complete list the role grants afterwards: added keys reach all records, kept keys keep their reach (also a key whose module is no longer installed), and the review lists `capabilities_added` and `capabilities_removed`. `base.authz_agent.role.delete` takes `role_id` and deletes a custom role that no user, team or sign-in provider gives anyone and no shared list view, shared report or report subscription names. Both refuse a system role. The role page calls both contracts.

`base.authz_agent.principal_capability.set` takes the same optional `reach` for rule `allow` only: it is the account's reach for the key, capping its roles and team roles. The review shows `current_reach` and `reach`, and the actor must hold the key at least that far. Direct capability changes are tenant-wide and require no working desk. The User record and AI Connect both record the operation key in Audit.

## Field restrictions and 2FA policy

Read `base.authz_agent.field_restriction.read` to see the available fields, saved restrictions and role choices. The read takes the catalog, saved restrictions, role choices and the selected snapshot from one database snapshot. Read again with the selected `[table_id, field_id]` pairs in `fields` to get the current `snapshot`. Review `.set` with `fields`, role IDs in `roles`, `mode` (`withhold` or `mask`) and the snapshot as `expected`. A set that leaves every selected field as it is has one no-change outcome at preview and at commit. To remove a restriction, review `.remove` with one pair in `fields` and its snapshot as `expected`. Removing a restriction that is already gone is refused at preview and at commit. Authz checks the current permission when saving. If the snapshot changes, review the change again. [Authorization owner contract](../authz/README.md)

Read `base.authz_agent.step_up_policy.read` before changing 2FA. The read takes the operation snapshots and the effective rules from one stored-policy query. Review `.set` with `kind` (`mode`, `floor`, `window` or `limits`) and only the inputs that kind uses, plus the matching policy or window `expected` snapshot from that read. Mode takes `key` and `mode` (`off`, `on`, `every_time`, or null to follow the declaration). Floor takes `key` and a boolean `floor`; omitting it or passing null is refused, not a way to clear a stored floor. Window and limits take `minutes` and `hours`. Only the installation owner can see the exact installation limits or change those limits and floors. Keep the window version from the snapshot so Bilibi can detect a change in the installation limits. Every policy change asks for `base.step_up.policy.update` 2FA and refuses a changed snapshot. The write locks policy, rechecks `admin.authz.step-up.manage`, compares the snapshot, then checks 2FA on that transaction. After proof it rechecks the capability under the grant lock before the setter.

Role creation and 2FA policy stay one operation key per plan. Field-restriction set and remove may share a plan when they name different fields; each field is still reviewed at most once. A mode change and a floor change for one operation share one slot, and the tenant window and installation limits share one slot.

## Automation access

Administration → Security → Access → **Automation access** (`/authz/automation`) lists every shared schedule on the default `scheduler` identity and every event subscription that wants to act for the current organisation. Those schedules share one consent record; a schedule with its own execution principal is not listed there and is consented through [Installed system principals](#installed-system-principals) ([Schedule owner business authority](../schedule/README.md#owner-business-authority)). Event subscriptions share another.

The page has one tab per section: Cron jobs, Event subscriptions and System principals. The chosen tab stays in the address, so a refresh or Back returns to it. Each grid has its own search box, the System principals grid also filters by principal and access, and every column header sorts its grid; each grid keeps its state in the address under its own prefix. The History control in the page header opens the audit trail of every allow, deny, clear and withdraw recorded under `authz.system_principal`, with who made each change.

Grant and Withdraw call `base.authz_agent.automation_consent.set`, the same reviewed operation an agent calls. Authz checks the live administrator, verifies they hold the access they are granting, asks for 2FA under the existing policy, and records the change in Audit. Cron jobs and event subscriptions are on as installed ([ADR 47](../../../docs/architecture/decisions/47-an-installed-module-works.md)). Withdrawing writes an explicit deny rule: jobs are refused at their next authorization check, and event deliveries record `actor_refused` and wait until access is granted again (or the deny rule is cleared).

An agent can review and change automation consent and system-principal rules without a desk; the usual authorization and 2FA checks still apply.

## Installed system principals

The same Automation access page lists every installed system principal/capability pair with its Access: "Granted (default)", "Denied (default)", "Granted" (a saved allow) or "Denied" (a saved deny), and the filter offers the same four. A pair with no saved rule is held ([ADR 47](../../../docs/architecture/decisions/47-an-installed-module-works.md)). The page names modules, subscriptions, schedule work, principals and capabilities in plain words (showing each capability's declared description with its key beneath); the keys stay the contract for agents and search. Grant, Deny and Use default are the row's own actions, so on a phone each principal's card shows its capability, its access and those buttons. A change that takes access away (Deny, or Use default where it clears named companies) confirms with a danger button naming the action.

Read `base.authz_agent.system_principal.list`, then review `base.authz_agent.system_principal.set` with `principal`, `capability`, `rule` and `expected_rule` (the stored rule returned by the read), and optional `company_ids` (on `allow` only: replaces the stored companies the principal may file a document under; omit or pass null to leave it; empty names none; refused on `deny` or `clear`). Both rule fields use `allow`, `deny` or `clear`. The browser previews and confirms the same operation with unchanged input.

- **Allow** needs the existing grant capability and the capability being granted without a company bound.
- **Deny** needs the existing grant capability, matching Authz's stored-rule contract; a deny wins over the default access.
- **Clear** needs the existing revoke capability and removes either stored rule. The capability is then held again, so clearing a deny also needs what **Allow** needs.
- Only an installed principal's declared capabilities are accepted. The live administrator is proved in preview and again by Authz at commit; Authz retains step-up and audited mutation ownership.
- A changed stored rule refuses the review. Commit compares `expected_rule` while holding Authz's tenant grant lock, including when no grant row exists. Cancel and read/review again after a conflict.

## An agent never exceeds its person

- The plan service authorizes each operation's capability.
- `Grants` re-proves it inside the write.
- The account page's escalation guard holds here as well, at review and again at commit:
  - a role or capability is grantable only by an actor who holds everything it grants, at least as far as it reaches;
  - a full-access role is grantable only by a full-access actor.
- System roles' capabilities are refused: reconciliation owns them.
- Impersonation is never agent reach (`apps/base/agent_api/README.md`).

## Two-factor

Grant and role writes follow Authz step-up policy. Changing 2FA policy itself always asks for the existing policy-update check; field restrictions use their existing field-management permission:

- A commit may answer `step_up_required`. The agent asks its person for a code and commits the same plan again with `step_up_code`.
- The review lists the step-up keys under `step_up`.
- Policy, windows and audit: `apps/base/step_up/README.md`.

## Assignment bounds

`base.authz_agent.principal_role.set` accepts an optional `assignment` object with `company_id`, inclusive `valid_from`/`valid_until` dates (read as [Authz](../authz/README.md#company-and-engagement-assignments) says) and `purpose`. An omitted start means effective now; an omitted end means no expiry, including on engagement roles. Company scope is inside `assignment`, so it does not select the acting account's workplace. The preview names the exact assignment and its previous bounds. Commit repeats the owner's company, date, role-policy and escalation checks in the write transaction. Omitting company targets the unscoped assignment; removing Company A's assignment leaves Company B's grant intact. A role requiring an engagement refuses missing company or purpose in preview and commit. Company-scoped roles may contain only owner-opted-in company capabilities. Full-access roles can have dates, but cannot have company scope.

Direct grants and custom-role capability changes require authority without a company bound. Holding a capability within one company cannot be used to grant it across the tenant. Grant administration never adds a desk.

## Running proof

`BILIBI_DISPOSABLE_AUTHZ_PARITY=yes cargo run -p bilibi-authz-agent --example administration-parity` checks role creation, restriction set and removal, 2FA policy, audit events and permission refusal through the live browser page events and a real AI connection on a disposable migrated database.

`BILIBI_DISPOSABLE_ROLE_PERMISSIONS=yes cargo run -p bilibi-authz-agent --example role-permissions-walkthrough` checks that saving a role's permissions changes only what was ticked or unticked, through the live role page and the shared contract.

Use an empty disposable migrated database, run `seed-production` in Dev, then `BILIBI_PRINCIPAL_PROOF=disposable cargo run -p bilibi-web --example system-principal-grants` alongside the private running app at its exact `APP_ORIGIN`. The example installs the walkthrough fixture and prints reviewed grant/deny/clear results, undeclared bounds, insufficient authority, direct deny, stale review, tenant isolation, live step-up refusal, audit counts and Queue's refusal after withdrawal. It retains a denying scanner rule for browser inspection; clear it through Automation access when finished. No credentials or codes are printed.
