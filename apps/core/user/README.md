# Sign-ins and tenant accounts

`core/user` owns platform sign-ins, tenant accounts, their Core identity links, credentials,
notifications and the account's own appearance and pins: the account binder
(`src/identity.rs`, below), the password and email services, the account's
self-service settings pages that call them, the `/notifications` page and the
top-bar bell (the `shell.notifications` embed), the last two in `src/inbox.rs`
over `src/notifications.rs`. Other modules notify through `base/notifications`
(`NotificationBoundary::notify` with a typed `Notice` and recipients, inside
their own transaction); run `examples/notifications-walkthrough.rs` against a
disposable database to see the after-commit fan-out. The anonymous sign-in,
forgot-password and reset-password
pages belong to the Web host.

The bell separates **To do** from **Notifications**, with a count on each tab and a combined bell count. The badges show 99+ above 99 and mark bounded counts with +. Owners supply actionable rows through [Base Notifications](../../base/notifications/README.md), not a dependency from the shell to Workflow. Nonempty to-do groups name their list and link to it only when more items exist. Reading or clearing notifications leaves to-dos alone; their owner's normal action completes them.

A customer's notifications are the same rows, read on the portal: `PortalNotifications` is this list over the customer's own sealed scope, mounted by Core Portal at `/portal/notifications` ([Portal](../portal/README.md#notifications)). Customers have no agent contracts (ADR 16), so it marks read through this module in the customer's own transaction (`core.user.portal.notification.mark_read`, `core.user.portal.notification.mark_all_read`), audited as the customer, and follows a notification's link only into the portal.

The page, bell and AI Connect use `core.user.notification.mark_read` or `core.user.notification.mark_all_read` to mark the signed-in account's notifications as read. They record the same history. Use `core.user.notification.list` to find notification IDs, kinds, creation times and read states in pages of 50. It gives a title and path only for a notification about a record the connection may open now, by that record owner's own check ([Records](../../base/records/README.md)); any other notification, including one that opens no record page, comes without them. While a company is left out of the connection for its own sign-in, every notification comes without them, because the record checks do not ask for that sign-in. The longer message is on the page only.

`core.user.todo.list` reads the bell’s [to-do groups](../../base/notifications/README.md#to-do-sources). Use `has_more_items` to tell whether work remains beyond the preview. For AI reviews, `continuation_scope: all_pending` means the browser path and `next_operation` (`core.agent.review.list`) both open all pending reviews, including reviews older than a To do cutoff. AI review titles follow the [pending review summary rules](../agent/README.md#pending-ai-reviews). A preview item includes the status action only for the originating connection with the matching holder. Filter by `company_id`, `role` (`decide`, `do`) or `since` (an inclusive timestamp with UTC offset). The result has the actionable count, ranked groups with currency totals (only where every item was counted and has an amount), deadlines and next steps, and separate `denied` and `incomplete` lists. A zero with `more` or a failed read does not mean there is no work.

A `user_identities` row owns one login address, password, verification state, reset token, sign-in attempts, pending admissions and second-factor enrollment. A `users` row is the tenant-owned account that acts there. Staff identities are installation-wide and may have one live account per tenant; customer identities stay bound to one tenant and never become memberships. [ADR 21](../../../docs/architecture/decisions/21-one-sign-in-several-tenant-memberships.md) records the complete boundary. Invitation administration, acceptance and switching between tenants are built, including the second-factor and company-sign-in handoff.

Role assignments on `/users/{id}` use `base.authz_agent.principal_role.set`, the same reviewed operation as the agent. The page retains its account checks; the operation checks role authority and step-up at commit.

Base Records kind `user` names and links staff accounts through the same tenant, non-deleted, staff-kind and `admin.user.view` rules as the account detail page. Customer accounts are not exposed through that kind.

## Notification channels

**A person can also get their notifications by email, or by any channel an Extension adds, on `/settings/notifications`.** Each switch saves at once. Someone who turns nothing on gets the bell only. The channel contract is in [Base Notifications](../../base/notifications/README.md#channels); the decision is [ADR 50](../../../docs/architecture/decisions/50-people-choose-where-notifications-reach-them.md).

| Part | Rule |
| --- | --- |
| Choice | `user_notification_channels`, one row for each channel a person turned on in a tenant. Only that person changes it, on the page or through `core.user.notification.channel.set`; an impersonated session cannot. `core.user.notification.channel.list` reads it. |
| Queued | `record_rows` queues one `core/user-notification-delivery` job for each recipient and channel, in the notification's transaction. |
| Runs as | The system principal `notification-delivery`, which holds `core.user.notification.deliver` and `core.user.notice-email.deliver` as installed. A tenant can deny either, and nothing is then queued for it. |
| Denied | Denying `core.user.notification.deliver` stops only what people got by turning a channel on. Approval, reminder and security emails still go. |
| Sent | The title and a full link, never the body. A notification without a link opens `/notifications`. |
| Not sent | The notification was read, the channel is off or not installed, or the account can no longer sign in. |
| Retried | Up to 12 attempts, about an hour. |
| Given up | `failed_at` is set and the page says the last notification did not arrive. The next one that arrives, or turning the channel on again, clears it. |
| Email | The account's email (for a company account, its [work email](scim.md#people-and-sign-in)), through `base/mail`, with the platform wording `core.user.notification`. |
| Owner's own email | A notice with `Notice::email` queues one `core/user-notice-email-delivery` job for each recipient in place of the email channel's, decided on `core.user.notice-email.deliver`, whether or not they turned email on. The owner's writer decides what it says and whether it still goes; retries and failures work as above. A 2FA reset is emailed even when the account can no longer sign in, unless it was erased. |

`examples/notification-channels-walkthrough.rs` shows all of this with a stand-in messaging Extension.

## Alerts from Notifications and AI bots

Choose **Alert** on Notifications to alert a colleague. The page and AI bots use the same operation, recipient search and hourly limit. A receipt confirms that the notification was recorded. It cannot confirm delivery by email or another channel. An alert is a notification of kind `core.user.alert`, so everything above applies to it (`src/alert_agent.rs`).

| Part | Rule |
| --- | --- |
| To its own person | `core.user.notification.alert_me`. Needs no permission, and no approval at any level ([ADR 37](../../../docs/architecture/decisions/37-save-without-asking-on-ai-connections.md)). |
| Approval | An alert to a colleague, or a plan that also holds any other write, is approved as usual at Ask before saving. |
| To a colleague | `core.user.notification.alert_colleague`, with `core.user.notification.send`. Alert sender, Tenant Owner, Tenant Admin and User Editor hold it. A direct deny takes it away. The title starts with the sender's name. |
| Finding a colleague | `core.user.notification.colleague.list`, with the same permission. Search by name and pass `next_page` as `page` with the same search to see the next 20 matches. Only other active staff appear. The `label` shows the name and account number, as do the review and receipt. Email addresses stay private. |
| Content | A one-line `title`, optional `details` that stay in Bilibi, and an optional `path` to a Bilibi page. |
| Limit | `core.user.alerts_per_hour`, 60 for each sender by default, to themselves and colleagues together. An administrator changes it in Settings. A refusal says when the next alert can go. |
| History | `notifications.sent_by` names the sender, and the audit history records the operation. |
| Not allowed | An impersonated session, a system principal and a customer. |

`examples/user-settings-parity.rs` runs these through an AI connection.

## Services (`core/user.accounts`, `UserService`)

| Method | Purpose |
|---|---|
| `login(email, password)` / `login_to_tenant(tenant, email, password)` / `logout` | Portable password admission. Without an explicit target, sign-in chooses the first live password-admissible membership in order of `last_tenant_id`, the platform-operator tenant, then `tenant_id`, so a removed, frozen or SSO-enforced customer membership never locks out another live membership. The optional target is carried by the Web reauthentication cookie only while a session is signed in and must be one of the identity's live memberships. The sign-in lock, password, membership standing and target policy are rechecked. A required second factor returns a pending credential with the same portable authority; see [Sign-in admission](#sign-in-admission) |
| `agent_tenant_entry(client, scope, authority, tenant)` / `require_agent_entry_factor(scope)` / `acting_scope(client, own, tenant, user)` | The same entry checks for an AI connection ([Core Agent](../agent/README.md#working-in-another-tenant-or-company)): membership of the same identity, an active tenant, the target's company sign-in policy and the holder session's `authority` (`AgentEntryRefusal::BrowserSignIn` otherwise), then the target's sign-in 2FA policy against the request's `step_up_code`. `acting_scope` re-proves the membership on every agent request; `record_agent_tenant_switch` audits `user.tenant.switched` with the agent facet |
| `tenant_choices(client, scope)` / `choose_tenant(token, csrf, tenant, request)` | Lists live memberships. Portable authority switches normally, subject to the target's factor and company-SSO policy. Tenant SSO authority can operate only in its issuing tenant: another target returns `TenantEntry::Reauthenticate { tenant, provider }` or the target's `TenantEntry::Sso`, without touching the old session. Completing target-bound password, SSO or factor admission creates a correctly attributed session; `retire_replaced_session(old, new)` then ends the old session. Both call the one hook bound with `bind_tenant_switch` (`TenantSessionSwitch`, Core Agent's [portable AI Connect](../agent/README.md#working-in-another-tenant-or-company)) inside the rotation. See [ADR 21](../../../docs/architecture/decisions/21-one-sign-in-several-tenant-memberships.md) |
| `change_password(token, csrf, current, new)` / `change_portal_password(token, csrf, current, new)` | Signed-in change, from a staff session or a customer's portal session (`PortalPassword`, `/portal/account/password`). Needs the current password. Ends the account's other sessions and the sign-in's sessions in every other tenant (see [A password ends every tenant's sessions](#a-password-ends-every-tenants-sessions)) |
| `request_password_reset(email)` | Always `Ok` for unknown, frozen or throttled identities. The link belongs to the installation-owned identity and chooses the first live membership in order of `last_tenant_id`, the platform-operator tenant, then `tenant_id`, so a removed or frozen last tenant falls through to a live membership. The token's issue is audited (`user.reset_requested`, by the `sign-in` principal, never the token). Mail is sent after returning; a failed delivery withdraws the token (`user.reset_withdrawn`) |
| `alert_new_device(token, device)` | The new-device sign-in email, sent in the background after the Web host records a staff sign-in that Base Session judged new. Claims the day's email and audits it before sending; a failure is logged and never reaches the sign-in. See [New-device sign-in email](../../base/session/README.md#new-device-sign-in-email) |
| `reset_password(email, token, new)` | Consumes the one-time token for the same account choice as the request, replaces the password, ends every session of the sign-in in every tenant; a frozen account's link is as invalid as an unknown one |
| `account(scope, user)` | One account of the tenant with its `AccountLinks`, version and timestamps; `admin.user.view` |
| `link_person(scope, user, person)` / `unlink(scope, user)` | Assign or clear the account's Person. See [Account administration](#account-administration-k16-srcaccountsrs-srcaccount_ui) |
| `update_account` / `remove_membership` | Rename a member or remove their membership. See [Account administration](#account-administration-k16-srcaccountsrs-srcaccount_ui) |
| `invite_member` / `pending_member_invitation` / `revoke_member_invitation` / `member_invitation` / `accept_member_invitation` / `accept_new_member_invitation` / `accept_new_member_invitation_with_return` | Prepare or revoke a tenant account, read the safe facts for its emailed page and accept it with an existing or new sign-in. See "Membership invitations" |
| `update_profile(token, csrf, name, email, current_password)` / `landing_pages` / `landing_choice` / `landing_route` | The signed-in account's own profile and landing page; no capability |
| `send_email_verification(token, csrf)` / `email_verification_status(link)` / `verify_email(link)` | Send, inspect or confirm a [sign-in email link](#token-storage). |

Refusals are `CredentialError` variants a page maps to a field error or flash (`IncorrectPassword`, `Policy`, `InvalidOrExpiredToken`, ...). Unknown, frozen, expired, reused and wrong-email password reset tokens are one indistinguishable `InvalidOrExpiredToken`.

Use `password::{hash, verify, check_policy}` for any password work instead of
calling `argon2` directly. It runs Argon2id on the blocking pool, bounds input
(8 characters to 1024 bytes) and `verify(.., None)` costs the same as a real
check, so timing does not reveal which emails exist.

Credential storage is reached only through the private sign-in identity owner. Tenant account code must not add credential columns or tenant-keyed copies: the same staff sign-in will be used by every membership.

## Membership invitations

An administrator with `admin.user.invite` can prepare an account for an email address. The account stays in `invited` state and cannot sign in until its one-time link is accepted.

`invite_member(scope, input)` always follows the same path whether the email address already has a sign-in or is new. It stores only a SHA-256 token digest, replaces any open invitation to the same address in that tenant, preassigns exactly the roles it is given through Authz's normal escalation and step-up checks (none given: no role and no step-up), and emails `/accept/{token}` after the transaction commits. The invitation records the transport's answer (`delivery`: pending, sent or failed) once it comes back, so a page shows a pending or failed email and offers to send it again instead of claiming it was sent. The tenant setting `user.invitation_days` controls expiry from 1 to 60 days and defaults to 7. `/users/invite` is the administrator page: it starts with the contributed Staff role selected when the inviter may give it (holds `admin.authz.role.update` and every Staff permission tenant-wide), covering personal work and shared records while the inviter adds any job roles needed, or clears it to send without a role. The agent operation `core.user.invitation.create` follows the same rule: leaving out both `roles` and `role_ids` gives Staff when the inviter may give it, and an empty list sends no role. `/users` marks pending invitations and can revoke one through `revoke_member_invitation`. An invited row's **Change roles** opens `/users/invite?user=<id>`, filled from that open invitation by `pending_member_invitation` (name, email, company and preassigned roles) instead of the Staff default; the email is locked, and the form refuses to send, naming the roles, when the invitation carries one the inviter may not give. Sending replaces the open invitation, so the earlier link stops working. An invited account has no page of its own until it accepts, so a reference to it elsewhere (a role's Principals, Decision Logs) shows its name without a link.

An invitation stores authorized operating companies when the inviter holds `admin.user.desk.manage` reach over them (`company_id` or `company_ids`, else the inviter's current eligible operating company or sole manageable operating company). Every named company is checked through the same `admin.user.desk.manage` target guard, writability and [operating-company eligibility](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#desk-is-the-access-gate-for-company-scoped-work) as `core.user.desk.set`. An invite-only role without `admin.user.desk.manage` cannot pick another company (naming one is refused at preview and commit) and defaults to the inviter's current operating company, else the tenant's primary company, so every accepted staff account gets a desk. On `/users/invite`, the company field is offered only when the inviter manages more than one operating company (excluding archived companies and companies outside their reach), pre-selecting the inviter's current operating company. On acceptance, desks are assigned directly to the user in all stored operating companies on a system transaction (principal `invitation-accept`), without creating a contact record. An older open invitation stored without a company falls back to the tenant's primary company. If a named company is no longer an eligible, writable workplace, Bilibi asks for a new invitation. `/users/invite?user=<id>` refills the stored companies with the name, email and roles.

Manage workplace assignments from [Users and the Desks panels](#desks).

Tenant Owner holds role administration (`admin.authz.role.*`, `admin.authz.capability.list`), so a customer tenant's first owner finds Users and Roles in the menu and the top-bar search, and the invite form offers every role the owner may give, Tenant Owner included.

Agents reach the same writes through reviewed operations (`src/invitations_agent.rs`, guide `core.user.invitation`), each under `admin.user.invite` unless marked:

| Operation | Calls | Step-up |
|---|---|---|
| `core.user.invitation.list` (read, `admin.user.list`) | `open_member_invitations` | — |
| `core.user.invitation.create` | `check_member_invitation` at review, `invite_member_in` at commit | `base.authz.principal_role.set` with roles, plus `base.authz.grant_all_role.assign` for a full-access role |
| `core.user.invitation.revoke` | `open_member_invitation` at review, `revoke_member_invitation_in` at commit | — |
| `core.user.invitation.resend` | `open_member_invitation` at review, `resend_member_invitation_in` at commit | — |

- One invitation per step: a plan, or one `review_entries` spreadsheet, carries several, committed together in one audited transaction, and one code covers the plan.
- The review offers only the roles the page offers (`grantable_roles`: roles of companies the inviter sees whose every grant the inviter holds), and the commit repeats Authz's escalation check per role.
- One step per address: the review refuses a step whose address an earlier step of the same plan already invites (field `email`), so a plan with a repeat is never approved or committed. An open invitation from an earlier plan is still replaced.
- A revoke needs only `admin.user.invite`: its review reads the one invitation by ID, so the inviter sees its name and address without `admin.user.list`.
- Each email goes out after the plan commits and its outcome is recorded on the invitation; a refused plan sends none.
- **Send again** (`core.user.invitation.resend`) reissues one open invitation for the configured `user.invitation_days`: the account, roles, desks and any first-owner bootstrap stay, the earlier link stops working and the new link keeps the full period. It needs `admin.user.invite` and refuses an impersonated session. An unexpired invitation may be sent again by any inviter, because its original link is still valid; an expired one only by someone who may give every role it carries (the Change roles check), because the new link revives that access.

`member_invitation(token)` returns the invitation ID for limiting password attempts, workspace name, invited address, inviter name when available and whether an existing sign-in is required. Only a valid link shows the address and inviter on the password form. For ordinary invitations, `accept_member_invitation(scope, token)` rechecks and holds the source tenant, staff membership, linked [Person](../person/README.md), portable identity and [browser session](../../base/session/README.md#guard-boundary) in the acceptance transaction. It links the invited membership only if the current sign-in email still matches the invitation. Refusals for impersonation or unavailable source authority record `user.invitation.accept.refused` in the source tenant. `accept_new_member_invitation(token, password)` creates the portable identity with the holder-chosen password and returns the user. `accept_new_member_invitation_with_return` returns that user and the invited address. The Web host uses the address to sign that person in and land on home. Expired, revoked, already accepted and wrong-email membership links return `InvitationError::Link`.

The acceptance page offers a new link for any expired, still-pending invitation eligible for renewal. Revoked, accepted and unknown links have no resend action. `resend_member_invitation(token)` reissues to the original address. Renewal is audited and throttled, and the invitation's recorded delivery follows it (pending while it is sent, then sent or failed). A delivery error restores the previous token and timestamps if the renewal is still pending. If the server restarts after renewal commits and before delivery, an administrator can issue a new invitation.

The Web host serves `/accept/{token}`. For an ordinary invitation, an address with a sign-in authenticates first and returns to the one-time link, while a new address chooses its password there and is signed in. [Customer tenant owner invitations](#customer-tenant-owner) use the same route and require a new sign-in.

## Company sign-in

Optional company OIDC, linking, provisioning, role mapping and provider re-authentication are documented in [Company sign-in](sso.md). With no enabled connection, password sign-in and existing factor settings keep their behavior.

## Automatic provisioning

Companies can create a SCIM token to provision people and groups, update mapped roles and end access immediately. See [Automatic provisioning (SCIM)](scim.md). With no token, SCIM requests return 401 and existing sign-in behaviour stays unchanged.

## Sign-in admission

Enable **Sign in** on the tenant's 2FA requirements page to ask for a second factor before admitting a session.

- `core.user.sign_in` is off by default. It follows the existing Step-up policy and instance enforcement: ordinary checks are skipped in Dev. Both On and Ask every time require a fresh code at each sign-in.
- `UserService::login(email, password)` verifies the password and live account standing. `Login.pending == false` means its token is an admitted session. `true` means it is only a pending credential; never install that token as a session or expose it to a live page.
- `pending_sign_in(token)` returns only CSRF and live enrolled method formats. It exposes no `Scope`. `start_sign_in_challenge(token, csrf, method)` explicitly starts or resends delivery. `complete_sign_in(token, csrf, method, code)` consumes that method's proof and returns a fresh admitted session, or `None` for a refused proof. `cancel_sign_in(token, csrf)` ends pending entry.
- Pending credentials are hashed in `user_sign_ins`, outside `sessions` and agent grants. Normal session, API and live guards cannot authenticate them. Admission locks the pending row and rechecks expiry, standing, password version and the current workplace's company sign-in policy, so parallel submits admit at most once and a password challenge cannot fall into an enforcing workplace. Company sign-in keeps its provider company through the pending factor and admits the session in that workplace. Once pending, sign-in always requires proof even if policy is later turned off.
- One person may sign in from several browsers at the same moment and each one gets in, and an account may be edited or removed while its holder signs in: the later one waits for the earlier one. For this, a sign-in locks `users` before `user_identities`, as account writes and 2FA completion do: first `FOR KEY SHARE OF u`, which its session or pending entry needs anyway, then the identity, `FOR UPDATE` when it will admit. Code that already holds the identity may lock `users` only `FOR NO KEY UPDATE`; `FOR UPDATE` there would wait for a sign-in that waits for the identity. A sign-in that waited for a removal is refused; a removal that waited for a sign-in ends its session. `cargo run -p bilibi-user --example sign-in-race-walkthrough` (`BILIBI_SIGN_IN_RACE_DEMO=disposable`, `APP_ORIGIN`, a migrated disposable `DATABASE_URL`) proves it with and without 2FA.
- The operator setting **Sign-in challenge lifetime** (`user.sign_in_minutes`) defaults to five minutes, with a range of 1–30. Expiry uses the database clock, never extends on resend, and is recorded once when the expired credential is next presented. Cancelled, expired, revoked and admitted credentials cannot be reused.
- Password verification, pending entry, challenge starts, admission, cancellation and observed expiry are audited through `MutationBoundary`, without credentials or codes. Proved-account sign-in refusals (archived company, unavailable workspace, company sign-in required, credential changed during admission, or an already-locked account) record `user.sign_in.refused` on the account outside any rolled-back transaction; sign-out CSRF mismatches on a proved session record `session.sign_out` refused; SCIM refusals for a located provider record `user.scim.refused` with the error class and provider ID (never the bearer). Unauthenticated sign-in attempts (unknown address, oversized password, rejected pending tokens) and unlocated SCIM requests fold into per-minute guest counts instead of one row per hit. Providers audit their own checks; Base Step-up also records proof acceptance or refusal for `core.user.sign_in`. Reset, membership removal and session revocation end pending sign-ins through Core User's lifecycle adapter.
- With no enrolled method, a required sign-in stays pending and explains how to ask an administrator for help. It never admits, enrolls a method or sends a challenge from a GET. Before resetting the last method, keep another administrator signed in to turn off the tenant's sign-in requirement while the holder enrolls again. Reset does not bypass that policy.

Factor Extensions use the [Base provider contract](../../base/step_up/README.md#provider). Sign-in calls the same `start` and `spend` hooks with operation `core.user.sign_in`, a pending-entry ID as target, and channel Web. These hooks must work without a session row. Delivered codes must bind to that complete purpose. Core User does not throttle `start_sign_in_challenge`, and each password sign-in creates a new pending entry. A method's `start` must therefore throttle deliveries per account across all pending entries and step-up targets; `retry_after_seconds` is advice to the page, not enforcement. Providers finish their own proof transaction before Core User begins admission; an admission failure may consume a code but never create a session.

### Upgrade notes for agents

- Replace the free `login(&db, email, password)` with `users.login(email, password)` (or `login(&users, ...)`). The service carries the installed factor registry and policy.
- Check `Login.pending` before treating its token as a session. Custom sign-in adapters must continue through the pending methods above and admit only the fresh token returned by `complete_sign_in`.
- Replace `bilibi_user::identity::standing` and `identity::AccountLinks` with the crate-root exports `bilibi_user::standing` and `bilibi_user::AccountLinks`.
- Factor providers must accept the sign-in purpose without assuming an admitted session. Keep factor setup and ordinary step-up prompt routes signed in; the shared anonymous challenge card handles sign-in.

## Appearance and pins

In My settings, search **Language and region** to set your locale. Choose **Use installation default** to clear your override.

The signed-in account's theme, time-display mode, locale and sidebar pins
(`src/preferences.rs`). Every call takes
the sealed session `Scope`, so a request can never name another account, and
all of it is keyed by the current tenant + account IDs: membership is untouched
and nothing moves when the account's Person link changes.

| Method | Purpose |
|---|---|
| `presentation(scope)` | One snapshot: theme, time-display `mode` + company `timezone`, resolved `locale`/`language` the account's own locale choice, and `capture_timezone` (the shell should save the first-sign-in time display, below) |
| `save_preference(token, csrf, kind, value)` | `theme` (`light`/`dark`/`system`), `timezone` (`company`/`local`/`utc`) or `locale` (empty follows the installation). Unsupported kinds and values are `PreferenceError::Invalid`, never guessed |
| `list_pins(client, scope)` / `list_portable_pins(client, scope)` / `list_portable_pins_with_local(client, scope)` / `toggle_pin(..)` / `reorder_pins(..)` | Read local or portable pins (and which URLs are local in one read), pin or unpin a page (audited), renumber the order (a display preference, so not audited) |

Theme is the Settings value `ui.theme` at the account's scope (`system` is the
absence of a row); time-display mode and locale are the existing
`ui.timezone.mode` and `ui.locale` values written through their owners
(`base/datetime`, `base/locale`). On a first sign-in, when the person has
no stored time display and the browser reports a time zone, the shell saves
mode `local` through `capture_local_time_display`, which writes only while no
mode is stored (one locked settings operation), whether or not a site zone is
set. Without a browser zone nothing
is saved: the clock is the site zone, or UTC when there is none. A saved
Company, Local or UTC choice is left alone, and an explicit choice made while
the first-sign-in save is pending or retrying ends it, so a late reply cannot
overwrite the choice. Nothing is saved while impersonating. Pins are `user_pins`: one row per normalized
URL per account (path with trailing slash, fragment and host dropped, query
sorted; `url_hash` is md5 of it), up to 8192 bytes per URL and at most 100 pins, written under a lock on the
account's row. A URL that would leave the site, or an icon name the UI catalogue does not know, is refused. Pins to a page this
deployment no longer serves stay stored and are not drawn. `list_portable_pins` appends generic static-route pins (`pin_route_is_portable`: exact registered non-portal GET route with no `{param}` segment and no query string) from the same portable staff identity's other active memberships so navigation shortcuts carry across tenant switches; record-specific and query-parameterized pins stay strictly tenant-scoped, and impersonated sessions read only the viewed account's local pins. Unpinning a portable route removes it across the identity's memberships, and the shell and `/api/pins*` endpoints filter carried-over portable pins through the active tenant's authorized routes.

Web adapters (`apps/web/src/shell.rs`): `POST /preferences` (`{kind,value}`), `GET /api/pins`, `POST /api/pins/toggle` (`{label,url,icon}`) and `POST /api/pins/reorder` (`{pins:[{id}]}`), each with Origin and CSRF checks and a 422 `{error}` for a refused value. The shell renders the account's theme (`<html data-theme>` on first paint), mode and pins (`data-pins`) itself, and `/settings/appearance` (`src/appearance.rs`) is the same three choices as a live form plus any optional live panels other modules contribute to the `settings.appearance` embed slot (`EmbedContext::Record { kind: "settings.appearance" }`), discovered from `EMBEDS` so `core/user` imports none of them. It subscribes to committed theme and time zone display changes for the signed-in account and reloads the saved choices immediately, including changes from the top bar. An impersonated session reads the viewed account's choices but `PreferenceError::Impersonating` refuses every write (the shell answers 403 `{"error":"impersonating"}` and draws its controls locked).

## Impersonation (K14; `src/impersonation.rs`)

`UserService::impersonate` and `leave_impersonation` are behind the host's `POST /admin/impersonate/{id}` and `/admin/impersonate/leave` (`apps/web/src/impersonation.rs`). Entering needs `admin.user.impersonate`, a session that is not already impersonating, another account, a target whose `bilibi_user::standing` is live, and a target that holds nothing the operator lacks (`bilibi_authz::holds_everything_of`; otherwise `Refusal::Outranked`), so viewing as an administrator needs an administrator. Every later authorization decision uses the live intersection of permissions for the viewed account and operator in the same company, so granting the viewed account more access or revoking access from the operator cannot widen the open session. The impersonated session creates, changes and deletes no account ("Who may change whose account"). A disabled account or retired Person is refused; an archived workplace stays a read-only desk. Each switch is one transaction through `Sessions::switch`: the session must still hold the identity the request came from, its CSRF secret rotates, and the retained `impersonation.started`/`impersonation.stopped` action (operator as actor, target as subject) commits with it, so a trail that cannot be written refuses the switch. A return that cannot be made ends the session instead of trapping the operator. Every authentication re-proves both accounts, so removing or freezing either ends the borrowed session. The viewed account starts at its remembered or first live desk. Its desks remain the reach boundary. The operator's already authenticated live session satisfies the workplace sign-in check during this authorized impersonation; no target-provider session is required. The start action audits entry into the view, and each later desk change records `user.company.switched` with both identities.

## Current company

Selecting the current desk in **Switch desk** succeeds without recording a switch. `UserService::choose_company(token, csrf, company, request)` returns the current desk for a repeat or an empty choice and leaves the desk preference as it was.

When you select a different desk, Core User checks that you can use it, saves it for the session and records `user.company.switched` in one MutationBoundary transaction. For an ordinary session, it also updates the account's remembered `last_desk_id` if needed. Switching desks grants no capability. A request for a desk outside the account's reach records a non-retained `user.company.switch_refused` action naming the requested company.

Every authentication proves the selected desk again. An invalid or absent selection uses the remembered valid desk, then the account's first live desk (an unarchived desk before an archived one), or no desk. An archived company's desk may be chosen: its records read and every write into it is refused. Impersonation uses the viewed account's desks and parks the operator's selection separately. A queued job retains its captured desk and refuses lost access rather than selecting another one.

## Token storage

`password_reset_tokens` has one row per sign-in identity, so it can never grow past the identity count. Only the SHA-256 of the 256-bit random token is stored. The plaintext exists in the emailed link alone. A request is throttled to one per 60 seconds and replaces the previous token. Links live three days by default. Operators with `admin.user.password-reset-lifetime.manage` can set the lifetime for newly issued links with `core.user.password_reset_lifetime.set`. The operation takes `minutes` from 15 to 10,080 and writes the installation setting `user.password_reset_minutes`. Consuming a token deletes its row inside the audited transaction, so a racing second use loses. If delivery fails the row is removed so the person can ask again.

Verification links last one hour. Changing the sign-in address ends earlier links, even if the person later restores the same address. Links issued before assignment tracking require a fresh request from Profile. While a link is valid, confirming it again returns the already-confirmed result. The signature uses `BILIBI_USER_SIGNING_KEY` (64 hex characters, separate from the Settings and Media keys). Without the key, Core User cannot issue or validate a confirmation link. Automatic sends after an address change and manual sends from Profile share a one-minute interval for each sign-in across its memberships. The interval starts with the committed request (`user_identities.verification_sent_at`), even if delivery fails.

Emailed staff links point at `APP_ORIGIN`. Password resets use `/reset-password/{token}?email=…` and leave email confirmation unchanged. See the [Web route for sign-in email confirmation](../../web/README.md#sign-in-email-confirmation).

## Account identity

**A staff account belongs to its tenant and optionally names a Person.** The account holds [desk access](#desks) independently of contacts and employment affiliations. Migration `core-user-053-user-keyed-desks` moves existing person-keyed desks to every non-deleted staff account linked to that contact without backfilling accounts that have none.

`standing(client, tenant, user)` re-proves the live account and Person on every authentication, returning `Live(AccountIdentity)`, `Unknown` or `Frozen(Identity)`. `AccountVerifier` supplies the same identity to browser sessions and agent authentication. Retiring the Person or disabling the account ends eligibility. Archiving a workplace makes that desk read-only; it does not freeze a tenant's staff accounts or their other desks.

Customer accounts retain their separate portal identity ([ADR 16](../../../docs/architecture/decisions/16-customer-accounts-and-portal.md)). A business customer's affiliation and company are still re-proved through their owners, including archival and effective dates. This identity never supplies staff work access. Staff email remains unique platform-wide; customer email is unique within its tenant.

The account binder locks any delegated credentials and browser sessions (`Credentials -> Sessions -> Company -> Person -> User`) and any Person being assigned before it locks the account. A change to the linked Person records an audited mutation and ends the member's sessions and AI connections because their identity facet has changed; desks belong to the account and stay untouched. The one exception is giving your own account its first Person: your AI connections and the browser session that asked stay (`Sessions::revoke_other_sessions`), and your other browser sessions end. See [Account administration](#account-administration-k16-srcaccountsrs-srcaccount_ui) for the permissions and [Desks](#desks) for managing desks.

## Company accounts

**Use `UserService::list_company_accounts(scope, company)` and `company_account(scope, company, user)` for staff pickers.** A caller already holding a database transaction uses the static `UserService::list_company_accounts_on(client, scope, company)` and `company_account_on(client, scope, company, user)` variants to preserve that connection. These read live staff accounts that hold an explicit desk at that live, unarchived company (linked or unlinked to a Person, still excluding retired Persons). The caller authorizes its own company target; every answer remains within the sealed scope's tenant.

**Use `company_account_labels(db, scope, company, ids)` or `company_account_labels_on(client, scope, company, ids)` only to name accounts already referenced by records.** The caller authorizes the records and their company first. The returned map contains only supplied staff IDs with an explicit desk in that company and the scope's tenant; an unknown, erased or unproven account, including one linked to an erased Person, is absent. A removed account's label carries ` (no longer active)`; keep that label intact when displaying it. No email is returned. A removed account without an explicit desk cannot be proven to belong to the company, including an All desks account with no explicit desk and a removed account whose desk was not carried forward by migration 053. Keep an unnamed fallback for those cases. These labels never prove eligibility: use the live staff picker and assignment checks above for choices, assignments and recipients.

## Staff choice

Use `StaffInlinePicker { .. }.inline()` for a record owner. Supply the selected `StaffChoice` separately from the search hits, or `None` for Unassigned. Both states use the same pencil. Opening shows the search in place. Results and the saved assignment show the staff name and account number. Answer `staff[search]` with `search_staff`, then check the chosen account again on save. A pick sends its ID as `record`. Leave `clear_event` empty for a required assignment.

**Use `UserService::search_staff(scope, capability, text)` (or `search_staff_on(client, scope, capability, text)` on your transaction) to pick any active staff account of the tenant for an assignment control.** `PrincipalDirectory` only names accounts you already hold, `list_users` needs `admin.user.list` and `list_company_accounts` is limited to one company's desks.

- **Register the capability.** Declare which of your own capabilities is the authority to assign staff: `bilibi_user::declare_staff_assignment!("domain/module", StaffAssignment::new("domain.module.thing.assign"));`. Boot refuses a key your module did not declare in its own vocabulary, a key declared twice, and a module that does not list `core/user` in its descriptor dependencies.
- **`capability` is that registered key.** Core User decides it for the actor, logged, before it reads: not registered, not held or unknown is `Forbidden` (the same answer), so no `admin.user.*` grant is needed and a capability such as `companies.view` can never open the staff list. You still authorize your own target and re-prove the chosen id when you save; a choice is never proof.
- **Result:** `StaffChoice { id, name }`, at most `STAFF_CHOICE_MAX` (20), in name order. `text` is empty (the first 20) or up to `STAFF_SEARCH_MAX` (255 bytes); it matches a word start in the name, ignoring case, with `%` and `_` literal. Email is not searched or returned.
- **Who is offered:** staff of the scope's tenant only, with an active sign-in identity, an active account that is not deleted or SCIM-deactivated, and a linked Person that is not retired (the `standing` rule). Customer accounts, other tenants and anyone `standing` would freeze are never offered. A desk is not required, unlike `list_company_accounts`.
- **Picker:** a Domain shows it with the shared `RecordPicker` combobox, as it does for records; no new component.
- Proof: `examples/staff-choices-walkthrough.rs` (`BILIBI_STAFF_CHOICES_DEMO=disposable`, migrated disposable `DATABASE_URL`).

`CompanyAccount` carries id, name, email, verification, Person, the requested organisation and timestamps. It contains no credential or employment affiliation. Staff without an explicit desk are left out, also when they hold All desks. To check that a task may be assigned to someone in a company, use `UserService::assignable_in_company_on(client, scope, company, user)`, which also accepts an All desks colleague at an operating company. Business affiliations neither add nor remove workplace access.

## Pages

`/settings/profile`, `/settings/password` (`src/web.rs`, `templates/password.html`), `/settings/two-factor` (below) and `/settings/appearance` are the signed-in account's own settings inside the shell, on the settings layout of `base/ui/templates/settings.html` with the typed `bilibi_ui::SettingsTab` (adapted to the shared horizontal tabs). Open **My settings** in the account panel at the bottom of the sidebar to start at Profile. AI Connect uses the same layout in `core/agent`. The password form posts to the page (`change-password`, with the session token). The state keeps the field errors of the last attempt (`can't be blank`, the password policy, `does not match password`, `is incorrect`), and a success or failure is a flash in the page until dismissed. The route needs a session and no capability; the current password proves the holder inside `change_password`.

`/settings/profile` (`src/account_ui/profile.rs`) shows the signed-in account's name, email and landing page. To change the name through AI Connect, use `core.user.profile.read` and send the returned version and current email with the new name to `core.user.profile.update`. The same operation saves the browser form. Bilibi checks the version against the current membership and sign-in email before saving.

To change the shared sign-in email, open **My settings → Profile** in your own portable browser session. Enter the new address, then fill in **Current password** when the field appears and save. Company-managed accounts and sessions without portable authority show a read-only email. The browser passes the password to the save separately from the operation input, so an AI Connect operation cannot change the address. See [Sign-in attempt limits](#sign-in-attempt-limits) for wrong passwords and active locks.

Bilibi normalizes the new address and checks its format. When you save, Bilibi checks whether the address is already in use after verifying your current password. A saved address takes effect immediately as unconfirmed and ends outstanding password reset links for the sign-in. When confirmation is configured and a send is available, the save queues a confirmation email to the new mailbox (`confirmation_queued` in the save result).

After the save commits, Bilibi makes a best-effort attempt to send a plain notice to the previous sign-in address, even if it was unconfirmed. The notice contains no links, workspace or person names, or new address. A delivery failure leaves the change in place.

In Profile, **Send confirmation link** is available for an unconfirmed sign-in email in the holder's portable browser session when confirmation is configured and the account shows no separate work email. Use it to confirm an existing address or to request another link after the [send interval](#token-storage). You can still correct your address during the interval. Open the link and select **Confirm my email address**. If Profile asks you to set up confirmation, contact your administrator. Company sign-in recovery uses the [address verified by the provider](sso.md#recovering-a-company-account). SCIM `userName` is tenant-local provisioning data.

The landing page is the user-scope setting `ui.landing_menu_id` (`accounts::LANDING_KEY`, contributed in `contributions.rs`). The select offers exactly the menu pages the account can open (`landing_pages`, the menu contributions read through the account's effective capabilities). Profile saves the choice through the same reviewed set or restore operation as the connector. The browser sends both versions from the submitted form so an older queued save cannot reuse versions from a later reload. The Web host asks `landing_route` where to go after sign-in and opens the workspace when the choice is unset or unreachable.

The same page uploads or removes the account's own `ui.profile_image_asset_id`. Media accepts at most 1 MiB of byte-inspected PNG, JPEG or WebP data and serves it through a signed stream link; the sidebar uses the fixed-size picture and returns to the account's initials when it is absent or unreadable. AI Connect stores a picture with `base.media.image.upload` (`for.kind` `profile_image`, the same 1 MiB and types) and saves the returned id with `core.user.profile.update` `image_asset_id`, which refuses an asset that is not a readable PNG, JPEG or WebP image of the tenant within that limit. The page and AI Connect both use `core.user.profile.remove_image` to remove the saved picture.

Agents use `core.user.landing.read` for the reachable menu pages and current choice, then `core.user.landing.set` or `core.user.landing.restore` with its version. Use `core.user.pins.read` for the account's ordered shortcuts, `core.user.pins.set` to set that list and `core.user.pins.restore` to clear the list or remove one pin by ID. The existing shell and profile actions enforce the same owner rules. The account can remove a pin or restore the landing default under My settings › Customisations.

`core.user.appearance.read` returns the signed-in person's theme, time display (`company`, `local` or `utc`) and locale. `core.user.appearance.set` changes any of those through `UserService::apply_appearance`, the same writer the appearance page uses after its session check. `system` clears a saved theme, and an empty locale follows the installation. An impersonated session can read the choices and cannot change them. Neither call needs a selected company, and neither changes another person's appearance.

## Account administration (K16; `src/accounts.rs`, `src/account_ui/`)

`/users/invite` (`admin.user.invite`) is the only customer-administrator door for a new staff membership. The emailed holder accepts the one-time invitation and chooses the initial portable password when a new identity is needed. There is no `/users/new` page and no administrator-entered password.

`/users/{id}` (`admin.user.view`) is the read-first membership page. An actor holding `admin.user.update` may edit the tenant-owned name and Person; desks need `admin.user.desk.manage` and reach over the company, and roles need `admin.authz.role.update`. The shared sign-in email is read-only; password and 2FA controls do not exist.

- Edit the name or choose a Person inline. Inline edit errors appear on the field. Use **Unlink** in Users or Contacts to review the current link before clearing it. Bilibi refuses the unlink if the account version has changed since you opened the confirmation. The **Desks** panel (`user.user-desks`) appears on the account record for every staff user (whether or not a contact is linked) when the viewer holds `admin.user.view` and `admin.company.view`.
- Roles & Permissions panel over Authz: assignments in a shared flexible table, including their company, purpose, current state and [validity dates](../../base/authz/README.md#company-and-engagement-assignments) under **Valid from** and **Valid until**; a Roles picker with optional company/date bounds, filtered by the escalation guard (a role is
  grantable only by an actor holding everything it grants;
  `bilibi_authz::roles::grants_of`), the Effective Permissions disclosure
  (`effective_capabilities_of`, grouped by domain; blue for a direct grant,
  red for a deny rule) with deny/remove controls and the Add Capabilities
  picker. Role writes use `base.authz_agent.principal_role.set`; direct-capability
  writes use `base.authz_agent.principal_capability.set`. See [Authz Agent](../../base/authz_agent/README.md#an-agent-never-exceeds-its-person) for the shared permission checks. A change to the acting account's own access confirms
  first through the shared dialog. Each absent control states its reason
  where it would be.
- Remove opens a confirmation and returns to `/users` after saving. Removal ends the sessions and AI connections for this membership and closes its open 2FA reset requests. The portable sign-in and memberships in other workspaces are kept.

AI Connect and the browser share these account-administration contracts. The operation keys in the table are also the audit action keys. Use `core.user.account.list` with `admin.user.list` to find staff accounts (name, email, user ID, linked Person ID), and `core.user.account.read` with `admin.user.view` to get the version for an update. Without that permission, AI reviews identify the existing member by ID.

| Operation | Owner path | Capability |
|---|---|---|
| `core.user.account.list` | `identity::list_accounts_on` | `admin.user.list` |
| `core.user.account.update` | `update_account_in` for the name or `set_person_link_in` for the Person | `admin.user.update` |
| `core.user.membership.remove` | `remove_membership_in` | `admin.user.delete` |
| `core.user.recovery.send` | `send_password_recovery_in` and `ResetMail::prepare_admin_recovery_in` | `admin.user.update` |

For an update, supply the member ID, the current version and either a name or a Person ID. Use `null` as the Person ID to unlink. Assigning a Person through AI Connect or the `/users/{id}` picker requires permission to list Contacts (`admin.person.list`); the picker searches Contacts by name or email as you type and offers up to 20 at a time, so any Contact can be found; linking from an already-viewable Contact on `/contacts/{id}` requires `admin.person.view` and `admin.user.update`. To remove a member, supply the member ID. Each reviewed plan accepts at most one change or removal per member, reserves the target locks before committing batches, including credential and session locks for accounts affected by [workplace closure](#desks) on removal, and reports an outranked `user_id` as a field error so a batch review can drop the refused entry. You can combine edits and removals for different members in one AI plan. Use a separate plan for other work, such as creating a Contact or sending recovery email.

**Send recovery email** takes the member ID. The membership and sign-in must both be active, and there must be a verified address: the sign-in's own, or for a company account the [one its provider verified](sso.md#recovering-a-company-account) while that person belongs to no other tenant. Bilibi rechecks those conditions when saving and sends the message after commit. Recovery batches stay homogeneous in AI plans (`requires_homogeneous_plan`) so they cannot mix with other writes. The member completes the password reset through their mailbox, where redemption holds the identity's credential locks before its identity row to avoid lock cycles with reviewed account writes. If Bilibi issued a reset link in the past minute, the message directs the member to **Forgot your password?** on the sign-in page. A refused request on the page names the member and says what to do next in words that hold for every reader (`account_ui/recovery_note.rs`): ask an owner when the reader's access does not cover the account, stop viewing as someone else, reload when the account can no longer receive one, or try again later. It never says what the account holds.

Change or clear the Person on your own account from Users or Contacts in the browser, because replacing or clearing the link ends the session and AI connection used to authorize it. Linking your account for the first time ends neither. The browser uses the same account owner to check and record the change.

### Who may change whose account

Shared password, sign-in email and 2FA writes are not customer-administrator operations.

| Write | Also needs | Refusal |
|---|---|---|
| Remove a membership | The target is another member and the actor holds every permission that member holds | `AccountError::OwnAccount` or `AccountError::Outranked` |
| Rename, link or unlink a Person, or send recovery email | The target passes the [account authority check](../../base/authz/README.md#administering-another-account) (`bilibi_authz::holds_owner_authority`) | `AccountError::Outranked` |
| Rename, link or unlink a Person, remove a membership, invite a member, or send recovery email | A session that is not impersonating | The owner refuses the write. |

- "Holds everything" is `bilibi_authz::holds_everything_of`: every capability the account holds tenant-wide, in the actor's current company and in each company where it has a company role, and a full-access role only for an actor with one. It is the rule Authz already applies to giving a role (`apps/base/authz/README.md`).
- Tenant Admin and User Editor can rename accounts with Staff and [ordinary jobs](../../../docs/staff-roles.md#who-can-help-a-staff-member), change their Person links and request recovery at the verified sign-in mailbox. The contact lookup rules above still apply. One protected job keeps the existing requirement for matching permissions outside Staff.
- User Editor can remove a membership only with full matching rights. Account edits never change the shared sign-in address or password.
- Proof: `identity-walkthrough` (`BILIBI_IDENTITY_DEMO=disposable`, on a freshly migrated database) runs the membership and impersonation refusals. `account-administration-parity` (`BILIBI_USER_DEMO=disposable`) proves the shared browser and AI Connect contracts.


The title row carries [History](../../base/audit_views/README.md#history-of-a-page) (kind
`user`) for whoever may edit accounts, and the pin control. Every command re-proves the actor, authorizes
inside its `MutationTransaction`, and is audited as kind `user`.

## Users index (`src/administration/`)

Core User owns the bounded tenant-wide `/users` index, its `list_users` read facade, the `admin.user` menu entry and the `users` Grid table (link `person`, inbound `accounts`). The page and the read both require `admin.user.list`.

The read covers active and disabled staff memberships with an active sign-in identity, plus open staff invitations in the current tenant. No customer tenant is the identity's home. The **Desks** column shows **All desks** for holders of that grant. For other accounts it lists the assigned workplaces, marking archived ones "(archived)". Archiving one workplace does not make the membership read-only or prevent work at another desk.

`Options` bounds every query: `search` is `None` or 1–255 bytes; `role_ids` contains at most 100 unique positive IDs with OR semantics; `membership` is absent, active, disabled or invited; `sort` is name, email, desks or created; `page` is 1 through 1,000,000; and `page_size` is 25, 50, 100 or 300. Anything else returns `Error::Invalid`. Search uses a parameterized `ILIKE` contains pattern and treats typed `%` and `_` as literal characters. Every ordering ends with the account ID descending, and an out-of-range page keeps the real total.

One facade call runs one PostgreSQL statement. The CTE pipeline filters users, counts them, selects the bounded page and aggregates roles for that page only (`src/administration/query.rs`). The application never receives an unbounded tenant collection. Each row shows system roles and custom roles owned by a company the administrator may see. The Roles filter offers the same set.

The page uses Grid `PageColumns` and keeps its state in the URL, including `search`, `roleIds`, `membership`, `page`, `perPage`, `sortBy` and `sortDir`. The page sizes normalize to 25, 50, 100 or 300, with 25 as the fallback. An empty search and the PHP-falsey value `0` disable search. Changing search, roles, page size or sorting resets the page to 1. Created starts descending; Name, Email and Desks start ascending. The list, missing-desk count and repair choices use the same read snapshot.

The built-in columns are Name, Email, Desks, Roles and Created. Normal-height rows show initials beside the name, and `admin.user.view` makes the name a record link. The table tab also offers walked columns from the `users` Grid table and scalar facts from the account page.

The toolbar contains search, Membership and the first 100 roles by name. The **Needs attention** filter offers [Without a desk](#missing-desks) to desk managers and **Asked for a 2FA reset** to administrators who can reset 2FA and are using their own session. Invite (`admin.user.invite`) opens `/users/invite`; there is no administrator-create action. The pin control pins `nav-admin-user`.

Each row can offer impersonation, invitation revocation or membership removal. Impersonation needs `admin.user.impersonate` and posts to `/admin/impersonate/{id}`; the current account is disabled with an explanation, and an account holding more than the operator is refused with a flash. Remove uses the [same confirmation and operation as the member page](#account-administration-k16-srcaccountsrs-srcaccount_ui). An invitation instead offers Revoke under `admin.user.invite`; the page passes the invitation ID to `core.user.invitation.revoke`. It also shows its email delivery (Email pending or Email failed) and offers Send again, which passes the same ID to `core.user.invitation.resend` after a confirmation that the earlier link stops working. When a page or panel of another module accepts a staff account (Teams' "Add to team", the company Access panel), each account row is draggable and offers it under "Non-local actions" (`Records::add_to`, kind `user`) when it has a page of its own. Someone who may take none of these actions sees no actions column.

## Account and company-access panels (K13; `src/panels/`)

Core User mounts embeds by id on other owners' pages (`user.company-desks`, `user.user-desks`, `user.company-sso`, `user.person-accounts`, `user.dashboard-users` and `user.dashboard-people`). The host page stays independent of this module. Each read is tenant-scoped and proves the embed's access again. Record panels keep their explicit company, User, Person or tenant target.

- `user.company-desks` and `user.user-desks` (`company.desks` on `core/company`, `user.desks` on `core/user`, `admin.company.view`): the **Desks** panel shows staff name, sign-in email and verification status on a company, or company, code and status on a user. An operating company also lists staff covered by **All desks** and marks the grant. Both panels offer search above the `FlexTable` (`desks_` URL prefix) and use the shared [Add desks picker](#desks). On `/users/{id}`, every staff account uses the same `user.user-desks` panel regardless of whether a contact is linked.
- `user.company-sso` (`company.administration.sso` on `core/company`, `admin.user.sso.manage`): the **Sign-in and provisioning** summary card on a company's `Administration` tab, linking to `/companies/{id}/sso` when `sso_company` admits the target. That page's header reads `<company name> — Company sign-in` with a **Back to <company name>** link to `/companies/{id}`; `sso_company` returns the named company it admits.
- `person.accounts` (record panel, kind `core/person`, `admin.user.view`) lists the linked accounts, their live desks and email verification. On a current Contact, choose an unlinked account to link it or use **Link my account** if your own account is unlinked. Use **Unlink** on a linked row. The panel uses the [account administration rules](#account-administration-k16-srcaccountsrs-srcaccount_ui) and shows the outcome in the panel.
- `dashboard.users` (entry `base-dashboard-user-stats`): the **Users** stat strip, total/verified/unverified for accounts with desk access in at least one operating company the viewer can reach. `dashboard.people` (section `recent-users`): the first five accounts with that same access, with a Company column and "All users". Both are offered by `admin.user.list` and read once per refresh period; without the capability they show an em dash and read nothing. With no reachable operating companies, the workspace summaries have no staff rows.
- `user.dashboard-missing-desks` (`dashboard.missing-desks`): see [Missing desks](#missing-desks).

## Bootstrap administrator (`src/bootstrap.rs`)

The development seed's one-time `user_bootstrap` receipt names the administrator and the operator company. `settle_bootstrap_affiliation` assigns a desk in that company in one audited transaction and does not create a contact. A desk at another company does not settle the receipt. The settled receipt is never replayed after a later unlink or retirement. A refused desk at that company leaves the receipt unsettled.

`create_first_administrator(grants, operator, input, recover)` backs [server owner setup](../../../docs/server-install.md#the-first-account) and [recovery](../../../docs/server-install.md#transfer-or-recover-installation-ownership). Both paths run as the `create-owner` system principal in a `MutationBoundary` transaction, lock `users` and prove the tenant and company are the marked platform operator and its primary company.

Initial setup refuses while the operator tenant has any undeleted account. It inserts the account with a random password, assigns Core Administrator through Authz and writes the receipt. The transaction records `user`, `authz.principal_role` and `user.bootstrap` changes and the retained `user.bootstrap.completed` action. The host then calls `settle_bootstrap_affiliation` for the desk in the operator company. It does not create a contact. On an existing installation, a normal `create-owner` invocation reports the recorded owner's claim state.

Recovery requires an existing receipt. It updates that receipt, gives the recovered owner account a desk in the operator's primary company when that account does not already have one there, expires pending offers from any other sender and records the changes in the same transaction. A desk at another company does not count. When that company cannot take a desk, the write is refused, `affiliation_settled_at` stays unset and the transaction does not commit. It grants no role and marks the bootstrap receipt settled when it records a new owner and the desk is in place. It does not create a contact.

`claim_owner()` is how the owner takes the account. It reads the receipt's account, never a typed address. While the owner has not chosen a password (`password_version` 1) it checks mail readiness and mails a one-time password-reset link, waiting for delivery (`OwnerClaim::Sent`, or `RecentlySent` inside the one-minute reset throttle; a failed delivery withdraws the token and returns `OwnerClaimError::Delivery`). The password-reset request is audited as `user.reset_requested`. After the password is chosen it only reports `PasswordChosen` or, once any step-up method is enrolled, `Claimed`.

### Ownership transfer (`src/ownership.rs`)

The owner reviews the recipient by name, sign-in address and account number. The account privacy store retains offers as ownership evidence and exports each subject’s participation, dates and recorded status. The exported transfer record omits the other participant’s identity.

For a planned handover, open **Account → My settings → Ownership** (`/settings/ownership`). The Ownership tab is shown in My settings only to the current installation owner and to the recipient of an active ownership offer. The current owner selects another active staff account in the platform operator tenant and confirms the offer with a fresh 2FA code. The named recipient receives an inbox notice and has 15 minutes to accept with their own fresh code before the offer expires.

The page and AI Connect use `core.user.ownership_transfer.start` and `core.user.ownership_transfer.accept`. In AI Connect, `core.user.ownership_transfer.read` shows whether you are the owner and the ID of any current offer involving your account. Use single-step `plan` and `commit` calls for the transfer (never `review_entries` or multi-step plans). The owner confirms the recipient account number in Bilibi, and the recipient confirms the offer number in Bilibi; that target-bound confirmation does not open or refresh the connection's general 2FA window, and any unused proof is cleared if the connection is switched off or rebound. Each commit rechecks the person’s authority and [2FA confirmation](../../base/step_up/README.md#agent-flow). Impersonated sessions and system principals are refused.

The acceptance review binds to the specific offer shown. Acceptance locks the live `user_bootstrap` receipt, rechecks the offer's participants, status and deadline, and updates the receipt and offer in one `MutationBoundary`. Both changes share that audit boundary, and both accounts keep their roles and ordinary membership data. See [Software access](../../base/software/README.md#access) for the permissions that follow the receipt.

### Customer tenant owner

An installation operator can also choose a tenant's first owner from the Tenants page or an agent (`core.tenant.tenant.create` or `.add_owner`, [Core Tenant](../tenant/README.md#first-owner)) through `review_first_owner` and `prepare_first_owner_in`, on the operator's own transaction and only while the tenant has no account:

- **The operator's own sign-in email** adds one more membership of that portable identity (ADR 21), active at once, with the `tenant_owner` role (`Grants::grant_operator_tenant_owner_in`), a desk in the primary company assigned in the same transaction, and a bootstrap receipt without an invitation. The operator's audit trail records `user.tenant_owner.self_added` naming the owner by name and email. `PreparedOwner::to_json` reports the desk as assigned.
- **Any other address** gets the same owner invitation as the server command, refused for an address that already has a sign-in; the operator's trail records `user.tenant_owner.invited`. Delivery happens after the commit and its outcome is recorded on the invitation; the tenant's setup page shows a pending or failed email and can send it again, and the server command reissues it too.

The operator may also join the tenant they are creating as staff (`join_as_staff`, [Core Tenant](../tenant/README.md#join-as-staff)) through `review_operator_join` and `join_created_tenant_in` (`src/operator_join.rs`). It takes Tenancy's `CreatedTenant` receipt, so it works only on the transaction that created the tenant. It adds an active membership of the operator's identity with the Staff role (`Grants::grant_operator_staff_in`), assigns a desk in the primary company in the same transaction, writes a `user_operator_joins` receipt, and records `user.operator.joined_as_staff` in both tenants' trails.

`provision_tenant_owner` backs [server first-owner setup and reissue](../../../docs/server-install.md#the-first-owner-of-a-customer-tenant). It validates the Person name and origin, checks mail readiness before writing, loads installation branding artwork off the pooled connection before acquiring the transaction-scoped bootstrap advisory locks, and rechecks readiness, limits and active branding inside the guarded transaction before rendering and committing. If a different readable logo becomes active while artwork is loading, it rolls back cleanly, reloads the new logo off-connection once and re-runs the guarded transaction; if the logo was cleared or became unreadable, stale logo bytes are omitted. Reissue takes the recorded tenant ID and uses the current tenant name in the invitation. The initial tenant, primary company, pending account, invitation, Authz role assignment and bootstrap receipt commit together before delivery. The invitation uses the default of `user.invitation_days` and stores no inviter account.

The `user_tenant_owner_bootstraps` receipt identifies the exact invitation that requires a new portable identity. An attempt to reuse an existing identity returns `InvitationError::DedicatedSignIn`. Acceptance consumes the invitation and seats the desk in the same transaction. It does not create a contact. If the account still has no desk, acceptance does not commit.

## Two-factor authentication (the step-up provider)

Authenticator-app codes (TOTP, RFC 6238: HMAC-SHA-1, 6 digits, 30 s) for the signed-in account. It is the second factor behind Base Step-up (`apps/base/step_up/README.md`).
- **Boundary:** this module checks the account holder and nothing else. It never names what step-up protects, and those owners never name it. They declare operations and call `StepUp::require`; tenant policy decides.
- **Code:** `src/two_factor/` (facade on `UserService`, provider in `provider.rs`), pages in `src/two_factor_ui.rs`, server reset in `agent.rs`, request and administrator reset in `recovery.rs`, and request storage in migration `035-two-factor-reset-requests.sql`.

| Method | Purpose |
|---|---|
| `two_factor_status(scope)` | The signed-in holder's authenticator status |
| `begin_two_factor(scope, password)` | Password again, then a fresh 160-bit secret (OS CSPRNG), sealed and stored pending. Returns the QR code and typed key, once |
| `confirm_two_factor(scope, code)` | A current code turns it on and opens the session's step-up window |
| `step_up(scope, code)` | A current code opens the session's step-up window (the confirm page) |
| `begin_move(scope, code)` / `confirm_move(scope, to, code)` | Move to a new phone: a current code from the old phone is spent and a new secret is made (kept only in the page's state). The new phone's first code replaces the old secret, so the old phone stops working |
| `reset_two_factor_by_email(email)` | The server command's door (see below): turns off every registered method for one account, audited as the system principal `two-factor-reset` |
| `core.user.two_factor.reset` | The reviewed administrator operation: applies the tenant and protected-account guards, requires the administrator's fresh 2FA, turns methods off, signs the identity out, emails the person and closes the request |
| `two_factor::Authenticator` | The registered `core.user.authenticator` provider and shared `SessionProvider`; contract: `apps/base/step_up/README.md` |

Pages (signed in only, live, `Cache-Control: no-store` like every page):

- `/settings/two-factor?method=core.user.authenticator`: set up (password, QR code, setup key, first code), or move to a new phone (a code from the old phone, a new QR code, the new phone's first code). There is no self-service turn-off.
- `/settings/two-factor/setup?method=core.user.authenticator&return=<path>`: the compact enrollment card (`SetupPrompt`) floated inside `StepUpGate` when `back` is present on `Authenticator::setup`; shares `Enrollment` with `TwoFactorPage` and redirects to `return` once confirmed.
- `/settings/two-factor/confirm?method=core.user.authenticator&return=<path>`: the authenticator step-up prompt. Success returns to `return`, which must be a local path (`safe_return`).
- A customer has the matching three pages on the portal, mounted by Core Portal: `/portal/account/two-factor` (`PortalTwoFactor`), `/portal/account/two-factor/setup` (`PortalSetupPrompt`) and `/portal/account/two-factor/confirm` (`PortalConfirm`). The authenticator's `prompt` and `setup` answer these paths for a customer account (`PORTAL_CONFIRM_PATH`, `PORTAL_SETUP_PATH`, `PORTAL_TWO_FACTOR_PATH`), so Base Step-up sends a customer who owes a check to the portal, never to a staff page. All three keep `return` only when it is a portal address.

Authenticator entry uses the shared six-digit `CodeInput`: one native field, numeric keypad, OTP autocomplete and whole-code paste. This method’s entries take an authenticator code. With multiple registered methods, the settings and confirm routes first show a neutral choice; each method supplies its own setup and prompt destinations.

Security rules:

- **Secret at rest.** `user_two_factor.secret` is the AES-256-GCM envelope of `Settings::seal_owned` (`BILIBI_SETTINGS_KEY`), bound to `core/user.two_factor` and the installation-owned identity id, so the one enrollment opens in every tenant where the person has a membership. Without the key, setup refuses.
- **QR code.** The `otpauth://totp/<entry name>:<email>?secret=…&issuer=<entry name>&algorithm=SHA1&digits=6&period=30` URI is drawn on the server as one inline SVG path (`qrcode` crate, encoder only). It is sent only over the page's socket. No QR service, image URL or Bilibi URL carries it, and nothing logs it.
- **Pending until proved.** A secret is unconfirmed until a current code arrives. Leaving setup keeps the pending row; the next setup replaces it.
- **Verification.** Steps −1, 0 and +1 are each computed and compared in constant time (`subtle`). `last_step` only moves forward, by compare-and-set in the spending transaction, so a code is never accepted twice, even by two racing requests.
- **No recovery codes.** People lose where they saved them, so there are none (migration `013-drop-two-factor-recovery.sql` drops the table). After a correct password, the 2FA sign-in step can file one open reset request per identity in 24 hours; it never admits or resets the sign-in.
- **Throttle.** Applies per sign-in identity to every failed check: password, code, and an agent's code too. The fifth failure within 15 minutes locks every check for 15 minutes (`user_credential_attempts`, kind `step_up`; the shared rule is `src/credential_attempts.rs`). A success resets the count.
- **Impersonation.** An impersonated session cannot enroll, change or check two-factor.
- **Audit.** Each write is a `MutationBoundary` transaction: enrollment and checks use `user.two_factor.*`; requests use `user.two_factor.reset_requested`; administrator and terminal recovery use `user.two_factor.reset`. Requests record the account, company, time and routing. A code spent for an agent records the purpose's operation key and channel (`for`, `channel`). No code or secret is ever in a change, payload or log.

**Authenticator entry name.** The app lists the entry by the staff site's host (`APP_ORIGIN`, or `Bilibi` when that is an IP address) with the account's email, so several Bilibi servers stay apart in one app. A customer's portal pages (`PortalTwoFactor`, `PortalSetupPrompt`) name it after the portal's title instead, as the portal's top bar shows it, since a customer never sees the staff address. That title is reduced before it is written into the key URI: colons and control characters are removed, runs of whitespace become one space, and the name is cut at 64 bytes on a character boundary. When nothing remains, the name is `Bilibi`. There is no separate setting or input box, and the app lets a person rename the entry.

**Reset 2FA.** After the password is verified, **Lost your phone? Ask for a reset** files a ticket and keeps the sign-in pending. Ordinary staff with memberships in one tenant notify eligible user administrators by bell and email. Requests for administrator, owner, multi-tenant and customer identities go to the installation owner. The owner also receives requests when a tenant has no eligible administrator. SSO sign-ins recover through their identity provider. A repeat within 24 hours reports the first request time.

The existing **Users** grid is the staff worklist: **Asked for a 2FA reset** filters open tickets, a row shows the request time, and eligible rows offer **Reset 2FA**. Capability `admin.user.two-factor-reset` is on User Editor and Tenant Owner. A tenant administrator may reset a staff identity with memberships only in that tenant, except for their own identity, administrators and the installation owner. The installation owner may reset eligible staff and portal accounts in their current tenant. Customer requests appear under **Customer accounts** on the **Customer portal** administration page. Every web or agent reset requires the acting administrator's own fresh 2FA, signs the identity out everywhere, emails the person and closes all open requests for the identity. The reset and request emails are queued and retried ([Notification channels](#notification-channels)). No job can serve a request to an installation owner in another tenant, or a reset in a tenant that is suspended or denied the delivery principal; those are sent once.

If the installation owner cannot sign in, they run `bilibi-web two-factor-reset --email <address>` (or `scripts/install-server.sh two-factor-reset <instance> --email <address>`) on the server. It is audited as **System · two-factor-reset** and remains the last resort. See `docs/server-install.md`.

The person then signs in with their password and sets the app up again.

The step-up window, cap and per-operation policy belong to Base Step-up, not here.

## Session-ended notice (`core/user.session_ended`)

**Core User publishes the durable notice that an account's session ended; Base Session decides when.** Session calls the bound `EndNotice` (`src/session_notice.rs`) inside the ending transaction, so the event, its deliveries and the delivery job commit or roll back with the ending. Which endings record it, and when: [Base Session](../../base/session/README.md#session-ended-notice).

| Part | Value |
| --- | --- |
| Name, version | `core/user.session_ended`, 1 |
| Tenant | The ending transaction's, which is always the session's own |
| Subject | `account:<user id>`, so one account's notices arrive in order |
| Key | `session_ended:<random>`, never derived from the session |
| Payload | `{"account": 12, "reason": "signed_out", "sessions": 1, "still_signed_in": false}` |

- `reason` is `signed_out`, `terminated` or `expired`.
- `sessions` counts the account's sessions this one ending closed.
- `still_signed_in` is whether the account held another live session as the ending committed. To know now, call `Sessions::signed_in` with the subscriber's scope.
- The payload never holds the token, its digest, the session ID or the operator list's row key.

A subscriber's Cargo manifest names `bilibi-user` so the publisher is linked (ADR 25); no code needs to call it. `apps/web/examples/session-ended-walkthrough.rs` proves the notice with the reference subscriber `fixtures/containers/session_listener`.

## Audit

Credential writes are audited as kind `user_identity` with marker values (`"password_hash":"replaced"`). Audit redacts hash fields and records no reset token or digest. Reset and verification are attributed to the account that proved the token. The `sign-in` principal records self-service token issuance as `user.reset_requested` and withdrawal after a failed delivery as `user.reset_withdrawn`. Issuance through **Send recovery email** is recorded under the requesting administrator as `core.user.recovery.send`. Token changes carry an `issued` or `withdrawn` marker.

## Sign-in attempt limits

Operators can change these defaults in Settings › Session.

| Limit | Default | Setting |
|---|---|---|
| Wrong passwords per sign-in before a lock | 5 within 15 minutes | `user.sign_in.max_failures`, `user.sign_in.window_minutes` |
| Lock length | 1 minute, doubling with each lock in a row, up to 15 | `user.sign_in.lock_minutes` |
| Attempts per sender address, any account | 10 per minute | `user.sign_in.per_sender_per_minute` |
| Password recovery requests per sender | 5 per minute | `user.recovery.per_sender_per_minute` |
| First passwords for [verified staff invitations](../../web/README.md#sign-in) per sender | 30 per minute | `user.invitation.per_sender_per_minute` |

- **One password counter:** password sign-in and [sign-in email changes in Profile](#pages) use the same `sign_in` counter for the shared identity (`src/credential_attempts.rs`). Two-factor re-entry uses the separate `step_up` counter. Profile records a wrong current password in a separate transaction so the refused save cannot roll back the count. An active sign-in lock blocks an email change even with the correct password.
- **A stranger cannot keep it locked:** a wrong password while locked is not counted and never extends the lock.
- **Hidden from strangers:** a locked account gets the same answer as a wrong password, even with the right one; unknown addresses are not counted per account (the per-sender limit covers them). Over the per-sender limit the form says "Too many sign-in attempts", naming no account.
- **Visible to the owner:** failures and locks are audited (`user.sign_in.failed`, `user.sign_in.locked`, actor the system principal `sign-in`). After the first lock of a run commits, Bilibi starts a background task to send a notice. The notice includes a reset link when Bilibi can issue one. Later locks in the same run send no notice. A customer administrator cannot inspect or clear the shared credential lock.
- **Same answer time on the sign-in form:** a wrong password is counted in the background, so recording the failure adds no delay to the reply.
- **Ends:** when the lock expires or after the holder's password reset. A successful sign-in forgets the count and the run of locks.

## Personal data

**Erasure closes each linked membership as `remove_membership` does, then anonymises it and marks it (`anonymised_at`).** Store `core/user.accounts` under [`base/personal_data`](../../base/personal_data/README.md), [ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md).

- The membership's sessions, tenant SSO links and notifications go, each unless a hold names it. A hold on a tenant SSO link keeps the membership because erasure would otherwise break the held link.
- The account's recently opened history goes too ([`base/records`](../../base/records/README.md)), and so do its notification channels, which access and portability include.
- Every tenant erasure or closed-membership retention anonymises only that tenant's membership and provider links. It never clears the shared identity, email, password, factor, reset token or credential history; the certificate lists the identity as kept because it is shared installation data.
- The account's SCIM document keeps only its schemas, resource ID and a placeholder `userName`; a first-administrator receipt keeps a placeholder email.
- Access and portability include every linked account's non-secret SCIM documents, including inactive documents; credentials, sessions, provider secrets and challenges are never exported. The SCIM writer normalizes this document to supported identity attributes, not passwords.
- 2FA reset requests are included in access and portability. Tenant administrators have the bounded `admin.user.two-factor-reset` operation described above; installation-owner terminal recovery uses the fixed `two-factor-reset` system principal.
- Removing the last live membership starts the installation-owned identity's configurable **Unused sign-in retention** clock. Accepting a later invitation cancels it. The server owner runs `identity-retention` to anonymise due identities or `identity-delete --email <address> --confirm <address>` to dispose of one unused identity immediately; neither command can touch an identity with a live membership.
- Lost-mailbox recovery is `identity-recover --email <old> --new-email <new>` on the server. It treats the new address as operator-verified, removes the old password, revokes pending reset links, signs every membership out and notifies the new mailbox. A person with an active membership uses **Forgot your password?**. After the last membership is removed, the notice directs them to ask for an invitation. Customer tenants have no route, capability or agent operation for it.
- **Audit actions are included in access and portability.** The account store resolves every linked account, including inactive accounts, then reads its actions through Audit: direct use, person-backed agents and impersonation, once per action. Where another account impersonated the subject, the row says an administrator acted and withholds that operator's ID, address, URL, browser and payload. Identifier-only matches and actors from another tenant are excluded. Erasure reports each account’s action evidence as kept (`audit.account_actions`, reason `evidence`); it does not clear it immediately and owes no cleanup, so no resumption is scheduled for it. The existing company action-retention policy clears request and payload values, and the operator’s partition policy removes old evidence. Bookmarks still exempt retained actions. No end date is promised: either policy can be disabled and a bookmark can keep evidence indefinitely.
- **Sign-in history is kept after erasure, for at most 90 days.** Each sign-in (time, IP address, rough place, user agent) is held by [`base/session`](../../base/session/README.md#sign-in-history-and-privacy) as security evidence of where and when an account was used. Erasure leaves it, lists it on the certificate as kept (`session.sign_in_history`, until the newest record's 90th day) and Session's expiry sweep deletes each record 90 days after the sign-in. Access and portability list it for each account (time, IP address, place, user agent, deletion date). Audit rows of sessions keep their IP address and user agent under Audit's own retention.
- An erasure of an already anonymised account still records its change, so earlier history is cleared too.
- Kinds `user` (tenant-owned name, status, work and recovery addresses), `user_identity` (shared email, reported as kept), `notification` (title, body), `user.scim_user` (`*`: every attribute of the SCIM document, whatever the identity provider sent), `user.external_identity` (subject), `user.bootstrap` (admin email) and `user_two_factor_reset` (name and email recorded by earlier recovery evidence).
- The `user.bootstrap.completed` action carries no email: an action payload is never erased.
- Accounts that only share an email are counted, never touched.
- Membership invitations are found by their address, with no sign-in needed. Erasure closes an unaccepted one, replaces its address, and closes and anonymises the account prepared for it.
- **A hold on an invitation or on the account prepared for it keeps both.** Anonymising an account anonymises its accepted invitations, and anonymising an invitation anonymises its prepared account, so a hold on either one (or on the prepared account's person) keeps the pair through erasure and both sweeps below. The certificate lists both as kept, a sweep counts its own record (the account or the invitation) as kept, and the first run after release finishes both.
- `NotificationBoundary::eligible` answers which recipients are active accounts.

Record classes (`src/retention.rs`, `bilibi_privacy::record_class!`), off until a company turns them on and sets a period:

| Class | Clock starts | Then |
| --- | --- | --- |
| `core/user.closed_accounts` | When the membership was closed | Anonymise: tenant-owned name and provider links removed, `anonymised_at` set; the name and address kept by the membership's accepted invitation are replaced too; the shared sign-in identity stays |
| `core/user.notifications` | When the notification was sent | Purge (no business value) |
| `core/user.lapsed_invitations` | When an unaccepted invitation expired or was revoked | Anonymise: address replaced, invitation marked closed, the prepared account closed and its name erased |

Each account follows its company's settings, and a notification its recipient's; accounts of no company follow the primary company. Every class keeps a held record and everything of a held person, so a held accepted invitation keeps its closed account and a held prepared account keeps its lapsed invitation.

## Shared load across tenants (`src/shared_load.rs`)

**One person who works in several tenants is never given more than a whole person of work between them.** A staff sign-in is one installation-wide identity with one membership per tenant ([ADR 21](../../../docs/architecture/decisions/21-one-sign-in-several-tenant-memberships.md)); each tenant counts the work its own membership holds, and this is how the tenants stay inside one person without seeing each other's records.

| Call | Use |
| --- | --- |
| `claim_shared_load(tx, user, total)` | In the caller's transaction, sets what `user` (an account of the transaction's tenant) holds there to `total` percent; 0 clears it. Answers `true` (taken) or `false` (the person's other tenants leave no room; nothing is written). Waits for the person's lock |
| `try_claim_shared_load(tx, user, total)` | The same claim, without waiting. When another transaction already holds the person's lock, answers `false` and writes nothing. Use this to raise the share |
| `keep_shared_load(tx, user, total)` | Writes `total` when it does not raise this tenant's share, with no person lock, even if another transaction holds that lock. A raise answers `false` and writes nothing. 0 clears the row |
| `has_shared_room(client, tenant, user, total)` | The same yes or no without writing, for choosing who to offer work to |

- **A number, not a record.** `user_shared_load` keeps one row per identity and tenant: the account and its percent. The tenant keeps what the share is made of; the other tenants learn only the yes or no.
- **Whole person is 100.** A claim is taken when `total` plus the live memberships' shares in other tenants is at most 100, or when it does not raise what the tenant already reported, so keeping or shrinking work is never refused and lowering a limit under held work takes nothing away.
- **At the same moment.** A person's claims take one advisory lock, so two tenants asking for the last of it cannot both get it; the loser is told `false`. `claim_shared_load` waits for that lock. `try_claim_shared_load` does not: a lock already held is `false`, and nothing is written. A lower or an unchanged total does not take the lock: `keep_shared_load` writes it anyway.
- **Self-healing.** A tenant sets its total, never adds or subtracts, so a missed update is corrected by the next one. A removed membership holds nothing: the sum counts only live accounts. Customer accounts and accounts of no portable staff identity always have room and write nothing.
- **Audit.** A change is audited in the caller's tenant as `user_shared_load` (account id; old and new percent). A claim writes only the caller's tenant's row.
- **Who shares.** `works_elsewhere(client, tenant, user)` answers whether the person has a live membership in another tenant, so a caller applies its own cross-tenant rules only to someone who works in more than one. A single-tenant account is never limited by them.
- **Not here:** what the work is, queues, offers, capacity settings. The caller (for the contact centre, `cx/routing`) decides its own total and authorizes the account first; this grants no access.

Run `examples/shared-load-walkthrough.rs` against a disposable database (`BILIBI_SHARED_LOAD_DEMO=disposable`).

## Shared presence across tenants (`src/shared_presence.rs`)

**A person who works in several tenants is offered no work in any of them while away or busy in one.** This is the presence side of the same one-person rule as [shared load](#shared-load-across-tenants-srcshared_loadrs): each tenant says whether its own membership is occupied, and another tenant learns only yes or no.

| Call | Use |
| --- | --- |
| `set_shared_presence(tx, user, occupied)` | In the caller's transaction, marks `user` (an account of the transaction's tenant) occupied or free there. A row while occupied, none while free. Writes nothing for an account that works in no other tenant |
| `occupied_among(client, tenant, users)` | Which of `users` are occupied in a live membership of another tenant, in one read. The call to batch for a page of agents |
| `occupied_elsewhere(client, tenant, user)` | The same question for one account |

- **A state, not a record.** `user_shared_presence` keeps one row per identity and tenant while that membership is occupied: the account and when. It holds nothing about the work or what the person is doing; the tenant keeps that.
- **Not a budget.** Unlike shared load, presence is not claimed against a total, so setting it is never refused and there is no person lock: the last report of a tenant wins, and a read may briefly see an older answer. The caller rechecks at the moment it matters.
- **Live memberships only.** A removed membership (a deleted account) counts nothing, and a customer account or one of no portable staff identity never writes a row.
- **Audit.** A change is audited in the caller's tenant as `user_shared_presence` (account id; old and new yes or no). A write touches only the caller's tenant's row.
- **Not here:** which statuses count as occupied, what is offered, and what the person is doing. The caller (for the contact centre, `cx/routing`) decides and authorizes the account first; this grants no access.

Run `examples/shared-presence-walkthrough.rs` against a disposable database (`BILIBI_SHARED_PRESENCE_DEMO=disposable`).

## Known gaps

Authorization of the link commands is tenant-scoped (K15).

## A password ends every tenant's sessions

**One portable identity shares its password across memberships, so the holder's password change or mailbox reset ends what that password admitted everywhere.** `sign_in_identity::end_everywhere` runs in both transactions. Customer administrators cannot set it.

| What | This tenant's account | The sign-in's accounts in other tenants |
|---|---|---|
| Sessions | Ended and recorded now, except the session that changed it | Marked ended now (they stop signing in at once); the expiry sweep records each tenant's notice |
| AI Connect apps | Revoked | Revoked, with the same reason (`password_changed` or `password_reset`) |
| Pending sign-ins | Revoked | Revoked |

- Accounts are the identity's `users` rows that are not deleted; Base Session's `revoke_sign_in` takes them as `(tenant, user)` from Core User and runs every credential revoker for each.
- The audit row is the acting tenant's: it says how many other accounts were signed out, never which tenants.
- A refused holder change (wrong current password or a weak password) ends nothing. Customer administrators have no password-change operation.

## Walkthrough

`cargo run -p bilibi-user --example credentials-walkthrough` against a disposable database after `migrate` (set `BILIBI_DISPOSABLE_CREDENTIALS_DEMO=yes`, `BILIBI_MAIL_DIR` and `BILIBI_USER_SIGNING_KEY`). It reads the dev mailbox and exercises the password reset and email verification facades. For the Profile and signed-out confirmation pages, see [the confirmation cases in the user settings walkthrough](examples/support/confirmation.rs).

`cargo run -p bilibi-user --example memberships-walkthrough` (set `BILIBI_MEMBERSHIPS_DEMO=disposable`, `APP_ORIGIN` and `BILIBI_MAIL_DIR`) proves invitations and [A password ends every tenant's sessions](#a-password-ends-every-tenants-sessions): with sessions and AI Connect apps in tenants 1 and 2, holder change and mailbox reset end both, while refused holder changes end neither.

## Saved database queries

Resolve `database_queries::QueryService` as `core/user.database_queries`. Use
`list`, `get(QueryKey::Id|Slug)`, `create`, `update`, `delete`, `duplicate` and
`execute` from [src/database_queries.rs](src/database_queries.rs), rather than
running editor SQL or writing `user_database_queries` directly. Each call
revalidates the account and explicit platform-operator identity. Reading and
executing require `admin.system.database-table.list`; saving, duplicating and
deleting require both `admin.system.database-table.list` and `admin.system.database-table.edit`. Admin grants alone do not make a tenant the operator. The browser checks access again on live actions and refreshes.

The browser and AI Connect share `create`, `update` and `duplicate`. Permanent `delete` requires a person typing the confirmation phrase on the page; AI Connect plans, commits and review cards are refused (`ONLY_A_PERSON`). In AI Connect, find your query ID and version with `core.user.database_query.list` before preparing a change for review. An update replaces the saved label, SQL and description. Leaving out the description clears it. Use `describe` for the input schema of each operation. In the browser, a competing save leaves your draft in place. Delete confirmation keeps the saved label and version you reviewed. Find the live-permission, refusal and history checks in [the saved-query parity walkthrough](examples/saved-query-parity-walkthrough.rs).

Saved records belong to `(tenant_id, user_id)` on every operation, including a lookup by integer ID. Creation and duplication generate a unique readable slug under a per-owner lock. Updates preserve the slug and icon, and duplicates copy the source icon. Updates, deletes and reviewed copies require the returned `version`. A stale version returns `Error::Conflict`. All saved-query writes use the mutation boundary, so audit refusal rolls back the data. The service handles list search, sorting and paging in SQL, with up to 300 records per page.

Create, update and duplicate store labels, descriptions and SQL with LF line breaks. A CR or CRLF becomes LF even inside a quoted SQL value. The AI Connect preview shows the SQL with these line breaks in a read-only block. To change the SQL, cancel the review and submit another, or edit it in the browser.

`execute` accepts `ConsoleRequest` (SQL, display name, page, per-page) and
`ConsoleOptions` (named parameters, optional output-column sort and direction).
Use `extract_named_parameters` to build the editor's parameter fields. It skips
quoted strings/identifiers, escaped strings, dollar quotes, casts and comments.
Named `:value` parameters bind once by name in PostgreSQL's inferred text input
format, so `:id::bigint`, `:active::boolean`, dates and text work without SQL
interpolation. An omitted parameter or a blank parameter field in the editor binds NULL. Parameter values never enter
the audit payload. `ConsoleAnswer` has the outcome, optional result and durable
action ID; a refused/failed command has no result. The editor passes unsaved SQL
and retains its draft across result paging. Output sorting is accepted only for
an exact returned column, duplicate column names retain separate values, and
arbitrary-precision JSON numbers preserve exact PostgreSQL numeric output.

The executor uses PostgreSQL `READ ONLY` with a 10-second statement timeout,
repeatable-read count/page snapshot, at most 1,000 result rows per page and
explicit rollback. Text guards are advisory; a function that tries a hidden
write is refused by PostgreSQL with SQLSTATE 25006. Every execution success,
refusal (including authorization) and failure is recorded before an answer;
audit failure returns no rows. Audit contains bounded SQL/name, status, guard
and count, never result rows or raw database error details (which could quote
data or parameter values). It cannot record during a total database outage and
therefore fails closed. Error details remain available in the operator's answer.

Run `cargo run -p bilibi-user --example database-queries-walkthrough` against a
**disposable** migrated database with `DATABASE_URL` and
`BILIBI_DISPOSABLE_QUERY_DEMO=yes`. This opt-in manual fixture prints CRUD,
concurrent slug creation, stale refusal, owner/tenant isolation, parameters,
column preservation, pagination, SQL/DB refusals, timeout, audit rollback,
private-result exclusion and a session advisory lock released when the command
ends (it fails otherwise); it is not a unit-test suite. It explicitly makes
fixture tenant 1 the operator, grants fixture capabilities and installs private
fixture functions/triggers. Never run it against normal data.

The operator's saved-query screens live at `/admin/system/database-queries` (and `/{slug}`, with `/_new` for creation). They compose the shared list, form, confirmation and FlexTable components in `src/query_ui`. The list's column labels come from the detail's `query_ui::fields`. In the browser, SQL text stays on the detail page.

The editor keeps SQL, name, description and named parameter values in its mounted state. Run executes the current draft. Result sorting, rows-per-page, Back and page navigation retain that draft. A full reload loads saved SQL. Each time you open a query whose SQL was saved through AI Connect, the editor shows the account, save time and client label when available, and waits for you to click **Run**. A metadata-only save keeps the SQL origin and a duplicate inherits it. The origin is stored with the query and survives audit log expiry. Saving changed SQL in the browser records the browser as the new origin, so opening the query again can run it automatically. The result pager of a saved query reflects `page` and `page_size` in the URL. Periodic refresh leaves SQL results as they are. Result values are escaped text.

The query editor uses the shared page header for its title, description and Back link. Query name and description use shared form fields; Discard, Save and saved-query actions sit in the form action row. Migration `core-user-014-drop-query-prompt` removes the unused prompt column while preserving saved queries and their SQL.

The [Base Step-up provider contract](../../base/step_up/README.md#provider) owns method registration, challenge starts and lifecycle hooks. Core User registers TOTP beside Extensions. With one method the existing routes retain their original flow. Reset (including the server command) reads enrollment across all methods in the owner's transaction, removes all factor state, revokes challenges, disconnects delegated credentials and signs out the target. Membership removal revokes only that tenant's sessions and keeps shared factor enrollment. Password changes, resets and Person reassignment use `Sessions::revoke`; they retain enrollment while ending registered delegated credentials. Every provider and credential-owner change shares the owner's mutation transaction and audit trace. Sign-in admission is described under [Sign-in admission](#sign-in-admission).

Saved notification, pin and database-query icons use the bare names in the [UI icon contract](../../base/ui/README.md#icons). Migration `core-user-019-bare-icon-names` removes the former CSS prefix from existing values and maps the duplicate impersonation name to `impersonate`. Unknown stored names render the shared neutral placeholder and warn once. Migration `core-user-021-database-table-pin-icons` sets the `database` icon on stored database table pins that had none.

## Desks

**A desk is the access gate to a workplace; capabilities decide what the person can do there.** Every desk is explicit (`user_desks`, keyed by `(tenant_id, user_id, company_id)`) unless the staff account holds an explicit **All desks** grant (`users.all_desks = true`, migration `core-user-056-all-desks`, default `false`, no backfill). Contacts play no part in that row, and assigning a desk does not create one. SSO and SCIM still provision a Person with a new account; that Person is not the desk key ([SSO](sso.md), [SCIM](scim.md)). Giving or removing a desk needs `admin.user.desk.manage` (a tenant-setup capability under [ADR 36](../../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md), held by `tenant_owner`, `tenant_admin` and `user_editor`) and reach over that company (`bilibi_company::authorize_target` with the same desk key: the current desk company, or any company with `admin.company.tenant-wide.manage`). Turning **All desks** on or off (`core.user.desk.all.set`, toggled on `/users/{id}`) requires both `admin.user.desk.manage` and `admin.company.tenant-wide.manage`; tenant setup cannot turn it on or off. Turning it off requires an explicit desk at a live operating company, revokes provider-sourced roles outside the remaining desks, and, when that takes away access, ends the user's sessions. If the holder turns off their own grant, the sign-in they used stays open (a browser session, or an AI connection) and can fall back to a remaining desk; their other sessions and AI connections end. Nobody can turn it off for either account while viewing as someone else, when that would take access away. The desk key is the company target proof, so managing desks never needs `admin.company.update` and never lets a desk manager edit the company's records. The contributed Staff role holds neither `admin.user.desk.manage` nor `admin.company.tenant-wide.manage`, so staff never give or take a desk. Someone who holds both can assign themselves, audited in the same way as any assignment. Giving a desk that is already held, or removing one that is not, is refused with that reason at preview and commit, because a write that changes nothing cannot commit.

Use `/users` (`admin.user.list`) to see each staff account's workplaces and `/users/{id}` (`admin.user.view`) to open its record. When the tenant has multiple writable operating companies, the Users header offers **Add desks** to managers who can assign desks in at least one of them. The action can assign desks to multiple staff accounts in one atomic plan. To remove a desk, use the user record or the company's **Desks** panel.

`core.user.desk.list` lists staff by explicit desk, with a row without a company for staff with no assignments. Rows for grant holders carry `all_desks: true`. Filtering by an unarchived operating company also includes grant holders without an assignment there, with a null company on those rows. Search accepts names, email addresses, company names and **All desks**. The operation needs `admin.user.view` and is a tenant-setup read, so an operator can call it with `tenant_id`.

`core.user.desk.set` is the one reviewed operation behind **Desks** on company and user records and `/users`, and takes `company_id`, `user_id` and `assigned`. Preview checks `admin.user.desk.manage`, reach over the company and a live staff account; commit repeats those checks and locks the company and account before writing a `user.desk` Change. In one plan, `company_id` may be `{"$ref":"N.id"}` to the company an earlier step creates: the preview refuses a removal and requires tenant-wide company reach (a new company is never the caller's current one) beside the desk permission, checks the account without the company, and the saved plan checks the company itself. The commit returns the readback (`user_id`, `company_id`, `company_name`, `assigned`) and the `path` of the User page (`/users/{id}`). An archived company takes no new desk, on this or any other path (a new account's first desk, provider provisioning), and its existing desks can still be removed, so access to it only narrows. Customer accounts never acquire staff access. The last desk of a staff member cannot be removed unless **All desks** is on: both the preview and the commit refuse with `Assign another desk before removing this one.`, so give the person another eligible desk first. Nobody removes their own desk: preview and commit refuse with `You cannot remove your own desk. Ask your administrator.`

Set `if_missing: true` with `assigned: true` to assign a desk only to an active staff account that still has no desk. This also requires `admin.user.list`. At commit, the write locks the account and any linked Person before rechecking eligibility. If an account in the plan is no longer eligible, the whole plan stops.

Both the company and user **Desks** panels (**+ Desks** / **Add desks**) add one or several assignments through the same `core.user.desk.set` operation in one atomic plan, bounded by the configured plan limit. The **Add desks** modal searches staff or companies with a server-backed `MultiSelect`: on a company, it matches the account name and sign-in email of each live staff account and excludes staff who already hold a desk there. Your own first desk is the same operation, on a page and through AI Connect, under the same permissions. It changes the workplace the request was approved with, so the plan accepts exactly that change and nothing else (`WriteHandler::begins_caller_workplace`), and it must be the plan's only step: in **Add desks** it is the only selection. A staff account dragged from another tile onto the company panel opens the same **Add desks** review with that staff member chosen (`user.company_desks`, one account at a time); the panel refuses a drop that names someone without `admin.user.desk.manage` or reach over the company, an unaccepted invitation, or an account that already has a desk there, and says why.

**Staff always get a desk.** `desks::ensure_desk_in` applies this rule inside the caller's transaction when an invitation is accepted, a customer tenant's first owner is set up, or an operator adds their own owner membership or joins as staff while creating a tenant. Bootstrap settlement and installation-owner recovery seat the company named on the receipt (`desks::ensure_desk_at`). The [bootstrap administrator](#bootstrap-administrator-srcbootstraprs) contract says when that seats the receipt and when a refusal leaves it unsettled. SSO and SCIM seat the new account with `desks::provision_in` at the provider's company in that same transaction. `Ok` from `ensure_desk_in` means the account holds a live desk (already, or assigned now). When no writable operating company can take one, `ensure_desk_in` refuses and the caller does not record the account as seated: invitation acceptance does not commit. Unlinking or changing a contact leaves the account's desks untouched. Desk counts and rows cover desks at a live company of a non-deleted staff account. Migration `core-user-053-user-keyed-desks` moves existing person-keyed desks to every non-deleted staff account linked to that contact without backfilling accounts that have none. The company Access panel counts the staff at that company, and the Tenants list (the platform operator) shows a Desks count column: counts only, never names. A staff member who signs in or switches tenants with no desk lands on the home page (`/dashboard`), even when a saved landing choice is set, where they see the [missing-desk error](#missing-desks).

Core User binds Company's `WorkAccess` provider at boot (`desks::holds_desk` and `desks::holds_all_desks`, intersecting target and operator while impersonating). The switcher, every session choice check and every company-scoped read/write (`authorize_work_target`, `work_companies`) use that same desk proof. Archiving a company keeps its desks and sessions, and the company becomes read-only ([Core Company: Archived companies](../company/README.md#archived-companies)). The roles its sign-in provider gave stay with people who have a desk there; anyone without one loses them in the same transaction. Company sign-in policy still applies to it. Company-record changes follow their own reach rules ([Core Company](../company/README.md#capabilities-and-reach), [ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#company-records)); extra desks do not widen them.

Removing an assignment preserves the staff member’s access while **All desks** still covers that company. If the member loses access, Bilibi clears that remembered desk choice, removes the company’s provider-sourced roles, and ends the member’s sessions and AI connections in the same transaction. Clearing the remembered choice records a `user.desk_choice` audit change. Provider-authorized SCIM updates and deactivation remain available without the desk.

Removing a desk, removing a membership, or erasing an account can take away the last explicit staff desk that [kept a linked company eligible for work](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md#desk-is-the-access-gate-for-company-scoped-work). If the workplace closes, Bilibi clears it as a remembered choice for **All desks** staff and removes any roles they received from its identity provider, including at archived workplaces. Staff who lose those roles also lose their sessions and AI connections across the tenant. When the person performing the removal loses such a role, Bilibi keeps the sign-in they used and ends their other sessions and AI connections. Bilibi refuses the removal while that person is viewing as someone else if the revocation would affect either account in the view.

### Missing desks

Users shows **No desk** on deskless active membership rows for readers. Desk managers see an error badge on rows that qualify for repair. With `admin.user.list` and `admin.user.desk.manage`, Users also shows a tenant-wide error count and offers **Needs attention → Without a desk**. **Show these users** sets that filter. The filter and the count use the staff picker's active-account rules. An account with **All desks** or a desk in a live operating company (archived included) is not counted as missing a desk.

- **Open Users** in the default Home dashboard's **Missing desks** section opens the filtered list. The section displays the same count to users with both grants and hides the alert at zero.
- **Add desk** on a Users row or in the user record's unfiltered **Desks** panel uses the current writable operating company, falling back to the writable primary company. The action requires desk-management reach there. Use the desk picker to choose another company within reach.
- The Users alert offers a batch from the current page, taking eligible rows in display order up to `agent_api.plan_max_operations`. If your own account is among the eligible rows, the alert offers **Add my desk** by itself first. The click is tied to the company and accounts offered by the rendered button, and Users refreshes after the plan.
- Staff with no current workplace see an error on Home and Profile. **Add a desk** opens their user record when they can manage desks and view users, or the Users list when they can manage desks and list users. Otherwise the error directs them to their administrator.
