# Glossary

The words for interface copy. The writing rules are in [DESIGN.md](../DESIGN.md) (Writing and tone).

Use the term in the first column for that thing. A word in the last column is a synonym that would split the meaning. This list is the important terms, not every label.

| Term | Means | Where | Do not use |
| --- | --- | --- | --- |
| tenant | One customer's isolated data, people and settings on an installation. | Platform. Administration → Tenancy. Tenant settings. | workspace, organisation, account |
| workspace | Pages open side by side. The address is `/workspace`. | Platform shell. | tenant |
| company | A legal entity the tenant trades as, or trades with. | Platform. Core → Companies. | organisation, organization, business |
| desk | A staff account’s access to work in an operating company, subject to its role. The top bar shows the selected desk. | Platform. Users, Companies, Tenant, Switch desk. | workplace, seat, site, company access |
| user | A person's membership in one tenant. | Platform. Administration → Users. | member, account |
| account | The sign-in. One account can belong to more than one tenant. | Platform. Sign-in, invitations. | user, login |
| contact | A person the tenant keeps, with or without an account. | Platform. Contacts. | person, lead |
| customer | The relationship role Customer (code `customer`). The other party buys from this company. | Platform. Company relationships. | client, buyer, customer account |
| customer account | A person who signs in on the portal. | Platform. Customer portal. | client, customer (the relationship role) |
| vendor | The relationship role Vendor (code `vendor`). The other party sells to this company. | Platform. Company relationships. | supplier, seller |
| principal | A named actor with no account. It runs unattended work such as a schedule or a watcher. | Platform. Automation access, System principals. | service account, system user |
| AI bot | An AI a person connects to Bilibi. It acts as that person, with exactly their access. A principal is unattended and has no account. | Platform. AI Connect, AI Chat. | AI agent, AI app |
| capability | One access key. A role or a direct grant gives it. | Platform. Access → Roles (permissions picker) and `base.authz_agent.capability.list`. | permission, right, privilege |
| role | A named set of capabilities. Staff covers personal work and shared records; job roles add task permissions. | Platform. Access → Roles. | permission set, profile, relationship role |
| relationship role | How two parties relate. The installed labels are Vendor, Customer, Prospect and Partner. | Platform. Company relationships. | role, supplier |
| 2FA | The authenticator check at sign-in, or before a protected action. | Platform. My settings, sign-in, Software. | two-factor, MFA, OTP |
| step-up | A fresh 2FA code required before one operation. | Platform. Access → Step-up 2FA. | elevation, re-login, step up |
| consent | The tenant's say on whether cron jobs and event subscriptions act on its records. It is on as installed; an administrator can withdraw it and give it back. | Platform. Automation access. | choice, approval, permission |
| grant | Giving a capability, a role or a consent. The button is Grant. | Platform. Access, Automation access. | choice, assign |
| approval | A person's decision on a waiting workflow case. | Platform. Workflow. | consent, grant |
| book | A company's accounting book. It has a currency and accounts. | Domain (Finance). Finance → Company books. Onboarding guide [Company and book](guides/onboard/company-and-book.md). | ledger, set of books |
| journal | One accounting document of debits and credits. | Domain (Finance). | journal entry, voucher |
| posting | Recording a journal in the book. | Domain (Finance). | booking |
| SST | Sales and service tax, in the short form readers of that screen already use. | Domain (Finance). | sales tax, service tax, GST |
| e-invoice | An invoice sent as a structured electronic document. | Domain (Finance). A settings example uses the module id `finance/einvoice`. | einvoice, electronic invoice |
