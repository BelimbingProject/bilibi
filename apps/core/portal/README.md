# Portal

A tenant's customers sign in to its portal (`/portal/...`), never to the staff application ([ADR 16](../../../docs/architecture/decisions/16-customer-accounts-and-portal.md)). The portal lives on the tenant's public site ([`base/public`](../../base/public/README.md): its title, logo, hostnames and whether it is on). This module owns whether the portal takes requests for an account, the invitations that admit a customer, the requests people make for an account, the staff controls over the accounts invitations made, and the portal's own home and account pages.

## Contract

| Item | Value |
| --- | --- |
| Facade | `PortalService`, service `core/portal.access` |
| Staff page | **Administration → Customer portal** at `/customer-portal` (`admin.portal.view`; writes need `admin.portal.manage`). The site itself is **Administration → Public site** |
| Portal pages | `/portal`, `/portal/account`, `/portal/account/password` and `/portal/notifications` (`portal.account.view`) |
| Portal role | `portal_customer`, given to every customer an invitation admits: `portal.account.view`, Core Person's `core.person.portal.manage` (the customer's own contact details, [Person](../person/README.md#the-customers-own-details-on-the-portal)), Core Consent's `core.consent.portal.manage` (the customer's own consent decisions, [Consent](../consent/README.md)) and Privacy's `privacy.request.portal.manage` (the customer's own personal-data requests, [Privacy](../../base/privacy/README.md#portal-self-service-requests)) |
| Settings | `customer_portal.invitation_days` (tenant, default 7), the installation-wide `customer_portal.registration_*` lifetime and abuse limits, and the company retention classes `core/portal.registration_requests` and `core/portal.invitations` |
| Events | `core/portal.registration_approved` (see Events) |
| Tables | `customer_portal_options`, `customer_invitations`, `customer_registrations`, `customer_registration_limits`; the site is `base/public`'s `public_sites`; customer accounts stay in Core User's `users` |

The [capability rename migration](migrations/009-capability-rename.sql) updates the keys in existing role grants, direct principal grants and named system-principal grants. It preserves both allows and denies.

## The portal and its public site

- The portal is on the tenant's public site, one per tenant ([`base/public`](../../base/public/README.md)). Its **hostname** names the tenant before anyone signs in: customers sign in at `/portal/sign-in` on that hostname, and no portal path carries an address.
- The site's **title** brands the portal's anonymous cards, its layout and its emails; its **logo** shows on the cards and in the layout through a short-lived signed Media link. Staff set both on **Administration → Public site**.
- **Off until staff turn the public site on.** While off, its anonymous pages answer 404 (the public listener does not resolve its hostname), its signed-in customers' pages, downloads and live socket answer 404, and no invitation is sent or redeemed.
- The portal's own option is whether it **takes requests for an account** (`customer_portal_options.registration`, off by default), set on this module's staff page or with `core.portal.options.set`.

The walkthrough opens the staff page, saves and reopens the setup form, and verifies that public sign-in remains reachable on the configured hostname. [Site-boundary walkthrough](../../web/examples/site-boundary-walkthrough.rs)

## Welcome notice and home embeds

The signed-in home page (`/portal`) is a live page that renders `core.portal.welcome_notice` through [Base Templates](../../base/templates/README.md#word-a-portal-notice) alongside contributed `portal.home` embeds. The customer's own company or tenant can choose the language and publish wording through the template operations. The text can name the portal and the customer's sign-in address. Administrators inspect, preview and restore published wording on **Administration → Customisations**.

- To add a panel to Core Portal’s `/portal` route, contribute an `Embed` with `EmbedContext::Portal`, the `portal.home` slot and an `Access::Portal(...)` capability. Core Portal shows only panels the signed-in customer can access and orders them by contribution ID.
- Startup rejects a composition if the total number of `portal.home` contributions exceeds the [live page panel limit](../../../docs/live-pages.md#server-declared-panels-and-background-updates). The limit applies before any customer access checks.
- Admitted embeds mount as live panels inside `LivePanelStack` below the welcome card. Use the anchor ID supplied as `panel` in `PanelSpec.path` for the root element of the fragment.

See the [portal home walkthrough](../../web/examples/portal-reference.rs) for a working provider.

## Notifications

A customer reads what the tenant told them on **Notifications** (`/portal/notifications`, in the portal menu), so a module needs no feed or inbox of its own for customers.

- **To tell a customer something**, call `NotificationBoundary::notify` ([Base Notifications](../../base/notifications/README.md)) in your own transaction with the customer account's user id (`bilibi_user::person_customer_accounts` finds a Person's accounts) and a `Notice` whose `url` is a portal address (`/portal/...`). A customer account is an account like any other to the boundary.
- **The page** is Core User's list over the customer's own sealed scope ([User](../user/README.md)): All, Unread and Read, newest first, with Mark read, Mark all as read and View details. It refreshes as a notification arrives.
- **Only their own.** Every read and write names the signed-in customer's account from the `PortalScope`; a notification id of another account answers not found. Marking read is audited as the customer.
- **Links stay in the portal.** View details follows a notification's link only when it is a portal address; any other link marks the notification read and stays on the page.
- **On the home.** While any notification is unread, the welcome card links to the page's Unread list with the count ("3 unread notifications"); the line follows a notification as it arrives or is read.
- The portal has no bell and no To do list: those are the staff shell's.

## Invitations

- Turn the public site on and give it a hostname before inviting customers. Invitation and registration verification links use its primary hostname (`Public::origin`); a customer password reset link uses the hostname the customer asked from.
- Staff invite a **Person**, optionally through one of its **affiliations** (a business customer, signing in for that company); without one the customer is a private individual.
- The invite dialog finds the Person by name on the server (`base/records` search, with the actor's permission to see people), so any number of people can be invited. It lists only people, never an agent Person, and the contract refuses one ("Choose a person, not an agent."): agents act through Agent Access, never the portal.
- The address must not already belong to a customer of the tenant. Inviting it again revokes the open invitation first.
- The email carries a one-time link, `/portal/accept/{token}`, on the site's primary hostname. The token is stored hashed and never read back, not even by agents.
- Accepting creates the account through Core User (`create_customer_in`, address verified), gives it `portal_customer` through Authz (`assign_portal_role_in`) and closes the invitation, in one transaction audited as `system · portal`. The host then signs the customer in with the password just chosen, through the ordinary portal sign-in; when that cannot finish (a tenant that requires a second step), the customer signs in on the next page.
- **Resend** sends a new link to an invitation's Person and address through the same contract as a new invitation, which revokes the old link.
- A Person that retired, an affiliation that ended or a company that was archived since the invitation makes the link invalid.

### Personal data and retention

- `portal.invitation` declares `name` and `email` as personal. Access and portability export every invitation linked to the request's Person, including accepted, revoked and expired invitations, without token digests. Invitations always have a Person; an equal email never discloses an invitation linked to another Person, and unlinked account requests follow the separate registration policy below.
- Erasure replaces the copied name and email with `[erased]`, revokes any invitation still awaiting acceptance, and clears those fields from earlier audit evidence through Base Privacy. It preserves IDs, Person and registration links, lifecycle times and accepted accounts. A record or Person legal hold keeps the values until release; Base's owed cleanup then retries them. Repeated erasure is a no-op unless personal values were added again.
- New invitation audit evidence records links and status without copying the name or email.
- The shared retention class **Customer invitations** anonymises accepted, revoked and expired invitations after the owning company's configured period, measured from the first acceptance, revocation or expiry. Replacing an already expired invitation does not restart its clock. Invitations without a company follow the primary company's settings. Record and Person holds apply. No period or automatic cleanup is enabled by default; an operator sets the period, enables the class and enables the daily Privacy sweep. Active invitations are never eligible merely because they were created long ago.

## Requests for an account

- **Off until staff turn it on** with **Account requests** on the **Customer portal** page (`registration`). While off, or while the public site is off, `/portal/register` and `/portal/verify/...` answer 404 and the sign-in card has no link to them.
- Someone gives a name, an email and an optional company name. The answer is the same for known and unknown addresses, including when a limit suppresses the request. A live unverified request or one waiting for staff stays unchanged and sends no new mail, even for concurrent requests from different senders; only an expired unverified request is replaced. The existing token remains valid until `customer_portal.registration_days` expires. The tenant/normalized-recipient unique index arbitrates creation in the owner transaction.
- Registration has its own installation-wide settings for sender, normalized-recipient and tenant-portal limits over rolling one-minute and one-day windows, plus a cap on pending requests. The counters and admission lock are in PostgreSQL, so every application node shares them; registration consumes none of password recovery's budget. The table keeps only tenant-bound one-way subject fingerprints; each admitted request purges up to 100 inactive counter rows older than two days. Reaching the portal-wide rate or pending cap notifies staff who can manage customer access at most once per day. The public response remains the ordinary success response and no mail or registration row is created.
- The emailed link (`/portal/verify/{token}`, hashed, single use) shows a button; pressing it confirms the address, so a mail scanner that opens links confirms nothing. An unconfirmed request expires after `customer_portal.registration_days`; a confirmed one waits.
- Nothing is written to Person or Company. Staff **approve** a confirmed request by choosing the Person (matching or creating it first) and, for a business customer, its affiliation: this sends the ordinary invitation with the request's name and confirmed address, through the same checks. **Reject** closes it; the person is not told and may ask again.
- Each step is audited: the request and its confirmation as `system · portal`, the decision as the staff member.

### Personal data and retention

- A new unconfirmed request writes only its record ID and status to audit; its unverified name, email and company stay in the registration row rather than append-only evidence.
- `portal.registration` declares `name`, `email` and `company_name` as personal. A confirmed request that matches an email supplied for a data-subject request is a candidate the operator must confirm. Approval links the request to the chosen Person through its invitation, so it is found without an identifier match. Access and portability export confirmed requests; erasure deletes confirmed or linked requests unless a legal hold names the request or Person, and clears their declared fields from audit evidence.
- Expired unconfirmed requests are deleted by default, with no operator setting: each new registration on the portal's tenant first deletes up to 100 of them (the same address first), except any a legal hold names. Confirmed requests still waiting for staff are not expired.
- The shared Privacy retention class **Customer account requests** also purges expired unconfirmed requests and approved or rejected requests after the primary company's configured period. As with every privacy class, an operator must set its period and turn it on before that cleanup runs; the daily privacy sweep itself runs as installed.

## Portal access panel

- A contact's record page (`core/person`) shows this panel (embed `person.portal-access`, `src/panel.rs`, `VIEW`): the Person's customer accounts and the invitations sent to them, with Invite, Resend, Revoke invitation, Revoke access and Restore.
- Invite starts with the Person's email and **Signs in under** set to **As an individual (no company)**. The picker lists up to 100 linked affiliations when the staff member can list them. Choosing an affiliation fills in its work email when available, falling back to the Person's email. Sending a company invitation requires a current affiliation.
- It writes through the same contracts as the staff page and agents (`core.portal.invitation.create`, `.invitation.revoke`, `.account.revoke`, `.account.restore`); there is no second code path.

## Second sign-in step

- A tenant turns on the step-up operation `core.user.portal_sign_in` (default off, on its 2FA requirements page) to ask customers for an authenticator code after the password. The portal sign-in then sends the customer to `/portal/sign-in/challenge` (the host's page; the pending sign-in is kept in the public host's `__Host-bilibi_portal_sign_in` cookie), where they start the challenge and enter the code, or cancel. Core User proves the code and admits the session as for staff (`portal_pending_sign_in`, `portal_start_sign_in_challenge`, `portal_complete_sign_in`).
- **Step-up on a portal page.** A portal route wrapped in `Access::StepUp`, or a portal owner's facade that calls `StepUp::require` with the customer's scope, works as on the staff side: the host sends a customer who owes the check to `/portal/account/two-factor/confirm?return=<address>` (`bilibi_user::PortalConfirm`: "Confirm it is you", a code from the authenticator app), which opens the portal session's step-up window and returns to the page. A customer with no authenticator gets the compact setup card at `/portal/account/two-factor/setup?return=<address>` (`bilibi_user::PortalSetupPrompt`) inside the gate instead, and setting it up returns the same way. `return` is kept only when it is a portal address: a dot segment or an encoded slash is dropped, since it could resolve outside the portal. Whether an operation asks is the tenant's policy on its Step-up 2FA page; a Domain declares the operation and returns `Error::StepUpRequired` unchanged.
- A customer changes their password on `/portal/account/password` (linked from My account, as Change my password): the staff `/settings/password` form (current password, new password, confirmation) drawn without the settings shell, with a Back link to My account (`bilibi_user::PortalPassword`, `change_portal_password`). The current password proves the holder. The change keeps this session and ends every other session of the sign-in. A customer who forgot the password still uses the emailed reset from the sign-in card.
- A customer sets up the authenticator app on `/portal/account/two-factor` (linked from My account): the staff page's stages (password, QR code and key, first code, move to a new phone) drawn without the settings shell (`bilibi_user::PortalTwoFactor`). The authenticator app lists the entry under the portal's title, with colons and control characters removed and the name kept to 64 bytes (see Core User, "Authenticator entry name"). A customer who never set one up cannot finish a sign-in while the tenant asks for it; the status line tells a customer who lost their phone to contact the portal by its title.

## Pre-route onboarding gates

- A mounted Domain can require signed-in portal customers to finish a mandatory step (such as first-sign-in consent capture or re-acceptance after a policy update) before visiting other `/portal/...` routes — including `/portal`, `/portal/account`, and `/portal/documents` — by contributing a `bilibi_portal::PortalGate` under `bilibi_portal::PORTAL_GATES`.
- Boot validates that each gate's `path` is a static `/portal/...` route outside reserved host paths and `/portal/account/...`, is unique, and resolves to a registered GET `Route` using the standard customer capability `portal.account.view`.
- The host (`apps/web`) evaluates gates in deterministic `(order, contribution id)` order on signed-in `PortalScope` HTTP page requests, portal downloads, and `/portal/live` socket mounts, navigation and refreshes. The host checks the session and route capability before onboarding and applies route step-up after onboarding. Staff routes never run portal gates.
- When a gate returns `Ok(true)`, the host redirects GET requests (and reloads live sockets) to `<gate.path>?return=<encoded>` where `return` is validated through `bilibi_portal::safe_portal_return` for both pages and downloads. The host omits `return` for bearer credential links. Non-GET requests are refused with 403. Sign-out (`POST /portal/sign-out`), host credential recovery routes, 2FA setup and confirmation pages declared by their factor providers and the built-in account pages, and the gate's exact route stay reachable without redirect loops. Earlier gates still run before a later gate's route. Descendants are evaluated independently.

## Menu visibility checks

A Domain hides a portal menu item for a tenant that turned the part off by contributing a `bilibi_portal::PortalMenuVisibility` under `bilibi_portal::PORTAL_MENU_VISIBILITY`.

- **Shape.** `PortalMenuVisibility { item, check }`: `item` is the ID of a menu item under `portal` (any module's); `check` is a `&'static dyn PortalMenuCheck` whose `visible(db, services, portal)` answers `Ok(true)` to show it and `Ok(false)` to hide it, usually from the Domain's own tenant setting read with `portal.scope()`.
- **Boot.** One check per item. Boot refuses a check whose item is empty, is `portal` itself, or is not a menu item under `portal`.
- **Host.** While drawing the portal layout (each page, the 404 card and every live reply) the host asks the checks of the items the customer's capabilities already show, and leaves out a hidden item with the items under it. An error fails the page.
- **Presentation only.** The Domain's route must still refuse the part that is off, with `Error::NotFound`; the host draws that 404 inside the portal layout, with the menu and "Return to the portal".

```rust
struct PartOn;
impl bilibi_portal::PortalMenuCheck for PartOn {
    fn visible<'a>(&'a self, db: &'a Db, services: &'a Services, portal: &'a PortalScope) -> bilibi_portal::GateFuture<'a> {
        Box::pin(async move { /* read this Domain's setting for portal.scope() */ Ok(true) })
    }
}
static PART_ON: PartOn = PartOn;
inventory::submit! { Contribution::new(bilibi_portal::PORTAL_MENU_VISIBILITY, "mydomain.portal.part", provenance, &bilibi_portal::PortalMenuVisibility {
    item: "portal.part", check: &PART_ON,
}) }
```

## Delivery of the invitation email

- A relay that refuses the message when it is sent (an unreachable server, a refused recipient) marks the open invitation **Not delivered**; a bounce an Extension reports through `base/mail`'s delivery reports (`DeliveryReports`, the message's `X-Bilibi-Reference` is `portal.invitation:<id>`) marks it **Bounced**. Either way the invitation stays open, the inviter gets one notification (`portal.invitation_failed`, linking to the contact) and the row is audited as `system · portal`.
- A report for another address than the invitation's own changes nothing, and a second report is a no-op.
- The contact's portal-access panel shows the status and offers **Invite again**: the invite dialog opens with the invitation's company and name and its address to correct. Revoke and Resend work on an open invitation in either state.

## Customer accounts

- The staff page lists the tenant's customer accounts (`bilibi_user::customer_accounts`, the canonical read of customer accounts) together with each account's assigned portal roles. The installation owner can review and reset eligible customer accounts with an open 2FA reset request from **Customer accounts**.
- **Portal roles** (`admin.portal.view` to read, `admin.portal.manage` to change): staff open the **Portal roles** dialog on any customer account to give or remove contributed, reconciled all-portal roles beyond `portal_customer` (`PortalService::portal_roles`, `account_roles`, `preview_account_role`, `set_account_role_in`), audited as the staff member through `bilibi_authz::grants::Grants::set_customer_portal_role_in`. `portal_customer` stays managed by invitation redemption and portal access revoke/restore; staff roles, grant-all roles, and non-portal capabilities are always refused.
- **Revoke access** suspends the account through Core User (`set_customer_active_in`): it cannot sign in, fails its standing, and every session it holds ends at once. **Restore** lets it sign in again; no session comes back.

## Events

`core/portal.registration_approved`, version 1, recorded in the approval's transaction when staff approve a request for an account. It is the one fact other modules get about self-registration: a CRM, say, marks the Person as a contact who came in through the portal. A rejected or expired request records nothing.

| Payload | Meaning |
| --- | --- |
| `registration` | The request's id |
| `person` | The Person staff chose, who is now invited |
| `organisation` | The company of the chosen affiliation, or `null` for an individual customer |
| `approved_by` | The user id of the staff member who approved it |

- **Subject and key:** subject `portal.registration:<id>`, key `<id>`; a request is approved once.
- **No personal values:** the payload carries only ids, never the request's name, email or company name, so it declares no personal fields to Base Privacy and erasure has nothing in it to clear.

## Agent operations

| Key | Kind | Capability |
| --- | --- | --- |
| `core.portal.options.get` | read | view |
| `core.portal.options.set` | safe write | manage |
| `core.portal.invitation.list` | read | view |
| `core.portal.invitation.create` | safe write | manage |
| `core.portal.invitation.revoke` | safe write | manage |
| `core.portal.account.list` | read | view |
| `core.portal.role.list` | read | view |
| `core.portal.account.role.grant` | safe write | manage |
| `core.portal.account.role.revoke` | safe write | manage |
| `core.portal.account.revoke` | safe write | manage |
| `core.portal.account.restore` | safe write | manage |
| `core.portal.registration.list` | read | view |
| `core.portal.registration.approve` | safe write | manage |
| `core.portal.registration.reject` | safe write | manage |

The staff page writes through the same contracts.

## What the host does

The host (`apps/web`) serves the credential pages under `/portal` (`sign-in`, `forgot`, `reset`, `accept`, `register`, `verify`) on the public site its door resolved by hostname, and asks this facade whether that site's portal is on or takes requests (`portal_site`, `registration_site`, each with the site's `PublicScope`), whether an invitation or confirmation link is open (`open_invitation`, `verification_open`), and to redeem an invitation (`accept`), take a request (`register`) or confirm one (`verify`).
