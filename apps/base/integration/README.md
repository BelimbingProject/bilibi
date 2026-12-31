# Integration exchange log and outgoing transport

**Use it for:** every outgoing HTTP call, the log of incoming and outgoing exchanges, and checking where a connector's own socket (a mail server, a phone system) may connect.

**Not for:** an HTTP client crate (`reqwest`, `hyper`, `ureq`) of your own, or a connector socket or HTTP call to a configured host that is not checked by `ConnectorPolicy` and pinned to what it checked.

`base/integration` records incoming and outgoing HTTP exchanges in one log, `base_integration_exchanges`, and is the only outgoing HTTP client. Domain modules own request meaning, response parsing, retries and user-facing outcomes. API adapters own authentication and call the incoming recorder after dispatch. Business writes keep using the ordinary mutation audit. Exchange logging uses an independent connection so an HTTP exchange remains recorded if the caller’s transaction rolls back.

The service is `base/integration.exchanges` (`Integration`).

An incoming request made by an AI bot also records what it operated on, `Incoming::targets` (`agent_targets jsonb`, migration 006): one `Target` per operation with its registry key, the record kind its key belongs to (`Records::kind_of_operation`), a count and, for exactly one record, its id. It holds kinds and ids only, never names or values; the reader's panel looks a name up with its own access. Rows recorded earlier have an empty list. At most 20 targets are kept per row.

A person's own agent requests are theirs to see without a capability: `own_agent_activity(client, scope, limit, exclude_operations)` lists the newest incoming requests recorded under one of the account's agent connections (tenant and user from the scope, scanning at most the newest 1,000 incoming rows via the timeline index and skipping excluded protocol/chat polling operations in SQL before applying the limit), `own_agent_last_use` gives each connection's latest request time, and `subscribe_agent_activity` wakes a live panel when `record_incoming` stores a request with a connection id. Both reads use partial indexes over incoming rows with a connection id: `base_integration_exchanges_agent_timeline_idx` lets `own_agent_activity` read its newest 1,000 rows in order with bounded work, and `base_integration_exchanges_agent_activity_idx` serves `own_agent_last_use`, so the status bar's per-page render does not scan the tenant's whole exchange log. The status bar's AI tag (Core Agent Access) is the reader. An operator's view over everyone's exchanges stays `list`, behind `admin.system.outbound-exchange.list`.

## Outgoing calls: use `send`/`stream`, not `reqwest` directly

```rust
let reply = integration.send(
    Origin::User(&scope),
    &Call { system: "partner".into(), operation: "items.fetch".into(),
            owner_type: Some("domain/orders".into()), owner_id: Some(order_id), ..Call::default() },
    Outgoing::get(url).header("Authorization", token),
).await?;

// Installation-wide reference data has no tenant or person, and streams
// straight into the caller's file without holding the body.
integration.stream(Origin::System,
    &Call { system: "geonames".into(), operation: "reference.download".into(), ..Call::default() },
    Outgoing::get(url).max_body_bytes(500 << 20), &mut file).await?;
```

`Origin::User` is a session scope, `Origin::Principal` a queued job's
`SystemScope` (tenant-owned, no person) and `Origin::System` tenantless
traffic. One row describes the complete logical call: retries are off and
belong to the owner. A 4xx/5xx is an ordinary `Reply`; only transport failures
are `Failure::Transport` (`timeout`, `connect`, `redirect`, `body_limit`,
`sink`, `transport`), recorded before they return. Buffered replies stop at
`max_body_bytes` (10 MiB by default); `stream` writes chunk by chunk with the
same bound and leaves cleanup of a partial target to the caller. The whole-call
timeout defaults to 30 s. `Failure::Invalid` (bad metadata, URL, non-HTTP
scheme or header) sends and records nothing. `Failure::Unrecorded` means the
remote system may have acted but the row could not be written: never treat it
as permission to repeat a consequential command. HTTPS trusts the public roots
only. `Outgoing::trust_system_roots()` also trusts the server's own store
(`/etc/ssl/certs`, where `update-ca-certificates` puts a private authority), for
a call to an address the operator chose; the release transport uses it so an
instance on a private name is reachable. Redirects are followed unless
`Outgoing::no_redirects()` is set, which returns a 3xx answer as the reply so a
credential header is never sent on to another address. When the next host is
known and must not see the credential, use `Outgoing::redirects` with a
`RedirectPolicy` instead of a private client: only the listed HTTPS hosts are
contacted, private and local addresses are refused, credential headers are
removed when the host changes, and the exchange row keeps the original URL.
The `Location` target, including a signed download query, is not stored.

For URLs supplied by an untrusted caller, use `Outgoing::public_https()`. It accepts HTTPS only, resolves the host once, refuses non-public addresses, pins the accepted addresses for the TLS connection and disables proxies and redirects. Public certificate roots still verify the original host. Set a short timeout and body limit for metadata documents; never fetch an untrusted URL with the ordinary redirecting client.

For an HTTP call to a server a tenant configured (a phone system's recording download, which may sit on a private network the operator opened), `public_https` refuses the private address. Check the host with `ConnectorPolicy` instead and pin the call to what it checked: see [HTTP to a configured server](#http-to-a-configured-server-outgoingpinned).

## Connector sockets: `ConnectorPolicy`

A connector that speaks its own protocol to a server a tenant configures (IMAP, SMTP, a phone system's manager interface) opens a TCP socket, not an HTTP call, so `public_https` cannot guard it. Without a check, a tenant administrator could point it at the loopback, the installation's private network or a cloud metadata address, and read from its health codes which internal addresses answer. `ConnectorPolicy` is the installation's check, applied when connecting, not only when saving, so a name cannot be re-pointed after it was accepted.

```rust
// On the connection or transaction you already hold.
let policy = ConnectorPolicy::load(&settings, client).await?;
// On the blocking thread that connects, right before connecting.
let destination = policy
    .resolve(&host, port)
    .map_err(|Unusable| Failure::DestinationRefused)?; // report DESTINATION_REFUSED
let tcp = destination.connect(timeout)?; // only the checked addresses, one time limit in total
```

- `resolve` asks the system resolver once and checks **every** address the name gives, up to the first 16 distinct ones (the only ones a connection may use); one refused address refuses the destination. `Destination` holds only checked addresses and has no name: `connect` tries them in order within one `timeout` in total, however many there are, and a library that dials by itself (an SMTP client) is given a checked address from `addresses()` as its server while TLS still verifies the configured name.
- An address is admitted when it is public (the conservative global-unicast test `public_https` uses), when it is private (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`) and the operator turned on `integration.connector_private_networks`, or when an entry of `integration.connector_allowed_destinations` covers it.
- Never admitted, whatever the operator lists: unspecified (`0.0.0.0/8`, `::`), multicast, broadcast, link-local (`169.254.0.0/16`, `fe80::/10`) and the cloud metadata addresses outside them (`fd00:ec2::254`, `100.100.100.200`, `192.0.0.192`). Loopback, shared (`100.64.0.0/10`), documentation, benchmarking and reserved ranges are refused unless an entry names them. An IPv4-mapped IPv6 address is judged as its IPv4 form; NAT64 and 6to4 forms are not public.
- A connection kept open between uses (a phone system's event stream) asks `policy.admits(host, peer)` with a freshly loaded policy before each use, so a policy the operator tightened ends it.
- Every failure before connecting is the one `Unusable`, which carries no reason: a name that gives no address, an address outside the policy, an empty host and port 0. A connector reports it as the one code `DESTINATION_REFUSED` (`destination_refused`), decided before anything is sent. It must not map any of these to a code of its own, such as `unreachable`: a tenant who could tell "no such name" from "a name that resolves to a forbidden address" could enumerate the installation's internal DNS names without making a connection. `unreachable` is only for a checked destination that did not accept in time.

### HTTP to a configured server: `Outgoing::pinned`

A connector that sends HTTP to a tenant's server (a recording download, a lookup that carries a password, or the URL such a lookup returns) checks the URL's host and port with `resolve` and pins the call to the result. Never send to a checked name without pinning: the ordinary client resolves the name again, and a name the tenant controls can answer the check with a public address and the connection with a private or metadata one (DNS rebinding).

```rust
// On the blocking pool, right before sending; port is the URL's port or its scheme's default.
let destination = tokio::task::spawn_blocking(move || policy.resolve(&host, port)).await?
    .map_err(|Unusable| ConnectorError::DestinationRefused)?; // report DESTINATION_REFUSED
let reply = integration.send(origin, &call, Outgoing::get(url).pinned(&destination)).await?;
```

- The call connects only to `destination.addresses()`; the URL's host is never resolved again. A name that now gives another address, or none, changes nothing.
- Proxies and redirects are off: a 3xx is the reply. A `Location` the server returns is a new URL: check its host and pin it like the first.
- TLS still verifies the URL's host: against the public roots, and also the server's own store when the call asks `trust_system_roots()` (a private phone system whose authority the operator installed). The store is read once per process.
- `Failure::Invalid`, sending and recording nothing: a URL whose port is not the checked one, or whose host is an address the check did not admit.
- `public_https()` and `pinned` replace each other: the last one set applies.

| Global operator setting (System Settings, group Connectors) | Default | Meaning |
| --- | --- | --- |
| `integration.connector_private_networks` | `false` | `true` admits the private ranges above. |
| `integration.connector_allowed_destinations` | `[]` | At most 200 entries: `host` or `host:port` (a name: every address it resolves to is admitted), `a.b.c.d[/len][:port]` or `[v6[/len]][:port]` (an address or block). No port means any port. Anything else is refused when saved. |

Proof: `examples/connector-destinations-walkthrough.rs` (in `scripts/run-walkthroughs.sh`) sets both settings as the operator on a disposable database and checks each class above, IPv4-mapped forms, names that resolve to local addresses, a name that gives no address getting exactly the refusal a forbidden name gets (with private networks closed and open), a public address admitted, an allowed name, address and block connecting to a local server on the checked address only, an allowed address that does not answer giving up within its one time limit, ports, a kept connection re-checked with `admits`, an HTTP call pinned to a checked address reaching it while its URL's name now resolves to an internal service (and never resolving the name again, not following a redirect, refusing an unchecked port or address), and the refused setting values.

## Customer-hosted scorers

A reviewed Platform module or reviewed Extension contributes one `Scorer` under `SCORERS`. Customer-code Extensions are refused at boot. The contract fixes one event name, the exact field keys that leave, tenant consent/destination/signing-secret setting keys, a timeout and expiry, one action key, and each typed result's fixed JSON input. The three settings must be editable tenant definitions: boolean consent, a plain string destination and an encrypted string secret. This is the reviewed connector boundary; a reply supplies no action name or input.

The installation owner admits exact destinations through the global `integration.connector_destinations` JSON array in System Settings. Each entry must be distinct public HTTPS with no credentials or fragment. `Integration::score` rechecks that policy, the stored tenant consent override, destination and secret before sending and again before releasing a decision. It always uses `Outgoing::public_https`, disables redirects and proxies, pins public DNS answers, applies the contributed whole-call timeout and limits a reply to 16 KiB. Removing the destination, clearing consent, or clearing/rotating the secret revokes later and in-flight decisions.

The JSON request is `{delivery_id, expires_at, event, fields}`. `event` is the contributed event name; internal event keys and record subjects never leave. `fields` contains every contributed key exactly once and no other key. The opaque delivery id is a truncated HMAC of the tenant, scorer and internal deduplication key. Headers are `Bilibi-Delivery`, Unix-seconds `Bilibi-Expires`, and `Bilibi-Signature: v1=<lowercase hex HMAC-SHA256>` over `expires_at + "." + exact_body_bytes`. The customer service rejects an expired request and deduplicates on `delivery_id`.

The typed reply is a JSON object containing exactly two string fields, `delivery_id` and `result`. The delivery id must match and the result must be one of the contributed values before `score` returns its fixed `ScoreDecision { action, input }`. The connector invokes that action through its ordinary owner contract and uses the decision's delivery id to correlate the action. The delivery receipt prevents a duplicate event from invoking it again. A repeated event never sends or releases the choice again.

`base_integration_scorer_deliveries` is the durable delivery receipt: tenant, scorer, a one-way event-key digest, opaque delivery id, exchange id, state, HTTP status, typed result or bounded refusal code. It stores neither the internal event key, event fields nor the secret. Inserting `sending` before the call gives at-most-once delivery; an interrupted or repeated delivery is uncertain and withheld rather than resent. The ordinary Integration exchange row remains the one HTTP measurement and retains no scorer payload.

The Platform supplies this reusable boundary and an executable walkthrough. The first real customer scorer will supply the production event and action binding.

## Incoming calls

```rust
integration.record_incoming(&scope, &Incoming {
    method: Some("PATCH".into()), endpoint: Some("/api/companies/17".into()),
    operation: Some("company.update".into()), response_status: Some(403), duration_ms: Some(12),
    connection_id: Some(connection), agent_id: Some(agent), run_id: Some(run), ..Incoming::default()
}).await?;
// A job for a tenant, with no person:
integration.record_incoming_principal(&system_scope, &Incoming {
    operation: Some("job.deliver".into()), response_status: Some(200), ..Incoming::default()
}).await?;
// A credential that resolved no tenant (refused, unknown, expired):
integration.record_incoming_system(&Incoming { method: Some("POST".into()),
    endpoint: Some("/api/v1/operations".into()), response_status: Some(401), ..Incoming::default() }).await?;
```

Call once after dispatch, including refused and failed requests. An edge open to callers with no credential must not write a row for each refusal that proved nothing: a row stays until retention deletes it (180 days by default), so count those instead, as the agent edge does (`apps/web/README.md`). The tenant and user come only from the sealed scope. A principal row takes the tenant from `SystemScope`, has no user, and appears in the same tenant exchange list with the same bounds and payload retention. A system row asserts neither tenant nor user, and only the platform operator can see it. Connection, agent and run ids are observations,
never authority. `agent_self_report` is the agent's shape-checked
`harness/model-version-effort` (`bilibi_tenancy::SelfReport`), and
`agent_self_report_malformed` records that the caller sent one that failed the
check and was dropped; never set both. The exchange list and detail show it as
"Model (as reported)" (or "Malformed, dropped"). An omitted method or duration stays unknown; no status and no
error class records `unknown`; an operation key stands in for the endpoint when
there is no HTTP path. Out-of-range status, negative duration or over-long
fields refuse with `Error::Invalid`.

## Privacy

Every stored endpoint loses URL credentials, the query string and the
fragment; do not put secrets in path segments or observational ids. Raw error
messages are never stored (`error_message` is generic). Bodies and headers are
kept only with `retain_payload: true`, as `{"kind":"json","value":…}` previews:
keys naming authorization, cookie, password, secret, token, api key, credential
or signature are `[redacted]`, every string value is `[omitted]`, numbers,
booleans and structure stay. Non-JSON or streamed bodies, and previews over
32 KiB, record only `{"kind":"omitted","reason":…}`. `payload` redacts again
on read (`redaction::inspect_stored`).

**Data-subject requests.** The `base/integration.previews` store under [`base/personal_data`](../personal_data/README.md) lists a saved preview that holds a requester's email, or a phone's digits however formatted, as a candidate; only a confirmed one is exported or erased, and erasure replaces its whole path, headers and bodies with `[erased]`, cuts its endpoint to scheme and host, and erases an operation that is a copy of the path (an incoming call without an operation name). Locate searches the endpoint and operation too. Previews still expire after `integration.payload_retention_days`.

## Reads, deletion and retention

`list`, `get`, `payload` and `delete` take the session scope and authorize on
every call: `admin.system.outbound-exchange.list`, `.payload.view` (with list)
and `.delete` (with list). These are tenant capabilities; Auditor and System Viewer get
list only. A tenant sees its own rows; only the platform operator scope widens
to all tenants and system rows, and it never bypasses the capability. `list`
takes a `Filter` (direction, outcome, one search across host/path/operation,
status, user and agent ids, exact status, actor, UTC `since` and exclusive
`until`) and page sizes 25/50/100/300. Deletion is an audited mutation
(`base/integration.exchange`) carrying metadata only.

AI Connect shares the read paths through `base.integration.exchange.list` (page sizes 25, 50, or 100; AI Connect caps `page_size` at 100), `base.integration.exchange.get` and `base.integration.exchange.payload`. `base.integration.exchange.delete` (`Pending::None` on `base/integration.pages` for `/system/api-exchanges/{id}` deletion) cannot be undone and requires a person presenting the typed confirmation phrase; AI Connect calls are refused.

`list` never counts or skips the whole log. It counts a filter's rows up to `LIST_CAP` (10,000); past that `Page::more` is set and the pager reads "of 10000+ results" (`PageCounts::or_more`). Pages stop at the cap, so the skip is bounded too: older rows are reached by narrowing the period or the search. A tenant's read is an equality on `tenant_id`, which the timeline index serves; only the operator's every-tenant read names no tenant.

Recording is a machine measurement on an independent connection, outside the caller's transaction and outside mutation capture; pruning runs on the scheduler job's connection and is captured, as below. The global operator setting `integration.payload_retention_days` (default 30) drives the contributed daily schedule `base/integration-payload-retention` (03:17 UTC, forbid overlap), which clears previews and keeps metadata, per tenant in batches: a preview a legal hold names stays (checked under the hold guard), and each cleared preview is an audited change by the scheduler. The same job then deletes whole exchanges older than `integration.exchange_retention_days` (default 180, 1 to 3650), oldest first in batches per tenant (`prune_rows`). A row a legal hold names stays. Like recording, this expiry writes no audit row; a person's `delete` is the audited one. The job finds rows that still hold a preview through the partial index `base_integration_exchanges_payload_idx` (migration 007) instead of walking the log. Like every contributed recurrence it runs as installed; a person can disable it on `/system/schedule`. The schedule deletes for good, so it waits until a person enables it or saves both keep times.

## Runtime evidence

`examples/integration-walkthrough.rs` runs against a disposable database (`BILIBI_DISPOSABLE_INTEGRATION_DEMO=yes`, `DATABASE_URL`, after `bilibi-web migrate`: it installs the fixture, which needs the tables) with a local fixture server: retained/redacted preview, HTTP error, body limit, streamed download, connect failure, timeout, tenant and system incoming rows, every visibility and capability gate, audited deletion, payload pruning, AI Connect exchange operations and page-contract deletion.

`examples/scorer-walkthrough.rs` uses a fresh disposable database and a fixture receiver on `127.0.0.1:18464`. Set `BILIBI_SCORER_FIXTURE_URL` to a public HTTPS URL that forwards the request to `/score` on that listener with its headers and body intact. The example also needs `BILIBI_SETTINGS_KEY`, `BILIBI_DISPOSABLE_SCORER_DEMO=yes` and `DATABASE_URL`. It checks the signed envelope at the receiver, invokes the Pick Lists owner's create operation as a granted automation principal, and reads the new value back. It also checks duplicate suppression, extra-field refusal, consent revocation while the receiver holds a valid reply, and payload-free receipts.

## Inbound webhooks

`webhooks.rs` is the contract between a module and the host's `/webhooks/{identifier}` boundary (`apps/web/src/webhooks.rs`). Contribute `Webhook { identifier: PRINCIPAL, name, service, receives_deliveries: true, default_verified_delivery_limit }` to `WEBHOOKS`; `name` is what staff call the sender, and the service is a `WebhookService(Arc<dyn WebhookHandler>)`. The same module must declare `PRINCIPAL` in its Authz vocabulary: boot refuses a principal declared by another module, one with no capabilities, and one with any capability that is not a tenant capability. The principal holds the capabilities it declares unless a tenant denies one, so a receiver needs no separate grant row. A receiver may set `default_verified_delivery_limit` to a higher default for its verified POST burst; an explicitly stored operator `webhooks.rate_limit` always wins, even when lower. Challenges never use the receiver default. A challenge-only registration uses `receives_deliveries: false` and `default_verified_delivery_limit: None`; a verified POST to it is refused.

`verify(db, delivery, tenant)` authenticates the raw delivery - exact bytes, all headers, attributed sender and the resolved public-site tenant - and returns an opaque proof without business effects. It must refuse a signed tenant that differs from `tenant`, before credential lookup and verified admission. Only after `verify` succeeds and the verified-delivery limit admits the call does the host rehydrate `PRINCIPAL` in that tenant and seal its `Scope`. `handle(db, scope, delivery, verified)` receives that scope and the request's unit, and rechecks the proof tenant against the scope. The handler opens and finishes an audited `MutationBoundary` transaction for each independent provider item; a simple delivery opens one. This keeps already accepted items durable when a later independent item asks the sender to retry. Each write and audit row is attributed to the receiving principal. The scope exists only for this verified request, and the handler receives no cookie, token or secret from the host.

The owner rechecks every capability inside each mutation transaction in its ingest facade or port. The sealed principal can hold only the capabilities its principal declares, and a tenant's direct deny still wins. Do not depend on a schedule to make the owner record. A queue job is an allowed retry only when the handler starts it transactionally with the delivery log or owner row that makes the accepted work durable.

Handlers that support provider subscription requests (such as Meta's `hub.challenge`) also implement `challenge`, receiving `Challenge` (parsed query pairs, headers, sender and resolved public-site tenant) and returning bounded ASCII challenge text (`200 OK` plain text); the default refuses `GET`. A permanent verification or handler refusal gets `403 {"error":"delivery_refused"}`. `DeliveryError::Retryable` (from `verify`, `handle` or `challenge`), a callback panic, a rate limit, an unreadable body or a host failure before the owner commits gets `503 {"error":"delivery_unavailable"}`, so the sender retries. Once `handle` returns success, the host answers `202` even when its separate host action audit fails: the owner's mutation and its principal-attributed audit have already committed, and an unchanged retry may be permanently refused by the receipt. Handlers never see or control the HTTP response, and `DeliveryError` carries no owner message.

**What the tenant sees.** Every registered receiver is listed under **Callback addresses** on **Administration → Public site**, and by `base.public.callback.list` for agents: its full address to give the provider, when the provider last checked it (an accepted `challenge`), when the last verified delivery was accepted, and why the latest attempt was refused while nothing of the same kind succeeded since. A connector links there instead of building its own readiness page. The host notes each outcome with `Integration::note_callback` in `base_integration_callback_status`, one row per tenant and receiver, never a body, header or sender. A repeat of the same outcome within ten seconds is not written, and an address only opened in a browser (a `GET` with no query) is not noted. The specimen is listed only while its secret is set.

**History.** Each address's **Call history** action opens **API exchanges** on its incoming calls of the last 90 days (`Callback::history_path`). The host writes one exchange, owned by the public site's tenant with no person, for each proven delivery and address check; refusals of a sender that proved nothing are not there, only in the latest refusal above ([Web](../../web/README.md#webhooks-srcwebhooksrs)). A tenant sees its rows with `admin.system.outbound-exchange.list`, which also shows the action: Core Administrator, Auditor and System Viewer hold it, and Tenant Owner does not. Rows are kept for `integration.exchange_retention_days`.

`reference_webhook.rs` is the specimen at `/webhooks/integration-reference`. It declares the `integration-reference` receiving principal, which holds `integration.webhook.ingest`. HMAC-SHA256 covers `"{tenant}.{timestamp}.{nonce}." + body` in `X-Bilibi-Signature` (lowercase hex), `X-Bilibi-Timestamp` is within ±300 seconds and `X-Bilibi-Nonce` is claimed atomically, once across all tenants, in the handler's audited transaction, so a replay is refused while a delivery the host rate-limited after verification can be retried unchanged. The signed tenant must equal the hostname's tenant during verification and is checked against the sealed scope again during handling. A receipt keeps the nonce needed to spot a repeat and an audit ID, never the body, its digest, sender numbers or names. The secret is `BILIBI_REFERENCE_WEBHOOK_SECRET` at boot because Settings releases an encrypted value only to an authorized scope; unset, it refuses everything. Production owners resolve credentials from their own definitions.

Run the existing public-site walkthrough with a fresh disposable database, `BILIBI_REFERENCE_WEBHOOK_SECRET`, `DATABASE_URL`, `APP_ORIGIN` and `--sender-admission`. It sends a valid delivery, a bad signature and a replay, then proves that only the valid delivery wrote, its mutation is attributed to `integration-reference`, the replay receipt contains no request payload, and the bad signature wrote no owner row. It also proves that the reference receiver's declared default admits a 500-delivery burst, an explicit lower operator limit overrides it, a tenant mismatch does not consume the destination tenant's verified capacity, and a host action-audit failure after the owner commit keeps the accepted response and receipt.

## API exchanges

Open **Administration › System › API exchanges**.

`/system/api-exchanges` and `/system/api-exchanges/{id}` (`src/web.rs`,
`templates/`, service `base/integration.pages`). The list runs the shared flexible table
over the built-in columns, direction tabs, outcome select, one search, page
sizes 25/50/100/300 and the shared period filter; calendar days follow the
actor's display mode and, in local mode, the zone the `BrowserTimeZone` hook
reports, with an unresolvable range listing nothing and saying why. The
operator scope sees every tenant and the system rows. The column arrangement uses Grid `PageColumns` and is remembered per account. Scalar metadata shares the detail schema through `with_record_slots`; Endpoint, Outcome, Direction, Owner and the remaining facts are optional columns. Outcome is Success, Refused (Bilibi answered and refused the caller, such as an MCP `isError` result or a JSON-RPC error over HTTP 200), HTTP error, Connection error, or Unknown. Retained payloads are structured content and stay on the detail page. The detail page inspects the retained payload only on an
explicit click behind `.payload.view`, deletes behind a confirm dialog and
`.delete`, and returns to the list afterwards; a refusal is a flash. To see
rows, run the walkthrough above against the app's database.

`client_identity` records the edge-observed client label separately from the agent self-report. The host bounds it to 255 printable ASCII characters; Exchanges shows it as "Client identity". It is transport evidence, never authority.
