# Domain pages and workplaces

Declare whether each page follows the selected desk or covers the tenant.

## Routes

A page for company-owned records sets `company_scope: CompanyScope::Company` on its `Route` contribution. A shared directory, administration or settings page sets `CompanyScope::Tenant`. Import the enum from `bilibi_module_registry::contributions`.

The declaration tells the shell what the page covers. **The owner proves work access with `bilibi_company::authorize_work_target` plus its action capability.** That check is the tenant, the role and an operating company. The current desk is the default company on a create form and a list filter, not a grant, so a missing desk does not refuse the page. A list shows every operating company the actor can reach. Explicit company IDs from an agent require the same work-access proof. Company-record administration uses `authorize_target`, which retains the tenant-wide management capability.

## Menu

Add `.company_scoped()` to a company page's `MenuItem::page(...)`. Tenant-wide entries use the constructor's default. Web refuses a leaf whose declaration disagrees with its route.

The top bar retains the selected desk on every staff page. Tenant-wide pages show it as a plain label. A Domain draws no second company switcher and owns no CSS or JavaScript.

## Staff role

Add your everyday keys to the contributed Staff role, and the same keys to `tenant_owner`.

- In each module's vocabulary contribution, list `RoleDefinition::staff(&[..])` beside its `tenant_owner` role. Staff is how an invited person works in every installed Domain, so list every tenant permission your pages outside Administration use, deleting included. Leave out only keys of an Administration page, keys that oversee other people's private records and keys only a system principal uses; a tenant narrows a copy of Staff for a department.
- Never give Staff a key that opens a page under Administration (a connection, an integration or a system page): boot refuses it, and also a Staff key `tenant_owner` lacks ([Authz](../base/authz/README.md)).
- Check with `cargo run -p bilibi-web --example staff-role` while your Domain is mounted.

## Upgrading

Add `company_scope` to every route literal, classify each route by the records it actually reads, and update its menu declaration. Import Queue handler, execution and state types directly from `bilibi_queue`; its implementation modules are private. Staff accounts belong to the tenant and hold explicit desks on the account, with no account-owned company or affiliation. See the affected Platform module's README for its operation contract.

## Where to go next

- [Mounting guide](AGENTS.md)
- [Route contracts](../base/module_registry/README.md)
- [Company work access](../core/company/README.md#the-current-company)
- [Desk decision](../../docs/architecture/decisions/19-company-work-access-and-page-scope.md)
