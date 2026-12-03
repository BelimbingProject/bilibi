# Agent

`core/agent` owns OAuth device codes, per-person connections, opaque
access/refresh tokens and PKCE authorization codes (ADR 0021). E3 is the service layer; E4 adds the
`/oauth/device`, `/oauth/authorize` and `/settings/ai-connections` pages
(`src/web.rs`, `templates/`). The host OAuth metadata/device/token endpoints
and the bearer edge (E5) live in `apps/web/src/api.rs`. Use `AgentAccess`
(`core/agent.grants`, `src/lib.rs`) for every code, token and
connection decision; never query `core_agent_*` tables from another module or
compare a credential yourself.

## Contract

- Every secret is stored as its SHA-256 digest (`src/secrets.rs`). Raw values
  leave the service only in `DeviceStart` and `TokenResponse`. Audit changes
  carry status and expiry facts, never digests, and the module contributes
  `Redaction`s for its digest fields on top of that.
- The built-in public client is `bilibi-native` (no secret, no registration).
  Device receipts last ten minutes; polling starts at five seconds and each
  early poll answers `slow_down` and adds five seconds. Access tokens last at
  most one hour. These are protocol constants.
- **The device grant is the sign-in for an app with no browser callback** (a cloud app, a bot): a `127.0.0.1` callback means nothing on someone else's server. `POST /oauth/device_authorization` takes a `client_id`, an optional `agent_id` (the name the app states) and an optional `resource`. The client is the built-in `bilibi-native` or one the app registered for the device grant ([Client registration](#client-registration)); a registered client that did not ask for that grant is `unauthorized_client`, and only the client a code was issued to can redeem and refresh it. The connection uses the AI-reported `agent_id`, then the registered `client_name`, then **AI app** as its display name. The person can rename it on AI Connect, and `core.agent.connection.rename` gives the calling AI the same choice. A metadata-document client ID (an HTTPS address) is not taken at this endpoint, since nobody is signed in there and the server must not fetch an address for an anonymous caller. Without `resource` the tokens are for `/api/v1`; with exactly the MCP resource (`{APP_ORIGIN}/mcp`) they are for `/mcp` and state the `bilibi` scope; any other value is `invalid_target`. Refreshing sends the same `resource`. A desktop app keeps the authorization code grant, where a loopback callback works.
- A user code is single-use and bound to the person who approves it: approval writes the connection for the signed-in account and the browser session that showed the review, from the code the server looked up, never from the event. Approving from a portable staff session also records the person's `identity_id` (`migrations/017-portable-identity.sql`) so the connection follows that portable sign-in across its live staff memberships; company sign-in (`tenant_sso`) approvals and `company-provider` grants record `identity_id IS NULL` and stay strictly bound to their own tenant. One account may look up `DEVICE_LOOKUPS_PER_MINUTE` (30) codes a minute on each node; past that the page says to wait, whatever the code.
- Device receipts do not pile up. `POST /oauth/device_authorization` writes one for every admitted request from callers nobody signed in, so the scheduled task **Delete used and expired AI sign-in codes** (`core/agent.device_retention`, hourly, `src/retention.rs`) deletes each receipt a day after it expired, whatever became of it, in bounded batches (`AgentAccess::prune_devices`). Like every scheduled task it runs once an operator has reviewed and enabled it on the Schedule board. The connection an approval created is another row and stays.
- Both consent pages state the grant as it is: the app can read what the person can read and make the changes the person can make, new apps start at Ask before saving, the person may raise Permissions later in AI Connect, and the person should approve only an app they trust. Bilibi holds no approval of its own between an app and a commit (`apps/base/agent_api/README.md`, Reviewed safe writes).
- Approving a connection, on either consent page, is the Base Step-up operation `core.agent.connection.approve` ("Approve an AI connection"), off until a tenant turns it on at **Administration › Security › Access › Step-up 2FA**. When the policy asks, the host sends the browser to confirm and back to the same review; refusing never asks.
- **Permissions and `/ai/confirm/{id}`** ([ADR 37](../../../docs/architecture/decisions/37-save-without-asking-on-ai-connections.md)): each live connection chooses **Ask before saving**, **Save without asking**, or **Full access**. New connections and tenant switches use Ask before saving. Raising the level through AI Connect or `core.agent.permission.set` creates a 10-minute confirmation in `core_agent_confirmations` and returns `/ai/confirm/{id}`; lowering takes effect immediately. `core.agent.confirm.status` waits up to 25 seconds for the person. The confirmation locks and rechecks the connection, browser session, working tenant and company, and live role cap before spending the code.
- **Role permission caps** (`agent_access.role_permission_caps`, tenant setting): company administrators holding `admin.agent.permission-cap.manage` (granted to `tenant_owner` and `core_admin`, subject to direct deny) cap the highest permission level each built-in or custom role code may choose on `/settings/ai-connections` (`confirm_role_cap`) or through `core.agent.role_cap.list` and `core.agent.role_cap.set` (`Channels::Every`). Missing role entries default to **Full access**; when an account holds several active roles, the highest cap among them wins; an account with no active roles fails closed to **Ask before saving**. Lowering a cap takes effect immediately across browser, MCP, `/api/v1`, `hello`, `plan`, direct saves, reviewed-card preparation/commit, and pending confirmations without 2FA. `prove` seals both the live effective permission and `permission_cap` onto `AgentFacet` for each request, and `GrantVerifier` re-evaluates and re-seals them on every reproof (including target-company plans) while refusing direct saves above the live effective level. Full access suppresses only checks that exist solely for AI Connect. The target tenant’s sign-in policy and other ordinary 2FA policies still apply.
- After a connection switches tenants, Full access may ask for 2FA once even if the person has an active browser 2FA window in that tenant. After confirmation, the connection has a sliding window there.
- Switching a connection off, an expired browser session or temporarily unavailable membership stops the AI from acting but keeps the stored permission. The person can still see and lower it. If the connection becomes available again, the stored level applies unless the person lowered it. Switching off or changing the holder session cancels pending confirmations; a pending, unexpired confirmation checked after session expiry or submitted while the working membership is unavailable is cancelled. An agent request while the working tenant is unavailable is refused without changing the working tenant or permission. A deliberate tenant switch also resets the level.
- An `/oauth/authorize` approval creates a short-lived authorization code, not a connection. The connection appears only after the app exchanges that code. A later approval of the same request expires the earlier code. The explicit approval also switches the resulting connection on for that browser session. Once connected, access has no fixed end date; each connection has its own switch. Every agent request is allowed only while the session holding that switch remains live, and the check does not renew the browser's idle timer. The device approval result names OAuth approval and AI access separately and tells the person to return to the app for verification.
- For browser fallback access, connection checks and ended reviews, see [Agent API reviews](../../base/agent_api/README.md#editable-write-reviews).
- Refresh tokens last until the connection ends and rotate on every use. A
  spent refresh token or authorization code presented again revokes the whole
  connection, and that revocation commits before the refusal is returned. Old
  access tokens stay valid until they expire unless the connection is revoked.
- The parent connection row is locked before any receipt, code or token row,
  everywhere, so concurrent redemption, refresh and replay cannot invert lock
  order. A receipt is spent by a conditional update, so a racing poll loses.
- `authenticate` is the one unscoped read: it maps a live access token to
  `AgentClaims` (connection, tenant, user and recorded party facets); the
  claims are never a scope. `seal` (and `prove`, on the caller's transaction,
  optionally locking the grant row) is the live actor proof for one request.
  It checks the grant is live against the wall clock, re-authenticates the
  account, reproves each recorded party facet, and returns that fresh scope
  with the tenancy agent facet. A failed eligibility proof is `invalid_token` at the host edge.
  `seal` bounds workplace row-lock waits to 150 ms and surfaces contention as a retryable database error; the [host contract](../../web/README.md#agent-edge-srcapirs) owns the response.
  `observe` records the ID an authenticated request stated (or `(not stated)`),
  keeps the newest 20 distinct IDs and never refuses a changed ID. An ID is
  self-reported and grants no authority. It keeps the request's
  `SelfReport` (ADR 01) the same way in `self_reported_agents`; `seal` and
  `prove` put it on the agent facet, so audit records it with every write.
- `core.agent.connection.list`, `core.agent.connection.switch_off` and `core.agent.connection.revoke` (`Channels::Every`) expose listing, switching off and revoking the staff person's own connections (across their portable `identity_id` for portable sessions, or in the current tenant alone for company sign-in sessions) through `base/agent_api` while preventing the calling AI connection from switching off or revoking itself; `core/agent.pages` routes both `/settings/ai-connections` (`confirm_revoke`, `switch_off`) and `#app-ai` (`switch_off`) through those shared contracts with no temporary page-write allowances. Direct Rust facade calls (`list_connections`, `set_enabled`, `revoke`) remain browser-only via `self_service`, while `own_connection_access` refuses impersonated, delegated, setup-operator and non-staff scopes (`access_denied`).
- MCP apps register themselves through `POST /oauth/register` (RFC 7591) or an HTTPS client ID metadata document. No operator-maintained client list or client secret is needed. See [Client registration](#client-registration).
- PKCE S256 and the MCP resource are mandatory; the scope is always `bilibi`. `agent_access.authorization_code_seconds` bounds the code (120 by default). `agent_access.oauth_requests_per_minute` is the host's per-sender, per-endpoint limit on each node. Changing these settings needs `admin.system.agent-access.manage`.

## Working in another tenant or company

An AI connection approved from a portable staff session follows that person across their live staff memberships, whether the person switches tenants in the browser or the AI switches working tenant through the API.

The browser's AI Connect settings also show the app name and source tenant of the person's own active tenant-bound approvals from other live staff memberships when the portable sign-in admits the source membership. These rows are read-only. They do not move a grant, expose its activity or change its permissions; company-provider grants and company-SSO viewers do not get this cross-membership inventory.


- Switching tenants in the browser (`UserService::choose_tenant`, and `UserService::retire_replaced_session` after a target-tenant 2FA challenge, via `TenantSessionSwitch`) carries the portable person's switched-on connections onto the rotated browser session ID, moves their working membership into the chosen tenant, resets Permissions to **Ask before saving** whenever the working tenant changed, and cancels pending confirmations on those connections. Switching a portable connection on from another tenant (`AgentAccess::set_enabled`) likewise moves its working membership there and resets Permissions to **Ask before saving** when the working tenant changed. Company sign-in (`tenant_sso`) sessions and `company-provider` grants never cross tenants.
- `core.agent.tenant.list` lists the person's tenants (`current`: where the connection works now; `own`: where it was approved). `core.agent.tenant.switch` (reviewed by plan and commit, never a `review_entries` card since its output is `x-plan-only`; `tenant_id`) moves the connection into another membership of the same portable identity; the own `tenant_id` moves it back. `core.agent.company.switch` (reviewed, `company_id`) chooses the company it works in, among its desks. All three are agent-only (`/api/v1`, `/mcp`); a company sign-in connection cannot switch.
- A connection's tokens stay on `core_agent_connections`, while its active working membership is tracked in `acting_tenant_id`, `acting_user_id` and `acting_company_id` (migration `013-acting-membership`) and its portable owner in `identity_id` (migration `017-portable-identity`). An API tenant switch takes effect from the next request: the transaction that writes it still reads the previous working place (`previous_*`, `switched_at`), so the reviewed write's closing re-proof of the credential holds. Any live portable browser session of the owning `identity_id` satisfies the holder check (`AgentAccess::session_switch_on`), so switching the connection off or revoking it in the browser from any membership ends every request wherever it works.
- The switch checks what the browser switcher checks (`UserService::agent_tenant_entry`): a live membership of the same identity, an active tenant, the target's company sign-in policy and the holder session's sign-in authority (refused with "Sign in to that tenant in the browser first" otherwise), then the target's sign-in 2FA policy (`core.user.sign_in`, confirmed via `/ai/confirm/{id}` in the target tenant's scope or `step_up_code`). This sign-in policy applies at every permission level. Switching tenants resets Permissions to Ask before saving and cancels pending confirmations. It records `user.tenant.switched` with the agent facet; a company switch records `user.company.switched`.
- Every request re-proves the acting membership (`UserService::acting_scope`) and builds its scope there; `seal`, `prove` and the Authentication agent verifier accept the acting membership. It also re-checks that the holder session's sign-in authority still admits the acting tenant, so a switch moved to a session signed in another way does not carry the connection along. When either no longer holds (membership removed, tenant suspended, authority no longer admits it), the request answers `409 tenant_unavailable` and leaves the working tenant and permission unchanged. A single-tenant `Sessions::revoke` (membership removal, desk removal, SCIM deactivation, SSO unlink, IdP logout, relink) revokes every connection approved in that tenant, portable or not; `Sessions::revoke_sign_in` revokes every connection of that sign-in. A chosen company the account no longer works in falls back to the remembered or first desk, as a browser session does.
- The AI Connect page and the AI panel show **Working in** another tenant whenever a connection's effective working tenant (`COALESCE(acting_tenant_id, tenant_id)`) differs from the viewer's current tenant. A review made while working elsewhere belongs to that membership; see [Agent API reviews](../../base/agent_api/README.md#editable-write-reviews) for browser access. **Last used** and the AI panel's **Recent activity** stay scoped to the requests recorded in the viewer's current tenant.

## Pages

`core/agent.pages` serves the five signed-in routes (`/oauth/device`, `/oauth/authorize`, `/settings/ai-connections`, `/ai/reviews/{review}` and `/ai/confirm/{confirm}`) through the discovered page contract; `src/web.rs` and `src/confirm_page.rs` implement them, and the templates compose the shared Base UI macros in place (`askama.toml` adds `base/ui/templates` to the template path).

Both consent pages use the host's standalone review layout: the wordmark, the instance banner and the review card, without the workspace menu, top bar or status bar. The authorization review also shows the configured public origin (`APP_ORIGIN`) as the address, separately from the client's return address. Its shared form groups the connection facts, access explanation and primary approval action; AI Connect stays available in the page header.

`/oauth/device` ("Connect an app with a code", found by the shell's search under that name) is three steps on one address:

1. **The code.** One field. An incomplete code in the address only fills it.
2. **Approve this app?** A complete code (typed, or the app's `verification_uri_complete` link) opens the review: the app's self-declared name, the code to compare with the app, the address and what the app can do. Opening it approves nothing; **Approve connection**, **Refuse** and **Use another code** decide.
3. **The outcome,** with the app's name and a prominent link to **AI Connect**.

A signed-out person is sent to sign in and returns to the same address with the code. When the tenant's Step-up policy asks for 2FA, the confirm step sits between 2 and 3 and returns to step 2. The AI Connect page (**Enter a code**) and the status bar's AI panel link to it.

`/oauth/authorize` validates the client, callback, resource and PKCE before rendering consent. It labels the app name **self-declared** and shows both the return host and full address. A registration establishes no verified app identity or permission.

When an app name matches a live connection, both consent pages show the existing connections, their approval dates, the browser and system each was approved from, and last use. Replace existing connections is selected by default; Keep both remains available. Approval needs the choice and never revokes by itself. Approve switches the resulting connection on for the approving browser session; Refuse leaves AI access unchanged. When the app exchanges the code, Replace revokes the reviewed matching connections in the same audited transaction that creates the new connection. Matching uses the stated name, which does not verify identity. Consent is browser-only; agents cannot approve connections. An approve or refuse returns `code` or `error=access_denied`, `state` and `iss` (the configured `APP_ORIGIN`; `python3 scripts/oauth-issuer-check.py <APP_ORIGIN> [--callback-url <redirect>]` checks a running instance's issuer, protected-resource metadata and callback `iss` agree). Revocation, the per-connection switch, account checks, audit and 2FA policies apply on every request.

`/settings/ai-connections` lists every live connection, and one ended connection per app and approving browser (the newest) when it has no live one. **Show earlier connections** reveals the older ended rows. The table shows App, Approved from, Last used (the shared datetime component) or Not used yet, Status, and Permissions. A live row can be renamed and can choose up to its role's effective permission cap (Ask before saving, Save without asking, or Full access); raising opens the 2FA confirmation page and lowering applies immediately. Readers holding `admin.agent.permission-cap.manage` also see the **AI Connect: highest permission level per role** table (see [Role permission caps](#contract)). A revoked connection's status says why when it recorded a reason, such as **Revoked: you reset your password**; rows created before migration `009-connection-end-reason` say only **Revoked**. Connections never time out, so there is no Expired status. Approved from is a short browser and system label, such as Chrome on Windows; the stored user agent is never shown in the list. The self-report, Also known as and client identity fields show in the row's record view. It revokes through the shared confirmation dialog. Under the table, a **Connect an AI app** card shows the prompt directly in a copy box (`copy_box` in `base/ui`) with its own copy icon. The generated prompt (`src/setup_prompt.rs`) names the exact MCP address and shares setup guidance with the exported skill: reuse a saved grant, use the same resource on device authorization and renewal, show the device flow's prefilled link and short code on the current device, and verify with authenticated `hello`. Host-supported browser OAuth remains available. An AI switch refusal points to this page, not a new connection; operation-level 2FA remains separate. The server name is `Instance::server_name`: dots become hyphens and existing hyphens double (`try.bilibi.app` is `try-bilibi-app`; `bilibi-app.example.com` is `bilibi--app-example-com`), unique per deployment and unchanged by a new label. Under the prompt, **Enter a code** opens `/oauth/device`. A "Trouble connecting?" fold holds the exact `claude mcp add` and `codex mcp add` commands (without client IDs) with their sign-in step, and, when `Instance::public_address` is false, the cloud-app and WSL `NODE_EXTRA_CA_CERTS` notes. When the `offers_plugin` check holds (the person's own staff session and an HTTPS `APP_ORIGIN`, the download's own checks), the fold also has the ChatGPT plugin download (the ZIP that `src/plugin/` serves at `PLUGIN_DOWNLOAD`) with one line on OpenAI's Secure MCP Tunnel. Impersonation and agent facets cannot set up connections. `/settings/agent-connections`, `/settings/mcp` and `/settings/chatgpt-plugin` redirect here.

### The AI tag in the status bar

The `shell.ai` embed (`src/ai_status.rs`, `templates/ai_status.html`, operation `ai_status` of `core/agent.pages`) is the AI tag every signed-in person sees in the status bar's centre and the panel it opens. Web renders it into the shell and mounts it as the shell panel `#app-ai` (`apps/web/README.md`). It shows the person their own AI and nothing else:

- The tag and permission controls follow the status-bar design in [DESIGN.md](../../../DESIGN.md); the Change button uses the same modal as the AI Connect page.
- Not connected: the same prompt as this page (`setup_prompt`), the `{origin}/mcp` address, a copy icon for each (`copy_box`, `copy_button` in `base/ui`; a check shows for a moment, and a refused copy changes nothing), a link to `/oauth/device` for an app that shows a code, and a link to the manual steps on this page. When `Instance::public_address` is false (a Dev copy, or an address only this machine or network can reach), a blue notice at the top of the panel body says to use an AI program on this computer, because AI websites and bots cannot reach it. The same Download plugin button and line as the page sit under the address.
- Connected, under the heading **Connected AI**: each live connection (`list_connections`) with its own on/off switch, its last use (the shared datetime component in the time zone chosen in the top bar, `templates/datetime.html`) and the client it was approved from; and **Recent activity**, the person's recent agent requests in words (`Integration::own_agent_activity`, `apps/base/integration/README.md`), newest first, each naming its app (marked "(disconnected)" once revoked; revoked apps' history stays) and its time as a datetime, with refusals named.
- Each activity line says what the AI operated on, from the kinds, counts and ids recorded with the request (`bilibi_integration::Target`, written by the host edge, `apps/web/README.md`): "Read 12 companies", "Saved a change to Company Acme Sdn Bhd", "Prepared a change to 3 invoices for you to review". A single record is named through `Records::resolve` with the reader's own scope, so a masked field, an out-of-reach company, a removed record or an unmounted kind shows only the kind and count. No name is stored. A request recorded without a kind (before kinds were recorded, or an operation no record kind owns) shows the operation's registered title or the generic line.
- The short list leaves out the MCP handshake rows, looking up an action and reading how one works, and opening an app card; they stay on the full activity page. The Recent activity heading links to it (`/system/api-exchanges?direction=incoming`, behind `admin.system.outbound-exchange.list`) only for a reader who holds that capability; others see no link, because the page would refuse them. Connecting another app sits in a fold.
- In every state the panel ends with an "AI Connect settings" link to this page, and says the apps stay connected while the person is signed in to the browser where they switched them on (a connection another browser switched on lists as on while that browser's session lives).
- The panel follows the person's own changes live through `AgentAccess::subscribe_connections` (approve, switch or revoke) and `Integration::subscribe_agent_activity` (a recorded request). When a session ends (sign-out, termination or a pruned expiry), only the people whose connection that session holds are woken. `AgentAccess::subscribe_liveness` also wakes the open panel once a minute, so a holder session that lapsed before it was pruned still turns the tag grey.
- An impersonating or agent session sees neither prompt nor connections, only that AI apps are connected from the person's own account.

## Connect a local agent

Give your app this instance's MCP address and sign in through your browser.

| App | Add from your project folder |
| --- | --- |
| Claude Code | `claude mcp add --scope project --transport http bilibi "$APP_ORIGIN/mcp"` |
| Codex | Put `[mcp_servers.bilibi]` with `url = "<APP_ORIGIN>/mcp"` in the trusted project's `.codex/config.toml`, then run `codex mcp login bilibi` |

In Claude Code, approve the project server and open `/mcp` to sign in. Review Bilibi's consent page before approving. Approval switches the connection on in that browser. Turn it off to pause access, or revoke it to end the connection. The next request after switching off is refused.

After connecting and signing in, **start a new conversation in your AI app** before asking it to use Bilibi. Do this whether you used the page’s prompt or the manual setup above. If Bilibi’s tools do not appear, quit and reopen the app. Some clients can refresh tools while running; a restart is a fallback, not a requirement for every client.

See the current [Claude Code instructions](https://code.claude.com/docs/en/mcp) and [Codex instructions](https://learn.chatgpt.com/docs/extend/mcp?surface=cli). Codex's `mcp add` command writes user configuration; use the project file above for an isolated setup.

## Client registration

Each app supplies its own name and redirect URIs; Bilibi checks safety and matching rather than prescribing a callback path.

- `POST /oauth/register` accepts JSON `redirect_uris` and optional `client_name`, `grant_types`, `response_types`, `scope` and `token_endpoint_auth_method`. It returns HTTP 201 with an unpredictable `client_id`, issue time and accepted metadata. It supports only public clients (`none`), the authorization code, device code and refresh grants, and `bilibi` scope.
- An app with a browser callback registers for `authorization_code` (the default) with its `redirect_uris` and `code` responses. An app without one (a cloud app, a bot) registers `grant_types` of `urn:ietf:params:oauth:grant-type:device_code` (with `refresh_token`) and no `redirect_uris`; its `response_types` are empty. An app may ask for both. Registering for neither grant is `invalid_client_metadata`. The returned `grant_types` always include `refresh_token`, listed or not, because every connection is issued one. Missing app names display as **AI app**. Unknown extension metadata is ignored; secrets and unsupported authentication are refused.
- Redirect URIs, required for the authorization code grant, must be HTTPS or HTTP loopback (`localhost`, `127.0.0.1`, `[::1]`). Any path is allowed at registration. HTTPS matches exactly; HTTP loopback matches the host, path and query exactly while allowing any port ([RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3)). The actual callback must match exactly at code redemption. Fragments, credentials, wildcards and custom schemes are refused. The target clients use HTTPS or loopback; no custom scheme is needed.
- A non-URL client ID must already be registered before authorization. Registration alone cannot create a grant. The person still consents, and PKCE proves possession during code exchange.
- The authorization-server metadata advertises both `registration_endpoint` and `client_id_metadata_document_supported`. The [current MCP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration) prefers metadata documents; DCR remains for compatibility. [Codex](https://learn.chatgpt.com/docs/extend/mcp?surface=cli), [Claude Code](https://code.claude.com/docs/en/mcp) and [ChatGPT](https://developers.openai.com/plugins/build/auth) support this discovery.
- Metadata client IDs must be HTTPS URLs with a path, no credentials, fragment, query or dot segments. Fetches use `base/integration` with public DNS addresses pinned for the connection, public TLS roots, no proxy or redirects, a five-second timeout and a 16 KiB limit. Invalid or unavailable documents fail closed. The document must have a matching `client_id`, `client_name`, safe `redirect_uris` and public-client authentication. ChatGPT's plural authentication-method field is intersected with `none`. Valid documents cache for up to one hour, respecting `no-store`, `no-cache`, `max-age` and `Age`; the default is five minutes. Cache-miss fetches have a node-wide OAuth request limit as well.
- Registration receipts are stored in `core_agent_oauth_clients`. Every DCR request prunes at most 100 registrations that were last used over 30 days ago and have no connection that is live or ended in the last 30 days, so an app that still holds its client ID for a current or recent grant can renew. The 30 days is fixed, not a setting. Receipt writes and pruning are pre-authentication lifecycle housekeeping, like device receipts. They assert no tenant or person. Consent and grant actions remain audited business mutations.
- Migration `004-client-registration` deletes the retired setting. Existing access and refresh tokens retain their consented client binding until expiry or revocation. Their use never admits a new authorization for an unregistered ID. Migration `008-pending-authorization` removes old pending codes because development databases are disposable, then stores consent on the code until exchange creates the connection.

## Agent plugins

`src/plugin/` builds the downloadable package that connects an agent harness to this installation's `/mcp` edge. The settings page remains AI Connect and does not name a harness. Its prompt is how an agent connects itself; the ZIP is only for a ChatGPT administrator.

The plugin is thin. MCP, `/api/v1`, OAuth and the agent registry remain in Base and Web; this module owns OAuth registrations, grants and connections alongside the package builder, archive, download and exporter. The manifest format and file layout stay in one adapter per harness.

### Package builder

- The package is named after the instance's address (`try-bilibi-app` and `bilibi--app-example-com`, for example; `Instance::server_name`). The MCP server entry, workflow skill, every skill prefix and archive carry that name so several instances do not collide in one harness.
- `Connection` uses the canonical `APP_ORIGIN`, the `/mcp`, `/oauth/authorize` and `/oauth/token` addresses, the `bilibi` scope, PKCE S256 and automatic public client registration. It refuses anything except a bare HTTPS origin.
- The `<name>` workflow skill uses the generic tools and every registered app tool, identifies the instance, and carries the agent self-report rule from ADR 01.
- The `<name>-setup` skill states the connection facts as the prompt does: the server and its name, how sign-in works, where the AI switch is, and the `hello` check.
- The builder generates one skill per MCP App and per guide in the Agent API registry. Guide bodies remain live behind the guide tool and never enter the package.
- The workflow opens with `bilibi_agent_api::BUSINESS_CONTEXT`. `REVIEW_INSTRUCTIONS` supplies the shared editable-review, instance-banner and explicit-approval contract to MCP initialization, plan and commit descriptions, and the plugin workflow.

### Harness adapters

- A `Harness` names its stable key and display name, derives the archive name from the package, and lays out the manifest, MCP configuration and skill files.
- Adapters know formats only. They never read settings, scopes or the registry, and they do not own a settings tab.
- ChatGPT (`src/plugin/chatgpt.rs`) emits `plugin.json`, `mcp.json` and `skills/<name>/SKILL.md`. The ZIP nests them under the package name; the exporter writes them at the folder root.

To add a harness:

1. Add `src/plugin/<harness>.rs` implementing `Harness` for its names, archive name, manifest, MCP configuration and skill layout.
2. Add it to `HARNESSES` in `src/plugin/harness.rs`.
3. Submit its `Download` contribution in `src/plugin/contributions.rs` with the harness key as the operation. Do not add a settings tab.
4. Run the exporter, unzip the archive and check the files.

The builder, archive and exporter do not change when a harness is added.

### Download and exporter

- AI Connect remains at `/settings/ai-connections`; the plugin code serves no settings page.
- The ChatGPT ZIP stays at `/settings/chatgpt-plugin/download`. Every request rechecks the person's own session and HTTPS origin; signed-out requests go to sign-in, impersonation or an agent facet gets 403, unexpected query fields get 400, and an HTTP `APP_ORIGIN` gets 409.
- A public installation needs an HTTPS address ChatGPT can reach and automatic OAuth registration. A LAN or VPN installation also needs OpenAI's Secure MCP Tunnel because a VPN on a person's computer does not let ChatGPT reach Bilibi.
- The archive contains public configuration and skills only, with no token, credential, record or executable.
- `bilibi-web plugin-export --harness chatgpt --output <new-directory>` uses the same builder from `APP_ORIGIN`. It refuses an existing output directory, an unknown harness and an HTTP origin, and never publishes or registers the package.
- The exporter is not a client. The agent command line over `/api/v1` is `bilibi-axi` ([`apps/cli`](../../cli/README.md)).

## Injected identity

Company/person validation is injected, as the port plan requires. On every
issuance (`exchange`, `refresh`, `exchange_code`) the module reproves the
granting account through `base/tenancy.authentication` (tenant and account
must still authenticate) and each party facet recorded on the connection
through `base/tenancy.parties`. New connections record the staff actor's Person
facet and the absence of the customer-only organisation and affiliation facets.
Every issuance and bearer request requires the fresh actor's facets to equal them exactly. A suspended account, a retired Person, or a Person link changed since consent makes the grant `invalid_grant` (`invalid_token` at the bearer edge) without spending the presented token; the person connects again from the account as it now is. An account-wide password or 2FA reset calls the registered Base Session revoker in the same mutation. Every live connection is revoked and every access and refresh token below it is deleted and audited. The next bearer request gets `invalid_token`; the ended connection remains in My Settings. Desk changes do not rewrite an ordinary OAuth connection, but each operation and reviewed plan still proves its exact workplace. The User account binder supplies the identity facets to the browser session and to this module's bearer proof alike. This module runs no SQL against account, company or person tables; the schema references them only through scoped foreign keys (`migrations/001-agent-access.sql`).

## Audit

Company provider access tokens optionally use these same grants without OAuth issuance. Core User owns signature verification, the company trust, exact linked account and provider workplace; this module stores only a token digest and the configuration/link binding, ending with the provider expiry. A request with no company input runs in that provider workplace, never in the account's remembered browser desk. First use and revocation are audited; no raw JWT or claim set is retained. Every request and plan reproof checks the saved binding and live desk, so disabling or saving the provider, unlinking the subject or removing the desk invalidates earlier use. A revoked token cannot recreate its connection. See [provider access tokens](../user/sso.md#provider-access-tokens) for the HTTP selector and setup. Migration `core-agent-access-005-provider-access` adds these nullable grant bindings; like every connection, a provider connection works only while its browser-session switch is on.

Consent, refusal, owner revocation and account-reset revocation commit in their owning mutation. Every path records a bounded reason category (an account change that is not a password change, reset or administrator action says "your account was changed") on the retained connection and deletes the tokens below it; rows ended before migration `009-connection-end-reason` keep no reason. Token redemption, rotation, replay revocation and observation commit as actor kind `agent` with the granting account's ID, naming the connection in the change.
Receipt polling (`authorization_pending`, `slow_down`) is pre-authentication
housekeeping like a password-reset token and is not a business mutation.

## Walkthrough

Against a disposable database after the host's `migrate`, run

```sh
BILIBI_DISPOSABLE_AGENT_ACCESS_DEMO=yes DATABASE_URL=... \
  cargo run -p bilibi-agent --locked --example agent-access-walkthrough
```

It prints device start, pending, `slow_down` with the growing interval, review, approval, redemption and spent receipt; a device request bound to the MCP resource, its token accepted for that audience alone, a foreign resource refused and an unnamed request; digest-only storage; bearer claims and resource binding; provider access through the exact linked company's live staff desk; bounded held-company and held-desk refusals; an archive that finishes behind a held desk row and keeps the desk; agent dry-run stability across an unrelated browser desk switch; write refusal after the explicit target desk is removed; observed IDs and the 20-entry limit; refresh rotation, replay revocation and its effect on every token; refusal; receipt expiry through explicit SQL time travel; the injected account proof refusing a suspended account; owner revocation and tenant isolation; the full PKCE consent/redemption/replay path for a registered client; the host throttle; the shared AI Connect connection list, switch-off, revoke, replacement and `PageContracts` paths; per-role permission caps across seal, plan, commit and confirmations; and the audit rows. It uses only its own disposable rows. Raw codes and tokens are never printed in full. This is an opt-in demonstration, not a test suite.

`observe` also keeps the newest 20 transport client labels in `observed_clients`, separately shown as "Client identity". Its observation audit carries both that label and any valid self-report from the same request. `exchange_code_from` is `exchange_code` with the host-observed `ClientIdentity` on its action audit; a later tool report cannot fill an earlier immutable action.
