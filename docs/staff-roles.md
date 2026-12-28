# Staff and job roles

## Upgrade notes for agents

Keep Staff for personal work. Assign additional roles to the people who do each job. The upgrade assigns nobody a new role.

1. Before rollout, list the people who use the operations below, including through teams, identity providers and AI connections. Check outstanding approvals, report schedules, recipients and pending invitations. Arrange cover for work in progress.
2. Review the roles in a copy of the installed composition. Run `cargo run -p bilibi-web --example staff-role` with the same modules mounted. Domains and Extensions can add permissions to built-in roles. Check every permission a role includes before assigning it.
3. The production upgrade runs `bilibi-web seed-production`. It updates built-in roles in place. Existing assignments, custom copies, direct grants and denies stay in place. Check the reconciliation output for a matching tenant role name or code. A collision leaves that role unchanged. Review its permissions and add the needed ones or use a distinct custom role.
4. In **Users**, assign the agreed jobs as soon as the roles are available. For narrower duties, prepare custom roles in **Roles** before upgrading. Check the results as each person at each desk. Keep tenant permissions separate from company-limited assignments.

For each Domain or Extension, review every job it defines or extends. Mark ordinary jobs in the [Authz vocabulary](../apps/base/authz/README.md#ordinary-jobs). An unmarked contribution keeps the whole job protected. The `staff-role` walkthrough prints the ordinary jobs and their permissions in the installed composition.

## Who can help a staff member

A **Tenant Admin** or **User Editor** can rename an account and send password recovery when the person holds Staff, ordinary jobs or both. To link a Person in Users, the editor also needs permission to list Contacts. Tenant Admin includes this permission. Recovery goes to the verified mailbox for the sign-in. Changing the account name or linked Person leaves that mailbox unchanged.

| Ordinary Platform jobs | Work they cover |
| --- | --- |
| Sales and Supply chain | Customer and vendor records, contacts, addresses and affiliations |
| Product maintainer and Pricing lead | Product details and selling prices |
| Consent handler and Alert sender | Contact preferences and individual alerts to colleagues |

One protected role keeps the account protected, even alongside Sales. Examples include Finance, Payroll, HR, People manager and administration roles. Custom roles, including copies of ordinary jobs, and direct permissions keep the existing checks. Ask a **Tenant Owner** or **Core Administrator** who holds the required permissions to manage these accounts.

**Core Administrator** can assign staff roles. Tenant Admin and User Editor gain no right to assign roles, remove memberships or act as another person.

## What Staff keeps

The Platform contributes ten permissions. A desk selects a workplace. It grants no company record permissions.

| Work | Permissions |
| --- | --- |
| Find and open records the person can read | `base.search.records.list`, `base.records.view` |
| Run shared reports and open the approval inbox | `reports.view`, `workflow.approvals.view` |
| Use personal bot chats and manage activities | `agent.chat.view`, `core.activity.view`, `core.activity.manage` |
| Work with documents under individual grants | `core.document.view`, `core.document.download`, `core.document.manage` |

Personal settings, sign-in security, personal notifications and desk switching remain available. The activity picker can find colleagues. Each approval decision and each document action still checks its own permissions.

## Who needs which role

| Work | Assign |
| --- | --- |
| Add and edit customers or prospects, their contacts and addresses, read products and selling prices | **Sales** (`sales`) |
| Add and edit vendors, their contacts and addresses | **Supply chain** (`supply_chain`) |
| Maintain contacts and addresses, record affiliations and prove employment links | **HR** (`hr`). Includes company list and view. |
| Maintain the company at the current desk | A custom role with `admin.company.list`, `admin.company.view` and `admin.company.update`. Reserve `admin.company.tenant-wide.manage` for people who need reach across the tenant. |
| Delete companies or addresses, retire contacts, or unlink affiliations outside Sales and Supply chain | Keep with Tenant Owner or assign the specific `admin.company.delete`, `admin.address.delete`, `admin.person.retire` or `admin.affiliation.unlink` permission to a steward alongside the necessary reads and company reach. |
| Manage tenant accounts and desks | **Tenant Admin** for Users, desks and [routine account changes](#who-can-help-a-staff-member). See [Desks](../apps/core/user/README.md#desks) for desk assignment alone. |
| Maintain teams or handle contact preferences | **Team manager** (`team_manager`) or **Consent handler** (`consent_handler`) respectively. Grant contact reads separately for the Consent panel. |
| Change product details or set selling prices | **Product maintainer** (`product_maintainer`) for details and **Pricing lead** (`pricing_lead`) for prices. Both include `products.view`, which includes selling prices. |
| Draft or publish knowledge articles | **Knowledge editor** (`knowledge_editor`) for drafts and **Knowledge publisher** (`knowledge_publisher`) for publication. Both can read drafts. Assign both for a person who writes and publishes. |
| Merge documents or alert colleagues | **Document steward** (`document_steward`) for merges and **Alert sender** (`alert_sender`) for colleague alerts. |
| Create and share reports, download and schedule them, or share saved list views | **Report author** (`report_author`) for authoring and sharing, **Report exporter** (`report_exporter`) for exports and schedules, **List curator** (`list_curator`) for shared views. Delivery to roles also requires `reports.share`. |

[Company reach](../apps/core/company/README.md#capabilities-and-reach) applies to partner changes, shared addresses and affiliations. Contact permissions apply across the tenant. Review field restrictions and grant only the reads a person needs.

## Check callers that act as the person

Keep the application's own permissions and check the following Platform permissions in the same account.

| Flow | Access to check |
| --- | --- |
| Quotations, counter sales, order lines and receipt printing | Sales covers product and price lookups, customer and contact reads and creating a walk-in contact. |
| Supplier setup, vendor links and adding a forwarder | Supply chain supplies company creation, update and vendor reach. Forwarder contact lookup uses contact list and view. |
| Customer and vendor pickers, invoice issue and electronic invoice buyer details | Finance includes company and contact list and view and address view in current releases. Add Sales or Supply chain for creating or linking the respective parties. Check narrower invoice roles separately. |
| Employee setup, directory choices and departments | HR supplies contact and affiliation lists, company view and `admin.affiliation.prove` for employment. Assign the employment operation separately. |
| Product definitions, production orders, traveller printing and stock lookups | Check `products.view` on Engineering, Production and custom roles. Grant Product maintainer for catalogue synchronisation that creates or updates products. |
| Service cases, agent team filters, opportunities and contact campaigns | Check contact and affiliation reads, `admin.person.update` for contact edits, `teams.view` for filters, `products.view` for line items and consent permissions for outreach. |
| Activity invitations and guest reminders by email | Check `admin.person.view` and access to the email field for contact guests. With a suppression check installed the organiser needs `core.consent.check`. Use a custom role for checks alone. Consent handler also records decisions. |
| Order imports, party synchronisation, billing attachments and printed documents | Check product and company reads, address view for billing and the personal document grant. Assign matching partner and address writes to people who apply imports. |

Check scheduled work that rechecks its subscriber. Jobs running as a named system principal keep their own grants.
