# Two sites

Bilibi serves one staff router and, when `PUBLIC_ORIGIN` and `PUBLIC_BIND_ADDR` are set, one public router from separate listeners ([ADR 34](../../docs/architecture/decisions/34-two-sites-listener-boundary.md)). The listener selects the site; the staff router also requires the exact `Host` of `APP_ORIGIN`, and the public router a hostname of a workspace's public site that is on (`base/public`'s `Public::resolve`, at `PUBLIC_ORIGIN`'s port); another host gets a bare 404. Staff credentials, pages, downloads, `/live`, `/api/v1`, `/mcp`, OAuth, `/.well-known` and SCIM exist only on the staff listener. Public pages and token links (`base/public`), the customer portal, `/visitor/v1` and `/webhooks` exist only on the public listener. The hostname names the tenant: a public page, link, portal page, customer or visitor session of one tenant is nobody on another tenant's hostname. On the public listener every hostname lookup that is not answered from the last five seconds first spends its sender's lookup budget, on every path, so made-up hostnames are bounded before they reach the database; the listener budget follows the lookup. Omit both public settings to serve only the staff site.

# Health address

`GET /health` (`src/health.rs`) is for an outside uptime check. It is on both listeners, needs no sign-in, and answers `200 {"status":"ok"}` when Bilibi reaches its database within three seconds, else `503 {"status":"unavailable"}`. It says nothing else, because anyone may ask. Perf does not record it.

# Units of work

**Web is the host: it opens one unit of work (`Db`) per request, live event, agent call, webhook, download and command, and hands it down; nothing below it reaches the pool (ADR 38, `apps/base/database/README.md`).**

- A page, download, link or action gets it as `request.db`; a live page gets one per event, refresh or wake, ended before the answer is written to the socket.
- A door check that runs before the route (the public site's lookup and budget, trusted proxies, the agent rate gate) uses a short unit of its own that ends before the request's begins. Error pages read branding on a fresh unit after the handler's has ended.
- A webhook handler runs on its delivery's unit with its panic caught there (`Db::isolated`), never in a task of its own; the body is read with no connection held.
- Opening a page, and a live page mounting, moving or refreshing itself, is one page load: it runs inside `bilibi_database::page_load::during`, so each access question is asked once ([the rule](../base/authz/README.md#one-page-load-asks-once)). A live action, a posted form, a download and every agent or webhook call run outside it.
- The visitor socket opens a short unit for each check and each channel call, never one for the socket's life.
- Commands (`migrate`, `seed`, `create-owner`, ...) open one unit; the server then hands the pool to Queue, Schedule, Residents and Perf, and each Software loop gets its own unit.

# Sign-in

On a new local app maker database, the launcher uses the application folder name for the company and tenant. Set `BILIBI_DEV_COMPANY` before the first start to choose another name. The administrator signs in as `admin@example.test` with the initial password `bilibi-dev`. This launch skips development samples. A standalone Platform checkout still uses the development seed. Existing bootstrap receipts keep their accounts and passwords.

The host's `/` and `/login` forms continue to `/login/challenge` when [Core User's sign-in policy](../core/user/README.md#sign-in-admission) requires 2FA. Only the sign-in card looks up the installation owner's company and shows it directly below the wordmark.

The pending credential uses a separate HttpOnly, SameSite=Lax cookie scoped to `/login/challenge` so a provider redirect can reach the challenge. It never becomes `__Host-bilibi_session`. GET reads enrolled methods only. POST checks Origin and the pending CSRF before starting a challenge, verifying a code or cancelling. Admission replaces it with a fresh `__Host-bilibi_session` cookie (`Secure`, `Path=/`, no `Domain`) and follows the account's normal landing page; expiry returns to sign-in. The anonymous shared card has no shell or live transport.

`bilibi_return` is the page to open after sign-in (HttpOnly, SameSite=Lax, ten minutes). A GET of a guarded page without a live session stores its same-origin path, and whoever signs in next is sent there, including after the earlier session expired or was swept. A discovered page or download is followed only when that person may open it (`routes::may_resume`); otherwise they get their landing page, or `/dashboard`. Sign-out clears the cookie and sets `bilibi_signed_out` (HttpOnly, SameSite=Lax, ten minutes; the next sign-in clears it sooner): meanwhile a page another tab or Back asks for is not stored, except a link made for whoever signs in next: an invitation (`/accept/{token}`) or an app's connection request (`/oauth/device`, `/oauth/authorize`). After those ten minutes an emailed or opened link is stored again.

`POST /accept/{token}` for a new sign-in saves the password and signs the person in through `UserService::login`, then lands on that home, ignoring `bilibi_return` and `bilibi_tenant_entry`. A required second factor continues at `/login/challenge` without asking for the password again. When sign-in cannot finish (company sign-in, or any other refusal), the sign-in card is shown with the invited email filled in and the reason in `#login-notice`. An existing sign-in still joins the current session and is offered the workspace.

People joining from one office share a separate allowance for first passwords. After Core User verifies the invitation and the form passes validation, each server admits one attempt per link across all senders and up to `user.invitation.per_sender_per_minute` attempts per sender (default 30) each minute. The host counts the invitation ID and checks it first so duplicate submissions cannot spend other people's places. Both checks precede password hashing. A 429 leaves the invitation open and shows when to retry above the form. Sign-in, recovery and requests for a replacement link keep their existing limits.

Target-bound tenant reauthentication uses the short-lived HttpOnly, SameSite=Strict `bilibi_tenant_entry` cookie. A tenant-SSO session selecting another tenant returns to `/login`; password POST calls `login_to_tenant` with that exact target, while the target's SSO start already names its connection. Pending factor completion preserves the authority chosen at admission. Only after the new session is admitted does Web retire the old session and clear the target cookie. **Cancel workspace switch** clears the target and returns to the still-valid old session. Web honours the cookie only while the browser still holds a signed-in session; otherwise `/login` ignores and clears it, so a stale target never steers an ordinary sign-in. The cookie selects no account and grants nothing: Core User still proves the password or target provider, membership and target policy. See [ADR 21](../../docs/architecture/decisions/21-one-sign-in-several-tenant-memberships.md).

The optional external credential adapter uses `GET /login/sso/{provider}/start`, `GET /login/sso/callback`, and signed `POST /login/sso/backchannel/{provider}`. These are identity lifecycle routes, not per-provider endpoints. Core User owns the provider-neutral registry and every decision; the host owns session checks, a separate browser-binding cookie, the protocol callback response and normal admission cookies. Back-channel delivery uses signed protocol proof instead of browser Origin/CSRF. See [company sign-in](../core/user/sso.md). Start links use top-level navigation so CSP stays unchanged. State and nonce bind the callback to its initiating browser; starts and callbacks count in the sign-in limiter and back-channel deliveries in the machine one, each under `agent_access.oauth_requests_per_minute` (see per-sender limiters below). Expired flow records and their encrypted material are removed in bounded batches on the next start for that connection, and ended external-session records, expired proofs, challenges and logout replays on the next write of their kind. Callback responses are not cached and send no referrer.

## Sign-in email confirmation

`GET /verify-email/{token}` (`src/verify_email.rs`) reads the link status and shows the confirmation card or the current result. Its same-origin POST confirms the address. Both work signed out and share a per-sender budget for this route, set by `user.sign_in.per_sender_per_minute`. An unavailable link returns 404 with a link to Profile. The route follows the credential link handling described below.

# SCIM provisioning

The host exposes the provider-neutral identity lifecycle adapter at `/scim/v2/{provider}/{resource}[/{id}]`, delegating bearer proof, company isolation and all provisioning decisions to Core User. Responses use SCIM JSON, bounded request bodies and the existing per-sender OAuth throttle. Credentials and bodies are never logged. See [Core User SCIM](../core/user/scim.md). These routes are independent of browser cookies and agent tokens; discovered pages cannot shadow `/scim`.

# Discovered pages

Register HTTP pages with `Contribution::new(ROUTES, ...)` from
`bilibi_module_registry::contributions`. The named service must resolve to
`bilibi_ui::page::PageService<bilibi_tenancy::Scope, bilibi_database::Error>`,
wrapping an owner implementation of `Page<Scope, Error>`. The generic UI contract
imports no identity/database crate. Pages that call operation contracts live above
Agent API, as Core Tenant does for `/tenancy/tenants`.
Company's adapter in `apps/core/company/src/web.rs` is the current example.
Do not add module page paths or business dispatch switches to the host router.

`src/routes.rs` binds every discovered route at boot. Missing/wrong service
adapters, malformed paths, host-path shadows, renamed shared parameters and
ambiguous intersecting patterns fail startup. Literal children such as
`/companies/legal-entity-types` take precedence over `/companies/{id}`. Parameter
names must agree at shared nodes across HTTP methods. Paths use whole-segment
`{name}` parameters; catchalls and optional/embedded parameters are unsupported.
The registry also rejects identical patterns with different parameter names.

When a page's path changes, keep the old one working with a `Moved`
contribution (`MOVED`) from the owning module.
→ `/contacts*`, not a host route or a redirect in the owner's page: Web binds it
at boot under the same shadow and ambiguity rules, requires `to` to be a GET
page's exact pattern, and answers GET with a 308 that keeps the parameter
segments and the query string. It checks no access; the destination does.

Access is checked before the owner renders: SignedIn, Capability(key),
AnyOf(keys), Operator, OperatorCapability(key), Owner, or StepUp { operation, inner }. AnyOf opens a combined page for an account that holds any one of its keys (a menu leaf's `Requirement::AnyOf` is the matching link): boot refuses an empty, blank or repeated key and an undeclared one, a direct deny removes only its own key, and the owner still enforces each section and write with `Capability`. Operator requires the persisted Tenancy
proof, never a tenant-ID convention or an admin grant. OperatorCapability
requires both proof and capability; direct denials still win. Browser GETs
without a valid session redirect to login. Authenticated refusals return 403.

**Portal pages** ([ADR 16](../../docs/architecture/decisions/16-customer-accounts-and-portal.md), `src/portal.rs`). `Portal(key)` opens a page, download or `EmbedContext::Portal` embed to a customer holding portal capability `key`. Existing routes live under `/portal/`, are never framed, and are bound only to the public listener, so staff page search, the shell and the staff live socket never list one. The public listener reads only `__Host-bilibi_customer`; the staff listener reads only `__Host-bilibi_session`. A session resolves only for the account kind its cookie serves (`Sessions::check` staff, `check_portal` customer). The owner uses `PageService<PortalScope, Error>` for pages and the [portal download service](#downloads) for files. The host wraps the page in the portal layout (`bilibi_ui::PortalLayout`): the portal site's title (Core Portal; the tenant's name while it has no site), the portal menu (`Menu::visible_portal_tree` against the customer's effective capabilities, less the items a Core Portal [menu visibility check](../core/portal/README.md#menu-visibility-checks) hides) and the account's links. `GET /portal/live` is the portal's live socket (`live::run::<portal::Portal>`, `docs/live-pages.md`). `POST /portal/sign-out` ends the customer's own session and clears the customer cookie. A GET with no customer session goes to `/portal/sign-in`; a staff cookie is ignored on this listener. A signed-in customer's page that answers `Error::NotFound`, and a `/portal` address no route matches (the public router's fallback, `portal_outcome::unrouted`), draw the 404 card inside the portal layout with its menu and no item marked current, unless the customer still owes an onboarding step, which sends them to its gate page first; the fallback keeps the bare 404 for a framed request and for a customer without `portal.account.view`, which it checks without a decision log row. A failed portal page otherwise names the portal site in its card and title; its way back is `/portal` for a customer with a session and `/portal/sign-in` for anyone else. On the staff listener every `/portal` address answers 404 with a Customer portal card: inside the shell with a link to the workspace for a signed-in staff person (`page_outcome::portal_address`), and a standalone card with a link to sign in otherwise. A portal page that still owes step-up keeps its address and layout while the portal's own prompt (`/portal/account/two-factor/confirm`, or `/portal/account/two-factor/setup` for a customer with none) floats over placeholders; a download, a write and an embed are refused with 403. The same holds when a portal owner's facade answers `Error::StepUpRequired` during a GET render or a live event. A destination outside `/portal/` is never followed. A signed-in customer who owes a contributed onboarding step is sent to its gate page before any portal page, download or live mount renders; the contract is in [Core Portal](../core/portal/README.md#pre-route-onboarding-gates). Boot refuses the wrong shapes listed in `apps/base/module_registry/README.md`; `examples/portal-reference.rs --refusals` shows each.

**Portal credential pages** (`src/portal_auth.rs`). Each is on the public site whose hostname names the tenant and brands the card (`PortalCard` around a `PortalForm`); no path carries a site address. A site with its portal off answers the "not open" card; a hostname with no site that is on never reaches these pages. While a site is off, its signed-in customers' portal pages, downloads and live socket answer 404 too.

| Path | Does |
| --- | --- |
| `/portal/sign-in` | `UserService::portal_login` among that tenant's customers; throttled per sender like `/login` |
| `/portal/forgot` | `request_portal_password_reset`; one answer whether or not the address is a customer |
| `/portal/reset/{token}` | `portal_reset_password`, then back to sign-in |
| `/portal/accept/{token}` | Core Portal redeems the invitation, then the customer is signed in through `portal_login` (or sent to sign-in when a second step is required) |
| `/portal/sign-in/challenge` | The second sign-in step for a tenant that turned on `core.user.portal_sign_in`: the pending sign-in's `__Host-` cookie, start or resend a challenge, verify the code, cancel |
| `/portal/register` | Core Portal takes a request for an account (404 unless the site takes them). The same answer for known and unknown addresses tells the requester to check their inbox for a confirmation link or contact the company. Core Portal's shared registration limits apply independently of the recovery budget. |
| `/portal/verify/{token}` | A button that confirms the request's address (the GET alone confirms nothing) |

- Sign-in (the form, or accepting an invitation) alone sets `__Host-bilibi_customer`: `HttpOnly`, `SameSite=Lax`, `Secure`, `Path=/`, no `Domain`, `Max-Age` one day, holding the fresh token each sign-in issues.
- One public hostname holds one customer session. Signing in again on that hostname ends the previous session if it belongs to that hostname's tenant. Each tenant's hostname has its own cookie, so one browser can be signed in to two tenants' portals at once.
- Emailed links (invitations, account-request confirmations, password resets) use the tenant's primary hostname (`Public::origin`), or for a reset the hostname the customer asked from.
- A tenant that requires a second step for `core.user.portal_sign_in` sends the customer to the challenge page above after the password; the shared challenge card (`SignInChallengePage::at`) posts there.
- Recovery is throttled per sender before any password work: forgotten-password and reset requests, staff and portal together, and portal requests for an account, are limited by `user.recovery.per_sender_per_minute` (default 5); over it, the form answers 429 with a message that names no account.
- **Per-sender limiters** (`src/api.rs`, `Edge::admit_person`, `Edge::admit_join` and `Edge::admit_machine`): sign-in (staff and portal), invitation acceptance, recovery and SSO start and callback count in one limiter; OAuth registration, device and token, `/mcp`, SCIM and the SSO back-channel count in another, so machine traffic never crowds out a person's key. Each counts up to 65,536 senders a minute. A sender is its IPv4 address or the /64 network of its IPv6 address (`api::sender_key`), as on the visitor edge and the gate, so one subscriber cannot take a fresh budget per address. Throttled `admit_person` and `admit_join` requests fold into per-minute guest `user.sign_in.refused` counts with the kind and count, and unauthenticated host SCIM refusals (429, 415, 413, 400) fold into per-minute guest `user.scim.refused` counts. `examples/sign-in-throttle-walkthrough.rs` sends device requests from 4,200 addresses in one minute and still reaches the password check from a new one, and shows a /64 sharing one sign-in and one recovery budget.
- **Credential links**: each owner contributes its bearer route pattern through `bilibi_module_registry::contributions::CREDENTIAL_PATHS`; a contributed route with `{token}` and no same-module declaration fails boot. Core User owns password reset, email confirmation and staff invitation links, Core Portal owns customer invitation and registration verification links, Base Artifacts owns its signed PDF render link, and a Domain owns its own links such as a customer's `/survey/{token}` response. The debug error report redacts the token, the link's query values and any credential link in `Referer`. The HTTP failure log never holds the token: a database or pool failure records its route pattern, trace ID and [redacted classification](../base/database/README.md), and any other server fault records the error. Credential pages send `Referrer-Policy: strict-origin`, so a following request carries only this origin (not `no-referrer`, which makes the browser post the page's own form with `Origin: null`); a route's stricter policy still wins. The cards also send `Cache-Control: no-store`.

The top-bar search (`src/page_search.rs`) lists a GET page whose path has no parameter when the person may open it, judged as the menu judges (display only; the route checks again when opened), and only when it has a name: `Page::title` for its operation, else its menu row. A page with neither is not found. A route that only redirects is listed under its title when the person may also open where it leads, so an old address kept working by a redirect returns no title. A page that declares `Page::description` (the line under its title, one `const` shared with its `Header`) is also found by the words in it, and a page may declare `Page::keywords` for common task phrases (`"change password"`, `"log a call"`, `"exchange rate"`) without adding them to the visible row. A line that names the installation is declared without the name, which each installation sets. Every listed page whose line is the same on each visit declares it: `examples/page-search-descriptions.rs` opens each listed page, checks its description, and proves common-task queries find their target pages. A page can also [declare searchable sections](../base/menu/README.md#make-a-page-section-searchable). The dialog's records are the `shell.search.records` shell embed (Base Search), which the shell renders into the dialog. See [live shell panels](../../docs/live-pages.md) for how the socket mounts it.

The agent search uses the same visible pages and sections as the top bar. Both match names and locations (including singular/plural endings such as `company` for Companies and `currency` for Currencies), drop filler words in multi-word queries (`a`, `an`, `the`, `my`, `to`, `for`, `of`, `in`, `on`, `up`), match all words across a page's names, location, `Page::keywords` and help line, and fall back to close spellings such as `combbox` for Combobox. Among pages, and then among account pages, direct name matches appear before keyword, cross-field and help-line matches; close spellings come last.

Step-up (`apps/base/step_up/README.md`) is the same on every surface:

- `StepUp { operation, inner }` checks `inner`, then `StepUp::require` for the declared `operation`. A GET that owes a check keeps its address and shell and mounts the 2FA prompt (the method choice when several are enrolled, or the provider's compact setup card when none is enrolled) in `StepUpGate`; the protected owner is not rendered. After proof, the live socket mounts the requested page in place. The shared `[data-step-up-setup]` trigger (`step_up_setup` on `/live` and `/portal/live`, refused while impersonating) opens setup from an inline `StepUpCode`. Any other HTTP method, an embed or a panel is refused with 403. Boot refuses a step-up of another step-up or of an undeclared operation. Menus and tile pickers check only `inner`.
- A live socket on a protected page rereads the window on each event and 15 s refresh without extending it. Once the window has run out, the socket reloads its address so the HTTP guard asks again.
- A protected action does not leave the form. The page renders `StepUpCode` when `StepUp::inline_prompt` is not hidden, presents `step_up_code` with `present_inline`, and calls `require` on that request. It keeps the other values and shows `inline_refusal` when the code is refused or the window ran out between render and submit. It does not return `Error::StepUpRequired` to the host, except for a [Workflow approval whose proof does not fit the boxes](../base/workflow/README.md#deciding-with-2fa). A GET render that owes a check still uses the prompt above. A live event that still returns that error opens the same prompt and acts on nothing.
- `/api/v1` commit and the MCP `commit` tool take an optional `step_up_code` and answer `step_up_required` (`bilibi_step_up::refusal`, augmented with `confirm_id`, `confirm_url` and `status_operation` when step-up can be confirmed in Bilibi): 403 on the API, an `isError` result on MCP.
- Base System supplies the live enforcement policy from the saved `instance.role`: Dev skips ordinary checks; role changes and other `.always()` operations always require a fresh 2FA check (a code typed for it, or one unused check from the last five minutes).

A live page or panel event runs under the page-write permit its service declared (`PageWrites`, `base/agent_api.pages`): the host wraps the owner's `update` in `bilibi_database::page_write::during`, so a business transaction the declaration does not cover is refused before it writes. Refresh and params carry no permit. Contract: `apps/base/agent_api/README.md` (Page writes declaration and check).

`POST /session/company` is the top bar's **Switch desk** form (`bilibi_ui::company_bar`, `src/shell.rs` `choose_company`): an ordinary form with the session's CSRF secret, the chosen desk and the address to return to, which must be a path on this site. After a successful selection, the browser returns to that address under the resulting workplace. An unavailable desk shows a message at the return address. The shell shows `Scope::current_company()` in the top bar; the choices come from `PartyProofs::reachable_organisations`. See the [Core User desk selection contract](../core/user/README.md#current-company).

`POST /session/tenant` is the top bar's tenant switcher, shown only with more than one live membership (`bilibi_ui::tenant_bar`, `src/shell.rs` `choose_tenant`). Choosing a tenant submits immediately with the active page address. Core User proves the membership and authentication authority. Portable authority can rotate normally, subject to the target's factor or company sign-in; tenant-SSO authority entering another tenant is sent through target-bound password or that target's SSO. The old session ends only once the new one is admitted. After switching, the browser stays on the active page when it is a non-parameterized workspace page admitted for the new tenant (without carrying query parameters or record IDs across tenants), and otherwise navigates cleanly to `/dashboard`. Other open live tabs of the old session resolve their own active page against the new tenant the same way; non-live static tabs navigate to `/dashboard`. Contract: [Core User README](../core/user/README.md).

Other methods also require the configured Origin and, for an authenticated
scope, `X-CSRF-Token`. The secret rotates when the session switches identity
(impersonation), so a request from a page rendered before the switch is refused;
the live socket likewise binds the identity, the secret and the current company it was opened under (`live::Identity`) and reloads its page, without acting, once they differ. The company is the one the page was rendered under: stamped as `data-company-id` on the shell root and sent by `live.js` as the `company` query of `/live`, so a reconnect after the session switched company reloads the page rather than re-rendering under a stale top bar. Owners must reauthorize mutations inside their transaction.
The adapter receives the operation, proven optional scope, path/query values,
bounded request body and presentation flag. HTML escaping belongs to the owner.
An authenticated page uses the workspace shell by default. A page operation may return `PageChrome::StandaloneReview`; Web then keeps the same guarded live transport, CSRF and session binding but wraps it in [Base UI’s credential-style review layout](../base/ui/README.md#signed-in-standalone-reviews). Core Agent Access uses this for OAuth consent and `/ai/confirm/{confirm}`.

Nothing on the staff site is anonymous: an anonymous page is a `base/public` page on the public site (see Public pages and links).

Framing comes from `Sec-Fetch-Dest: iframe` (or `frame`) on each HTTP navigation,
never a cookie, account setting or query parameter. A route with `framed: false`
returns 403 inside a frame. Allowed pages use Base UI's `Framed` template; no shell, menu or bell is loaded.
CSP permits same-origin frames. The frame flag grants no authority. The legacy
socket carries a cosmetic framing hint so mounts and refreshes keep that layout;
it rechecks route access and framing eligibility on mount/events/refreshes.

# Downloads

Modules declare file routes (a source document, a return's CSV, a stored PDF, the auditor ZIP) with
`Contribution::new(DOWNLOADS, …, &Download { path, service, operation, access })`
from `bilibi_module_registry::contributions`. The host also serves Media's signed asset stream through `media.rs`.

- Staff download services use `bilibi_ui::download::DownloadService<Scope, Error>`. The owner's `serve` returns a `FileBody` with bytes, media type, filename and disposition. See `apps/web/examples/download-reference.rs`.
- Portal download services use `DownloadService<PortalScope, Error>` for generated files. For a stored attachment, return an authorized Media stream through `DownloadService<PortalScope, Error, bilibi_media::FileStream>`. The public listener sends the whole file under Media's private delivery rules and frees its stream slot when delivery ends or the client disconnects.

Downloads are GET only, share the page routes' path rules and pattern space
(an intersecting page or host path fails boot), and never anonymous: access
is proven on every request exactly as for a page, so an anonymous browser is
sent to sign in and a revoked grant refuses the next click with 403, and the
owner's facade is expected to authorize once more. A successful download
counts as session activity. For a generated file, `FileBody::headers` supplies the content type (a `text/*` type gets UTF-8), an
RFC 6266 `content-disposition` with an ASCII fallback and `filename*`,
`cache-control: private, no-store`, `nosniff`, and a policy that forbids
scripts (sandboxing an attachment) and foreign framing. A capability refusal at
admission renders a 403 card inside the shell for a signed-in browser
(`page_outcome::admission_error`), naming the download action and tenant
permission; any other forbidden or missing file is a bare 403 or 404 (the error
layer renders a standalone page for a browser) with no missing-record redirect
or shell. An owner maps a temporary capacity refusal such as Media `Busy` to `bilibi_database::Error::Busy`: the host answers 503 with `Retry-After: 1` and a busy card for browser navigation. `download-reference` demonstrates the outcome at `/reference/exports/busy/csv`. An owner that refuses for a reason the person can act on returns `Error::Refused` with one sentence that says what is wrong and what to do: the host answers 400, and a browser sees that sentence on a **Download not available** card inside the shell (`page_outcome::refused_download`), never a status's generic words. The card leads back to the workspace unless the owner's `Download::refusal_way_back` names its own link, such as the settings page that offers the download. The ChatGPT plugin on an installation without an HTTPS address is the specimen (`core/agent`).

`PageBody.live` enables the browser socket adapter for owners implementing
`Page::mount` and `LiveState`. See `docs/live-pages.md` for module-owned state,
targeted panels, URL changes and guarded subscriptions. HTTP-only adapters should
return `live: false`. F6 owns queued events and retained fragment/iframe lifecycle.

A subscription's `Change` wakes only the sockets of its tenant (and of its recipient, when it names one): the host drops any other where the socket hears it, before a session guard or a capability check runs, and merges the wakes waiting for one page or panel into one refresh. A wake or 15-second refresh that renders what the browser already holds sends nothing and does not draw the shell, and a tab out of view is not refreshed on the timer. The host also pings every live socket, staff and portal, so a proxy never closes a quiet page as idle, and closes one that stops answering (`KEEPALIVE`, `SILENCE` in `src/live.rs`; timings in `docs/live-pages.md`, Keep-alive). `apps/web/examples/live-wake-walkthrough.rs` is the running proof of both (`docs/live-pages.md`, running reference specimen).

# Public pages and links (`src/public.rs`)

**Anything anonymous on the public site is a [`base/public`](../base/public/README.md) contribution: a `PUBLIC_PAGES` page, a `PUBLIC_ACTIONS` action or a `PUBLIC_LINKS` token link.** The host binds them on the public router only, in the same pattern space as the portal's routes and the host paths, and refuses an overlap at boot.

- **Order on every request.** The lookup budget (`Public::resolve_from`, a database lookup of the hostname), then the listener budget (`Public::admit`, every request of one sender to the public site except a POST to a registered signed webhook), then the route's own budget, then a framed request is refused, then the owner is called with `PublicScope` for the listener's tenant. Over either budget the answer is `429 Too many requests`; the owner never sees the sender. A page or action whose path has a [`PublicAllowance`](../base/public/README.md#embedding-and-an-external-thank-you) is the exception: its owner's `framing` is asked before the framing check, and a framed request goes on only when that names an https embed origin.
- **Pages** render the owner's HTML in the shared document, without shell or live socket. On a page whose action at the same path sets `Checks::challenge`, while the tenant asks for a bot check, the content-security policy also allows the active challenge provider's origins (`Public::content_policy`); otherwise the host's usual policy stands. A page with a [`PublicAllowance`](../base/public/README.md#embedding-and-an-external-thank-you) is served in a frame only for the https origins it names, and its `frame-ancestors` and `form-action` replace the usual ones. **Links** answer with the owner's `Reply` and the headers `Reply::headers` decides; every refusal of a link, and a framed request, is one bare `404 Not found` (an allowance covers a page and its action, never a link). A server fault is a 500, logged with the token redacted.
- The sender is the IPv4 address or IPv6 /64 the trusted-proxy boundary resolved, as for the sign-in limiter and the visitor edge.

`apps/web/examples/public-site-reference.rs` is the running specimen (`--sender-admission`, `--refusals`; [base/public proof](../base/public/README.md#proof)). `apps/web/examples/public-challenge-walkthrough.rs` proves the challenge port (`--refusals`, and the form on the public router).

# Visitor edge (`src/visitor.rs`)

**A website on another origin lets someone with no account talk to a Domain's channel here.** `base/visitor` owns the session store and the channel contract (`apps/base/visitor/README.md`, [ADR 27](../../docs/architecture/decisions/27-visitor-sessions-are-a-separate-credential.md)); this host owns the transport under `/visitor/v1/`, which the discovered pages and downloads can never claim (`api::reserved`).

- `POST /visitor/v1/sessions`, `/session/renew`, `/session/end` and `/files/download` take a JSON body sent as `text/plain`, so a browser makes a simple cross-origin request and no preflight. The reply carries `Access-Control-Allow-Origin` for the origin only when it is accepted; every refusal of a credential or site is one `403 {"error":"refused"}`, a bad value `400 invalid`, an exceeded limit `429 rate_limited`. `/files/download` returns the file bytes as a non-cacheable, non-sniffable, sandboxed `Content-Disposition: attachment` (`Access-Control-Expose-Headers: Content-Disposition`) and renews the session on success.
- `GET /visitor/v1/live` is a WebSocket that needs an `Origin`. Its first frame (`hello`) carries the token within 10 seconds; the token is never a cookie or a URL. Frames are bounded (32 KiB of JSON, a message 16 KiB, a typing signal 1 KiB, an upload chunk 64 KiB with the staff socket's eight-byte header), counted per session per minute, and each proves the session, the origin and the site again before the channel sees it. A frame over the session's budget is refused before any of that is read. An idle socket rechecks every 60 seconds and closes at once on a staff revocation.
- `GET /visitor/v1/client.js` serves the embeddable browser client (`bilibi_visitor::CLIENT_V1`, version 1 by its path): one dependency-free script that runs under a strict Content-Security-Policy and is readable by any page (`Cross-Origin-Resource-Policy: cross-origin`, five minutes of caching). `apps/base/visitor/README.md` has its attributes.
- No cookie, session, CSRF secret or staff route is read or reachable: the token is a `vst_` credential in its own table. A visitor token sent as a cookie, a bearer or a query to any staff, portal, agent or live route proves nothing there.
- A sender on this edge is its IPv4 address, or the /64 network of its IPv6 address, so one subscriber cannot take a fresh key per request.
- Limits are `base/visitor`'s operator settings: sessions per sender and per site per minute, frames, downloads and files per session per minute, open sockets per session, per sender, per site and in total (apart from the staff and portal sockets'), a file's size and the memory held for files still arriving, counted as bytes arrive and at most one file's size limit per sender (a stalled file is dropped after 30 seconds without a chunk).

`apps/web/examples/visitor-walkthrough.rs` is the running specimen and proof.

# Agent edge (`src/api.rs`)

The host owns the machine endpoints; discovered pages cannot claim them
(`api::reserved`: `/api/v1/…`, `/.well-known/…`, `/oauth/device_authorization`,
`/oauth/token`, `/mcp`, `/webhooks/…`).

- Discovery: `/.well-known/oauth-authorization-server`,
  `/.well-known/oauth-protected-resource[/mcp]` and `/.well-known/bilibi`, all
  built from `APP_ORIGIN`, never the Host header.
- `POST /oauth/device_authorization` and `POST /oauth/token` take urlencoded or
  JSON fields and delegate every decision to `core/agent.grants`
  (device, refresh and PKCE code grants). A device request may name the MCP
  resource (`resource`, RFC 8707) so its tokens work at `/mcp`, may come from
  the built-in client or one registered for the device grant, and may leave
  `agent_id` out (`apps/core/agent/README.md`, Contract). Errors are `400 {"error":code}`;
  storage failure is `503 temporarily_unavailable`. Each endpoint has its own
  per-sender bucket from `agent_access.oauth_requests_per_minute`. A sender past it gets `429 {"error":"rate_limited"}` with `Retry-After: 60` at registration and device authorization, and RFC 8628's `slow_down` at the token endpoint, the one place a client polls. The sender
  is the client address (see "Client address" below), counted by its IPv6 /64.
  `main.rs` serves with `ConnectInfo` for this.
- `/api/v1`: `GET hello` (optional `message`, at most 200 characters), `GET search` (`q`, `limit` 1–50, default 10, `kind` read|write,
  `include_unavailable`), `GET operations/{key}`, `GET guides/{key}`, `GET operations` and `GET guides` (`keys=a,b`), `POST reads` (`{"reads":[…]}`) for [up to 20 in one call](../base/agent_api/README.md#several-in-one-call),
  `POST operations/{key}/call` (`{"input":{…}}`), `POST plans`
  (`{"operations":[…]}`, with `request_key` to [recheck an earlier plan](../base/agent_api/README.md#reviewed-safe-writes)) and `POST plans/commit` (`{"operations":[…],"request_key":"…"}` using the [key from the plan](../base/agent_api/README.md#reviewed-safe-writes) with optional `step_up_code` and `without_review`, refusing `without_review: true` with `403 review_required` and `settings_url` unless the effective AI Connect permission skips review or the plan answers `without_approval`), and the [review endpoints](#versioned-review-creation),
  with status codes and `{"error":…}` bodies. `call`, `reads`, `plans` and `plans/commit` take an optional `tenant_id`: the platform operator's call then runs on that tenant's setup (`Plans::seal_tenant_setup` and `Plans::tenant_setup`, [ADR 36](../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md)); a value that is not a positive id is a malformed request. Unknown paths and
  methods also answer JSON. Bodies are capped at 2 MiB plus one 8 MiB file sent as base64.
- `POST /api/v1/bulk-data/uploads` accepts a bearer token and a raw CSV or JSONL body. Supply `record_type` in the query. Optional `format` (`csv` or `jsonl`) overrides file-name and content-type detection. The endpoint defaults to a draft. Set `dry_run=true` to start a check or `start=true` to start importing immediately. Starting the import requires an effective AI Connect permission that skips review. Optional query parameters include `file_name`, `duplicates` (`skip`, `update` or `create`), `source_key` (a source column or object key) and `company_id` (for a company-scoped record type, the company its records belong to; see [Bulk Data](../base/bulk_data/README.md#a-run)). For a CSV draft, set `duplicates` and `source_key` when mapping the draft. It returns the run under `result`, including a URL. The import file limit and a transport ceiling of 64 MiB apply.

Every `/api/v1` request proves the actor live: `AgentAccess::authenticate` maps
the bearer to claims, then `AgentAccess::seal` reproves the grant, the account
and its party facets and seals a fresh scope with the agent facet. Plans use
the `Grant` `PlanAuthority`, which runs `AgentAccess::prove` again with the
grant row locked inside the write transaction. A revocation that commits mid-request therefore refuses the commit with 401. A missing, unknown, wrong-resource or no-longer-eligible bearer gets `401 invalid_token` with `WWW-Authenticate: Bearer`. A holder presenting an expired access token of a live connection gets `401 invalid_token` with `reason: "access_token_expired"`; a holder presenting an access token of an ended connection gets `401 invalid_token` with `reason: "connection_ended"` and `end_reason` naming the recorded category (`password_reset`, `revoked`, `replaced`, `refresh_token_reused`, etc.). The newest access token of each ended connection is kept even when it had already expired, so an app idle past its token's life still gets that reason; renewing an ended connection's refresh token is a plain `invalid_grant`, and the setup prompt says that may mean the connection ended. Ended-connection `401` refusals, `403 ai_switched_off`, `403 ai_tenant_off`, `409 tenant_unavailable` and scoped policy refusals (`forbidden`, `channel_not_allowed`, `review_required`, `step_up_required`) on both `/api/v1` and `/mcp` (including MCP `isError` tool results) also update that connection's latest refusal (`AgentAccess::record_refusal`; [Core Agent](../core/agent/README.md#pages) says where it shows); an expired access token on a live connection is not recorded as a refusal so normal hourly renewal does not mark a healthy connection refused. API tokens carry no resource, so an MCP-bound token is refused here, and an API token is refused at `/mcp`. `/mcp` uses the same `authenticate` and `Grant`; there is no second credential check anywhere in the host.

**`hello` is the connection check** (`bilibi_agent_api::hello`; the `hello` tool at `/mcp`, `GET /api/v1/hello`). Its body is described in [Agent API: The connection check](../base/agent_api/README.md#the-connection-check). It needs no capability, so each failure has one meaning: no answer at all is the transport, `401 invalid_token` is the sign-in, `403 ai_switched_off` is the connection's switch, `403 ai_tenant_off` means an administrator turned AI Connect off in the working tenant, and once `hello` works a refused `search` or operation is a permission answer. Every answer here is JSON: an HTML page, whatever its status, came from a firewall or CDN in front of Bilibi ([server installation](../../docs/server-install.md#a-firewall-identity-proxy-or-cdn-in-front-of-bilibi)). Its exchange row is `mcp.hello` or `agent_api.hello`.

`GET /.well-known/bilibi` names what an app needs before it holds a credential: `api_base`, `plan_endpoint`, `commit_endpoint`, `reviews_endpoint`, `review_status_endpoint`, `mcp_endpoint`, `server_name` (`Instance::server_name`), `client_id` (the built-in device-grant client), `device_authorization_endpoint`, `verification_uri` (the `/oauth/device` page) and `instance`.

At `/api/v1`, retryable lock contention during bearer sealing or plan reproof and optimistic-concurrency conflicts on commit return `422 {"error":"rejected","reason":"record_changed"}` (and plan previews or `422 plan_rejected` rejections carry the same `record_changed` error per operation). When an authorized owner rejects a stale revision (`bilibi_agent_api::record_changed` or `bilibi_database::Error::stale`), the `record_changed` error object also includes `"current_revision"` with the live revision so callers can re-read or retry without guessing; non-revision conflicts and lock contention omit it.

An unrecovered agent transaction returns `{"error":"transaction_unrecovered","message":…}`. The HTTP API sends status 503, and MCP returns an `isError` tool result. A `commit` also carries `"write_outcome":"unknown"` and `next_step` guidance to re-read the affected records before retrying, so a retry does not post the same change twice; a refused commit that wrote nothing carries `"committed":false` and `"write_outcome":"rolled_back"`.

An optional `X-Bilibi-Identity-Provider` header selects a company's explicitly enabled provider-token trust instead of Bilibi OAuth. Duplicate selectors refuse the request. Core User verifies the provider signature, resource audience, scopes and exact existing company/account link; Core Agent Access records a digest-only revocable grant and uses the same sealing, plan authority, step-up and audit path. API and MCP audiences are distinct. See [company sign-in](../core/user/sso.md#provider-access-tokens) for opt-in, token shape and revocation limits.

`POST /api/v1/chat/next` and `POST /api/v1/chat/reply` expose AI Chat transport over the same bearer authentication (`apps/core/agent/README.md`). Requests to `/api/v1` may also pass `X-Bilibi-Chat-Message-Id` to verify the connection has not switched tenants since that chat message was delivered, returning `409 tenant_moved` if it moved. While staff chat waits for the calling connection, every other successful `/api/v1` answer that is a JSON object carries `chat_waiting: <count>`, and every other successful `/mcp` tool result carries the same field in `structuredContent` plus one text line `chat waiting: <count>`, so a busy bot collects the message without polling. It is a count of queued messages only, never text, absent when the count is zero, and never added to `chat_next` or `chat_reply` (`AgentAccess::chat_waiting`, `note_chat_waiting` in `base/agent_api`). Every other successful answer also names the tenant it ran in: `tenant_id` and `tenant_name` in the `/api/v1` JSON object or the `/mcp` `structuredContent`, plus one `/mcp` text line `tenant: <name> (tenant_id <id>)`, unless the answer already carries them (`note_tenant` in `base/agent_api`). A platform operator's call on another tenant's setup (ADR 36) gets no `/mcp` note, since its own `tenant_id` argument names the tenant, and its `/api/v1` answer carries that `tenant_id`; `chat_next` and `chat_reply` carry the same two fields in their own answers.

Before dispatch, `record` holds unauthenticated traffic to a per-sender budget (`src/api_gate.rs`); a sender is its IPv4 address or the /64 network of its IPv6 address, as on the visitor edge. A request with no bearer token, or to an endpoint that checks none (discovery and sign-in), spends one of the sender's `agent_access.oauth_requests_per_minute`; a request whose token is refused (`401`) spends one of a second, separate budget of the same size, so sign-in traffic from an office address never blocks the valid tokens behind it. A sender out of either budget gets `429 {"error":"rate_limited"}` with `Retry-After: 60` before any handler or token lookup runs. The setting is read once a minute. Every `/api/v1` handler checks the token from the headers before it reads the body, and `/mcp` does the same: without a live token it reads at most 64 KiB, enough for the public messages, within ten seconds.

A refusal that proved no credential (`401`, `404`, `405` or `429` with no sealed scope) writes no exchange row, since a caller with nothing could otherwise add rows without limit. The edge counts them by endpoint group (`/api/v1`, `/mcp`, `/oauth`, `/.well-known`) and status, and each minute becomes one audit action `agent_edge.refused` per group and status, as guest/0 with a `count`, like the webhook boundary's absorbed refusals. `apps/web/examples/agent-edge-walkthrough.rs` proves the budgets, the counts and a concurrent load.

Otherwise the `record` middleware writes one incoming Integration exchange per request, refusals included, except an idle chat poll (below). It records method, path, the operation key (or `agent_api.read` for a list of reads, `agent_api.plan`, `agent_api.commit`), status, duration, connection id, the self-reported `X-Bilibi-Agent-Id`/`X-Bilibi-Run-Id` labels and the agent's self-report and a separately labelled client identity; bodies, queries, other headers and tokens are never recorded. A policy refusal stores its code as `error_class`. An MCP tool result with `isError: true` also stores that code (or `tool_error` when the code is missing or not a short token) even though the HTTP status is 200, so Recent activity does not call that request a save. The exchange recorder then marks that row `connection_error`, its class for a failure that is not an HTTP error status. It also records what the request operated on (`src/agent_targets.rs`): for `read`, `plan`, `commit`, an app card and `/api/v1` operation calls, lists of reads and plans, one `Target` per operation (key, record kind from `Records::kind_of_operation`, count and, for exactly one record, its id). A failed read or commit records none, on `/mcp` and `/api/v1`. A successful receipt check also records no targets. Its operation key is `agent_api.receipt` for HTTP commit or plan recheck and `mcp.receipt` for MCP commit. Only kinds and ids are stored, never names or values.

The agent's self-report (ADR 01, "Agent identity at runtime") is `X-Bilibi-Agent-Self-Report: harness/model-version-effort`, for example `amp/gpt-6-astra-high`; at `/mcp` it may instead come in `params._meta` under `bilibi/agent-self-report`, which replaces the header's value. A model can send the optional `agent_self_report` argument on `search`, `describe`, `guide`, `read`, `plan`, `commit` or an app tool such as `review_entries` (`protocol::takes_self_report` names them, and every such tool's schema declares it); it takes precedence over both. The host consumes it before dispatch, so it never enters business inputs or a plan's comparison. MCP connect instructions and tool descriptions tell agents to report known values only and omit unknown parts without asking. `bilibi_tenancy::SelfReport::parse` checks the shape only: one `/`, either side may be empty but not both, ASCII letters, digits, `.`, `_`, `-`, at most 120 characters. A missing or malformed value never refuses a request: a malformed one is dropped and the exchange records that it was malformed. A valid one rides on the sealed scope's agent facet (and on the `Grant`'s reproved scope), so it lands on the exchange row, on every audit mutation and action of a write it commits (`agent_self_report`), and in the connection's bounded list of distinct reports (`AgentAccess::observe`). It is labelled "Model (as reported)" wherever it is shown and is never used for authorization. Sealed requests record a tenant row; everything else records a system row. The one exception is an idle chat poll, a successful `chat_next` at either door that delivered no message and acknowledged none: it writes no row, so polling cannot push real requests out of the activity views. The trace in the `x-bilibi-trace-id` response header is the exchange's correlation ID and the audit trace of any mutation that request committed.

**Client identity** is transport evidence, separate from the agent's self-report. The edge records a bounded, printable User-Agent as `User-Agent: …` on the exchange, the sealed scope and write audit, and in the connection's newest 20 observed clients. MCP requests without usable User-Agent record `MCP: client identity not supplied`. Initialize records bounded `clientInfo` name/version as `MCP clientInfo: name/version` on that exchange; public initialize metadata is never matched to later requests on this stateless transport. OAuth code redemption also records User-Agent when supplied. Audit Actions, Data Mutations, record history, Exchanges and AI Connect show client identity separately. It grants no authority and never supplies unknown model details. Earlier immutable audit rows stay as originally recorded.

## Versioned review creation

`POST /api/v1/reviews` accepts `{"key":"…","entries":[…]}` for one write operation or `{"operations":[…]}` for ordered `{"key":"…","input":{…}}` steps. Either form accepts optional `replaces`. The response contains `review_id`, the same-origin `review_url` for the person to open, and `replaces` when a replacement was requested, alongside the standard HTTP API metadata.

Share `review_url` with the person to edit and save in Bilibi. Use the same connection to call `POST /api/v1/reviews/status` with `{"review_id":"…","wait_seconds":25}`. Omit `wait_seconds` for an immediate answer. The endpoint returns the same receipt as MCP `review_status`. A review outside the connection returns `404 not_found`. See [editable write reviews](../base/agent_api/README.md#editable-write-reviews) for the review lifecycle and access rules.

# MCP (`src/mcp.rs`)

`/mcp` is stateless Streamable HTTP with JSON replies: no SSE, no session
store, no server-initiated messages. The host negotiates in this order and
answers: a foreign `Origin` is `403 invalid_origin`; an unknown
`MCP-Protocol-Version` is `400 unsupported_protocol_version` (absent is fine);
anything but POST is `405` with `Allow: POST`; an `Accept` lacking both
`application/json` and `text/event-stream` is `406` with a JSON body naming
the header to send; the per-sender bucket from
`agent_api.mcp_requests_per_minute` answers `429` with `Retry-After: 60`.
Malformed JSON is a `400` JSON-RPC parse error. Notifications answer `202` with
no body. Bodies are capped like `/api/v1`.

`POST /mcp/uploads?file_name=<name>` is the AI Connect file door beside the
messages: a bearer-authenticated raw body (the same MCP-resource token) stored
through Core Document's `store_file`, so the Documents page's size, type,
malware-scan and permission checks apply. The body is streamed, never held
whole, up to the smallest of the tenant's document limit, the operator's
Artifacts limit and Media's streamed-file limit; the answer's `max_bytes` is
that figure. It answers the `artifact_id` that
`core.document.create` and `core.document.add_revision` take; see
[Documents](../core/document/README.md#files-and-scanning).

`POST /mcp/uploads?ticket=<token>` takes no bearer token: it is the
short-lived, single-use URL `core.document.upload_link` returns once in its
commit. The ticket names one file and its owner, workplace, expiry and
single use; the owner and workplace are re-proved live, and the same document
permission, type, size and scan rules apply. The token is never recorded.

`initialize`, `ping`, `tools/list`, `resources/list`, `resources/read` and
the two notifications are public: the tool list and a card's HTML hold no data
and no credential, and an MCP Apps host may fetch them before the person signs
in. Every other message passes `api::authenticate` with the MCP resource
(`APP_ORIGIN/mcp`) as audience; a missing, invalid or no-longer-eligible bearer gets `401 invalid_token` with
`WWW-Authenticate: Bearer resource_metadata="…/.well-known/oauth-protected-resource/mcp"`. An authenticated request refused because its connection switch is off returns `ai_switched_off`, a plain instruction, and the exact AI Connect settings URL. An authenticated request (including `/mcp`, `/api/v1`, `POST /api/v1/bulk-data/uploads`, and `core.agent.tenant.switch` into that tenant) refused because an administrator turned AI Connect off in the working or target tenant returns `403 ai_tenant_off` saying an administrator turned it off. A connection whose other tenant ([Core Agent](../core/agent/README.md#working-in-another-tenant-or-company)) is no longer available answers `409 tenant_unavailable` until access returns, without changing the working tenant or permission.
The protocol adapter is `bilibi_base::agent_api::mcp`: generic tools
(`hello`, `search`, `describe`, `guide`, `read`, `plan`, `commit`, `review_entries`,
`review_status`, `chat_next` and `chat_reply`) over the one Agent
API, so permission and domain decisions happen exactly where `/api/v1` makes
them, plus one tool per registered MCP App (`open_software`), which is that
module's read operation under the tool's name and points the host at the
card's `ui://` resource (`apps/base/agent_api/README.md`, "MCP Apps"). Every non-chat tool schema also accepts an optional `chat_message_id` argument that checks whether the connection switched tenants since that chat message was delivered (`tenant_moved`). Business refusals are tool results with `isError: true` and these
bodies (`invalid_input`, `forbidden`/`missing_capability`, `writes_not_enabled`,
`plan_already_used`, `review_required`, `step_up_required`, …); wrong tool arguments and unknown tools are JSON-RPC
`-32602`. A grant that stops proving live inside a write transaction is `401`,
as at `/api/v1`; storage failure is `503`. Commit results whose items carry a
`path` get an absolute `url` from `APP_ORIGIN`. Each request is one exchange
row with operation `mcp.<tool>` or `mcp.<method>`, except an idle chat poll
(above).

`review_entries` returns MCP App resource metadata. The public `initialize` response explains the inline path when the client advertises the MCP Apps MIME type. Public client metadata carries no authority. See [editable write reviews](../base/agent_api/README.md#editable-write-reviews) for browser access, polling and outcomes.

MCP uses the same `record_changed` error shape as `/api/v1`, including `"current_revision"` when an authorized owner reports a stale revision. Lock contention during authentication returns it as an HTTP 422 refusal (without `current_revision`), while `plan` reports it in the step's error object and `commit` returns it as an `isError` tool result.

# Versions (`bilibi-web status`)

`bilibi-web status` prints what the program is made of: the Platform version, its commit and release tag, and each mounted Domain or Extension with its version and commit, as `scripts/discover-modules.py --pin` recorded them at build time. It needs no database.

`build.rs` compiles the pin and checks Git drift. The private `src/composition.rs` validates the mounted set and exposes the stable registry `Composition` through `bilibi_web::composition`. Only this executable host watches Git, so a commit rebuilds the host and final link instead of every registry consumer. For the Platform and each mounted Domain or Extension, it watches HEAD and the current branch's own ref file, so a commit in another worktree of the same clone does not rebuild this one. While the branch is packed and has no ref file, it watches the worktree's HEAD reflog and `packed-refs` instead; without a reflog it falls back to the shared `refs/heads` directory. HEAD reflog updates and changes to `packed-refs` alone do not trigger a rebuild while the current branch ref is loose.

Staging and Production show an application version when `release.json` beside the running executable supplies both `setup.tag` and `setup.released`. Application release tags (`app-vX.Y.Z`, or legacy `setup-vX.Y.Z`) appear without the `app-` / `setup-` prefix. A nightly tag `nightly-YYYY-MM-DD` or `nightly-YYYY-MM-DD-HHMM` with a valid date (and time) appears as `build mmdd-hh:mm` when the record also carries the optional `setup.built_at`: the wall-clock time the packaging step ran, in ISO 8601 UTC such as `2026-11-29T06:00:00Z`. The packaging step writes it from its own clock, not from the commit time. The badge and its tooltip, `Nightly build, 29 Nov 2026, 06:00 UTC`, show that instant in the top-bar time zone; the tooltip names the zone. Without a valid `built_at` a nightly appears as `build mmdd` from the tag's date, with the tooltip `Nightly build, 28 Nov 2026`. An application release tag's tooltip shows `Application release <tag> · <date>`. Dev shows the Platform working version and the build time (`v0.2.1 · build 1214-20:02`, in the top-bar time zone), marking uncommitted changes; its hover popover lists the build date and each component's short commit. The build time is the running executable's modification time, and the commit is the one `build.rs` recorded, not the checkout's current HEAD. The status bar also shows a `Dev` badge on a development instance and a `Staging` badge on staging, decided by the saved instance role; production shows none. The version label links to the Software page for viewers with access. Software shows Domain and Extension versions. A server without a readable `release.json`, or whose record lacks `setup.tag` or `setup.released`, shows no version at all, so no build label either. See `docs/versions.md` for the version scheme and catalogue.

# Agent plugins

AI Connect (`/settings/ai-connections`) is a `core/agent` page, not a host route. The page shows this `/mcp` edge from `APP_ORIGIN`. The ChatGPT plugin download is another `core/agent` contribution. The package is named after the instance (`bilibi-staging`, "Bilibi Staging", `bilibi-staging-chatgpt-plugin.zip`), so a person can hold a Dev, a Staging and a Production connection in one harness. The host only parses the exporter subcommand:

```sh
bilibi-web plugin-export --harness chatgpt --output <new-directory>
```

See `apps/core/agent/README.md`.

# Webhooks (`src/webhooks.rs`)

`POST /webhooks/{identifier}` is the signed machine delivery boundary, and `GET /webhooks/{identifier}` handles provider subscription verification challenges (such as Meta's `hub.challenge`) when the handler implements `challenge`. Register a handler with `Contribution::new(WEBHOOKS, …, &Webhook { identifier: PRINCIPAL, name, service, receives_deliveries: true, default_verified_delivery_limit })` from `bilibi_base::integration::webhooks`; the service must resolve to a `WebhookService` wrapping a `WebhookHandler` (`verify`, `handle`, and optionally `challenge`). The contributing module declares `PRINCIPAL`; it must be that module's own principal, with at least one capability and only tenant capabilities, and it holds them unless a tenant denies one. The public identifier and audited system principal are the same name. A challenge-only handler uses `receives_deliveries: false` and no receiver default. Boot fails for a missing service or a principal outside those bounds. Owners decide signatures, credentials, replay and idempotency (and receive the resolved public-site tenant when present); `apps/base/integration/src/reference_webhook.rs` is the complete specimen (`/webhooks/integration-reference`). Do not add a per-provider route, parser or verifier to the host.

The host passes the resolved tenant to `verify` and charges verified capacity only after that callback authenticates the tenant. It then seals the receiving principal only in that tenant. `handle` receives the request unit, sealed scope, immutable delivery and opaque verification proof. It opens and finishes an audited mutation transaction for each independent provider item; a simple delivery opens one. This lets accepted items remain committed when a later independent item needs retry. The owner does not depend on a schedule; a queue retry is allowed when it is started transactionally with the delivery log or owner row. No cookie, token or host secret reaches the callback. The full owner contract is `apps/base/integration/README.md`, "Inbound webhooks".

The host reads the exact bytes up to `webhooks.max_bytes` whatever `Content-Length` says, within `webhooks.read_timeout_ms`, for any content type and without cookies, CSRF or Origin. It admits attempts per sender per handler per tenant (`webhooks.sender_rate_limit`) before the body is read and verified deliveries per handler per tenant (`webhooks.rate_limit`) within a fixed `webhooks.window_ms` window whose settings are read once when it opens; failed verifications never consume verified capacity. A handler may declare a different default verified-delivery limit for POST bursts, but an explicitly stored operator limit always wins and challenges always use the platform limit. The sender is the peer, or the forwarded client behind a loopback proxy, as for OAuth, counted by its IPv4 address or the /64 network of its IPv6 address. A panicking callback asks the sender to retry. Responses are fixed: `202 {"status":"accepted"}` (`200` `text/plain` challenge for verified `GET`), `403 {"error":"delivery_refused"}` for permanent refusals, or `503 {"error":"delivery_unavailable"}` for retryable handler and host failures before the owner commits, panics, audit failures, rate limits and unreadable bodies. After a successful `handle`, a failure of the separate host action audit is logged but the durable owner commit still receives `202`; its mutation audit is part of the owner's transaction.

Every verified attempt, and every one the host or owner could not finish, is one audit action `webhook.delivery` as guest/0 with the
registered identifier, `kind` (`delivery` or `challenge`), `method` (`POST` or `GET`), and a host reason (`accepted`,
`handler_refused`, `handler_retryable`, `host_unavailable`). Refusals of a sender that proved nothing (`rate_limited`,
`unknown_handler`, `verification_refused`, `body_too_large`, `query_too_large`, `body_unreadable`) are absorbed: they become one row per identifier and reason with a `count` when
the window closes, so no one without the owner's secret adds a row per attempt. No body, header, signature, callback error or verified
context is ever recorded.

An attempt whose sender proved itself (the handler ran after `verify`, or a challenge was answered) is also an incoming API exchange of the public site's tenant, written with `record_incoming_principal` (`src/webhooks/exchange.rs`): `webhook.delivery` or `webhook.check`, the method, `/webhooks/{identifier}` without a query, the status answered, the time taken and the host reason of a refusal. Every other attempt writes none, so a stranger cannot grow the log; an accepted count of rows is bounded by `webhooks.rate_limit`. A row that cannot be written is logged and changes no answer.

The outcome is also noted for the tenant's **Callback addresses** list ([Integration](../base/integration/README.md#inbound-webhooks)); a note that fails is logged and changes no answer. A delivery whose audit row cannot be written is unavailable so the sender retries.

# Response compression and caching

The host compresses textual responses (`text/*`, JSON, JavaScript, XML and `+json`/`+xml` types such as SVG) with gzip or Brotli according to `Accept-Encoding`.

- Compression runs at a fixed balanced quality (level 4) so a cold stylesheet request does not spend seconds of CPU. Any response with a `Content-Disposition` (private attachments, signed media, archives) and any non-text body (PDF, archives, fonts, images, octet-stream) is never recompressed and keeps its bytes and `Content-Length`, whatever its MIME type.
- Compression adds `Vary: Accept-Encoding`; already encoded responses and streams such as server-sent events retain their existing handling.
- HTML carrying a form token or a signed media credential goes as gzip with those values stored uncompressed, or uncompressed when the browser does not accept gzip; it never uses Brotli. HTML that shows a credential (the UI's `data-secret-shown` marker) and responses from credential-link routes go uncompressed. All of these carry `Cache-Control: no-transform`, and the host never compresses a response that carries it.
- Live replies are compressed by the live transport, not by this layer; see [Compressed replies](../../docs/live-pages.md#compressed-replies).
- Pages and API responses default to `cache-control: no-store`. Private downloads retain `private, no-store` and their sandboxing policy.
- Only an embedded asset served with its matching content version receives `public, max-age=31536000, immutable`. Unversioned assets keep `no-store`; an unknown asset or incorrect version returns 404 with `no-store`.
- HTML specimens remain pages with `no-store`, including the embedded specimen.
- CSP, `nosniff` and the referrer policy still apply to every response. A handler's stricter policy is preserved. Only the staff site's policy allows `blob:` images and frames, for [a file just chosen](../base/ui/README.md#a-file-just-chosen-before-it-is-saved).

Shared templates use `bilibi_ui::Assets::url` for CSS, scripts and icons; CSS also links versioned fonts. See [the UI asset contract](../base/ui/assets/README.md#urls-and-browser-caching) for the catalogue and hashing rules.

OAuth discovery advertises `/oauth/register` and client ID metadata documents. Public client registration, redirect matching and receipt retention belong to [Agent](../core/agent/README.md#client-registration). Startup requires HTTPS for Staging and Production; Dev permits HTTP only on loopback. Token issuance rechecks the same policy if the stored instance role changes.

## Desk context

**The top bar names the selected desk when there is one.** Routes declare `CompanyScope::Company` or `CompanyScope::Tenant`. Company pages show the desk label or switcher. Tenant-wide pages retain it as a plain label without the switcher. Menu leaves default to tenant scope; `.company_scoped()` must agree with the route, checked at boot. The declaration is presentation. It does not gate the route.

Session and Tenancy prove the selected workplace on every request. Capability-protected routes can admit a staff member through a qualifying reachable desk, including one other than the selected desk, or through the ordinary capability check. Menu and page search also consider reachable desks. Owners authorize the records they serve under [ADR 19](../../docs/architecture/decisions/19-company-work-access-and-page-scope.md). Live pages reload before acting when the selected desk changes.

The host does not replace a page when the session has no desk, and it does not create a Person or a desk. A signed-in staff error is the shared error card inside the workspace shell (`src/page_outcome.rs`), and so is an address no route matches: the staff router's fallback draws the same not-found card a missing record gets. A handler that returns `Error::Unauthorized` for a still-active staff session never shows "Your session has ended" or HTTP 401: a deskless session gets a 403 desk-required notice (linking to `/users` when the account may manage desks), and any other active session gets 403 Access denied. A signed-out visitor and a request that is not a page keep the standalone card from `src/errors.rs`, whose `Go to sign in` link carries `?next=<safe_return_path>` to `/login`.

## Client address

Every sender limit, sign-in record and audit row uses one answer to "who sent this request": `api::client_address`.

- A direct connection: the peer address.
- A reverse proxy on the same machine (the installer's Caddy): the last `X-Forwarded-For` hop that is not a trusted proxy. Nothing to configure.
- A reverse proxy or load balancer on another machine: list its address or network in the operator setting `session.trusted_proxies` (`bilibi_base::session::TrustedProxies`). The router middleware `proxies::resolve` then puts the client the proxy named in the peer's place before any handler runs. Without the entry, the proxy is the sender and everyone behind it shares one budget.
- A peer that is not this machine and not listed is never believed about `X-Forwarded-For`.

The host reads the setting again when it changes in this process, and otherwise once a minute. Never read `X-Forwarded-For` or `ConnectInfo` in a handler for this; call `api::client_address` (or `api::sender_key` for a budget key). `apps/web/examples/visitor-walkthrough.rs` ("senders behind a proxy on another machine") is the running proof.

# Host routes (`src/handler.rs`)

**Register every handler on the host's own routers through `handler::boxed`: `get(boxed(page))`, `.fallback(boxed(unrouted))`.**

- It hands the router a boxed future, so the compiler proves the handler `Send` once instead of once for each layer the router puts around it. A handler registered without it still works; it only makes this crate slower to compile.
- `App` is one pointer to `Parts` for the same reason. Read the parts through it (`app.pool`, `app.user`).
- A module's pages are not registered here: they are `ROUTES` contributions ([Discovered pages](#discovered-pages)).
