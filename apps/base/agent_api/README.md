# Operation contracts

**Use it for:** exposing an operation to agents (`/api/v1`, MCP) and to pages as one operation contract, and the review card for agent writes.

**Not for:** an API endpoint, MCP tool or page-only write path of your own.

Every action that reads or changes business data is one operation contract here, and it does not know who calls it (ADR 01, `docs/architecture/decisions/01-agent-first-operations.md`). `/api/v1` and `/mcp` call contracts for agents; pages call them through [Pages as callers](#pages-as-callers). The module keeps its historical name.

Use the `base/agent_api.registry` service for search, describe, guide and read
dispatch. Definitions are discovered through the typed `Definitions` consumer
in [src/lib.rs](src/lib.rs); module owners contribute their operations and guides
with the registry's `Contribution` and source `Provenance`. No central host list
or module-specific endpoint is needed. [src/reference.rs](src/reference.rs) is a
complete non-business contribution example.

A reviewed write handler can declare `local_script_action` if its effects stay within the installation. One that sends data outside declares `outbound` instead (an `Outbound`: what the destination is and every data field it can send) and implements `resolve_outbound`, which returns the `OutboundSend` (destination and data fields) this input would send, read under the same lock its `commit` takes. An action is one or the other, never both. Watchers also requires the owner’s registered Watcher action and checks its normal contract and permissions.

An approved tenant script validates its complete selection through `Registry::preview_script_calls` before the first effect and applies it through `commit_script_calls` on the caller's existing `MutationTransaction`. Each call is a `ScriptCall` (operation, input and the approved `OutboundTerms` when its owner is outbound). Both methods admit only `local_script_action` owners and `outbound` owners whose resolved send stays within those terms (the same destination, no data field beyond them), checking again right before each commit; otherwise they refuse with `script_outbound_refused`. Queued runs that commit through the job door call `check_outbound_call` on the action's transaction before the commit. Both methods reject step-up and unavailable channels, and repeat each operation's schema, capability, preview and owner commit checks. Script engines never call a handler directly or open one transaction per selected action.

Known limit: on an AI connection whose own company is withheld for its required sign-in, a script call that names another company is refused when its commit also files a document or an activity; it never writes to another company, and the same write passes in a plan.

Keys start with the contributing module ID with `/` changed to `.`. Operation keys need an additional segment. Guide keys may use the module prefix itself. Keys must be unique across operations and guides. Discovery rejects malformed metadata, foreign handler ownership, unsupported schema keywords, undeclared capabilities, and impersonation capabilities (`*.impersonate`).

A read that lists available actions can use the write capability by returning the write key from `ReadHandler::describes_write`. The same contribution must declare that key as a `SafeWrite` with the same capability. Other reads use read capabilities or `SIGNED_IN`.

**Everyday words.** People ask in their own words ("pay a supplier", "take away access"), so give each main operation two to five `keywords` of several words that say the job the way a person would. A keyword with a space in it is such a phrase, and search counts its words as part of the title. Leave them off rare operations: a phrase on everything ranks nothing.

Titles have a 120-character limit, summaries 500, guide bodies 8 KiB. A guide may include `{{contract:operation.key}}` to expand the current accessible operation metadata and schemas at read time, or `{{plan_limit}}` for the current installation plan limit. The guide marks inaccessible contracts as unavailable and returns an error if it cannot resolve the plan limit. Registry
entries retain source provenance and materialized schemas.

A read or safe-write operation may declare `capability: SIGNED_IN` for owner-authorized self-service. Reads must enforce their owner’s visibility and field restrictions in the handler. It is discoverable by authenticated accounts without a capability grant; its preview and commit must prove ownership of the target, or authorize the capability required for another owner's target. System principals are refused. Discovery, plans, page submissions and jobs apply the same admission. All other capability strings must name declared vocabulary keys.

Two more contract properties, both checked at boot:

| Field | Meaning |
|---|---|
| `channels` | `Channels::Every`, or `Channels::Only { channels, reason }` for an action that cannot work through some door (it needs a browser session, say). Never a way to keep a sensitive action from agents: that is the capability and step-up. A door the contract does not list sees it as unavailable (`channel_not_allowed`) and is refused on describe, call and plan |
| `step_up` | The Base Step-up operations (`bilibi_step_up::declare!`) its commit may ask for. Each must be declared; a read cannot list one. The owner's write still calls `StepUp::require`; listing the keys here tells every caller a code may be needed. `describe` shows both |

The host passes a fresh sealed `tenancy::Scope` authenticated through the live
account/session or credential owner. E1 deliberately uses the existing proven
account actor; K9 supplies Person/Organisation facets. The production OAuth/HTTP
adapters are the host's `/api/v1` edge (`apps/web/src/api.rs`) and `/mcp`
(`apps/web/src/mcp.rs`), the latter speaking the stateless protocol adapter in
[src/mcp.rs](src/mcp.rs): generic tools over this same registry and plan
service, with the host supplying a per-request `Session`. System scopes cannot
enter this API. Never deserialize a scope, infer an actor from operation input,
or cache reach across requests.

**A read runs on its door's unit of work (ADR 38).** The `/api/v1`, MCP, page and job doors pass their request or job `Db` to `Registry::read`. A `ReadHandler` normally implements `call(client, scope, input)` and reads through the supplied `OperationClient`. A handler that needs a started transaction declares `requires_transaction() -> true` and its `isolation`; the registry starts that transaction on the unit before calling it. Base Search and Base Records use this path with repeatable-read isolation, so grants and rows share a snapshot.

A handler whose owner needs the lazy unit itself, for example to open its own transactions, declares `on_unit() -> true` and implements `call_unit(db, scope, input)`. It can run through `Registry::read`, but `Registry::call_in` and `Registry::call_on` refuse it with `channel_not_allowed`. Normal owner refusals retain authorization decisions, while infrastructure failures roll back. MCP's `dispatch(db, registry, plans, session, message)` takes the request's unit beside the `Session` (scope, authority, step-up, reviews and optional `chat` transport).

`JobContracts::read(db, execution, key, input)` reads on the job's unit. A read handler that gathers other owners' reads calls `Registry::call_on(client, scope, key, input)` with its `OperationClient`; a transaction-required handler needs that client to carry an existing transaction. `Registry::call_in(tx, scope, key, input)` accepts an existing transaction directly, including for Base Search and Base Records. Both repeat admission and the logged capability decision on the caller's connection. The caller owns the existing transaction, including its isolation and completion. [Customisation discovery](../labels/README.md#what-can-be-changed-agents) is the first caller.

A bounded simulation can call `JobContracts::preview_principal` with a freshly authenticated system-principal scope. It checks that the principal is admitted to the job action, validates the input and capability, and calls the same owner preview in the caller’s transaction. The caller owns transaction completion and recovery. The caller must apply its reader's record and field access before returning any evidence, and must not expose an owner preview body that the reader cannot see. Watcher trials use this contract and require detached read dispatch through `Registry::read`.

On `Backend(UnrecoveredTransaction)`, a caller supplying the connection follows [Database's connection recovery contract](../database/README.md#transaction-continuations). The registry and plan service discard the connections they own. Job preview bounds its rollback attempt before returning that error, and job commit marks the caller's transaction poisoned if the owner preview returns it.

**On another tenant's setup.** A platform operator's agent passes `tenant_id` (`TENANT_ARGUMENT`) to MCP `read`, `plan` and `commit`, or in the `/api/v1` body. The door seals the scope for that tenant with `Plans::seal_tenant_setup` and wraps the credential authority with `Plans::tenant_setup` (`TenantSetup`), which proves the credential and then seals it again on the plan's own transaction. The contract, its schema, preview and commit are unchanged; Authz admits only that tenant's setup capabilities, and the write lands in that tenant's audit trail attributed to the operator ([ADR 36](../../../docs/architecture/decisions/36-operator-runs-tenant-setup-not-business-data.md)). A page that holds such a scope passes it as the `Call`'s scope; `PageContracts` wraps the browser session the same way. A setup scope plans on no workplace and is refused every `SIGNED_IN` contract.

Agent discovery returns operations and guides in `result`. The HTTP and MCP doors also return `pages`, with links to matching pages and their contributed sections. These links use the same page access rules as the top bar. [Page sections](../menu/README.md#make-a-page-section-searchable).

Search uses one fresh capability snapshot without per-candidate decision logs.
Direct deny wins over grants and `grant_all`; platform capabilities additionally
need explicit operator identity. Tenancy reproofs read the actor and agent grant live; owner standing additionally re-reads the installation bootstrap receipt and refuses impersonation. An agent holds only its own person's standing, and an owner-only write still requires its declared step-up policy. An agent reaches every capability its person
holds, administration included, and never more. The one exception is
impersonation (`*.impersonate`): an agent switching to another identity would
break "the agent acts as its person" in the audit trail, so it is never agent
reach and no agent operation may declare it. Sensitive writes ask the person
for a code through Base Step-up instead. Search defaults
to ten results and takes a `limit` up to `SEARCH_LIMIT` (50) at every door. The HTTP door and the command line also take a read/write filter and can include
unavailable entries. Describe and guide reads also check fresh reach.

For operations and guides, search uses up to 32 words from the first 255 characters. It ranks an exact key first, then an exact title, then an exact multi-word keyword. A key match requires the entire request to use the registered spelling, including case and punctuation. An exact title or keyword match uses the whole sequence of words, ignores case, and treats punctuation as word breaks. It can drop courtesy wording such as “Could you please” at the start or “please” at the end. For example, “Could you please alert me?” matches the title “Alert me” exactly.

Within each group, search scores word stems, prefixes and coverage across fields. When partial results have the same score, a result comes first if its full multi-word title or keyword appears as consecutive words in the request. For example, “Could you kindly alert me?” uses this tie-break to rank “Alert me” ahead of “Alert a colleague”. Search breaks any remaining ties by key.

Read dispatch validates the declared input, caps `page_size` at 100, asks normal
logged Authz authorization, then calls the owner handler. Owners continue to
call their scoped facade and enforce field restrictions. All direct writes are
refused. Unsupported writes remain discoverable. Supported `WriteHandler`
operations use the plan service below, sharing its audited transaction.

Record input properties use the owner’s [record field vocabulary](../ui/README.md#record-field-vocabulary): `fields::EMAIL.input(json!({"maxLength":254}))` supplies the label, type, choices or pick-list and personal-data class. Boot validates the `x-bilibi-field` reference and refuses disagreement, including a property with another key. Limits, required fields, null handling and operation-specific choice subsets stay in the contract. Read queries and write handlers remain separate.

The [schema dialect](src/schema.rs) accepts object/properties/required, string/enum/maxLength/format, integer/number/enum/minimum/maximum, boolean and array/items, plus title/description and the editor annotations below. Any typed node may declare `nullable: true` to accept JSON `null`. The root must be an object. An empty `items: {}` schema accepts any JSON value, including null, and leaves validation to the receiving contract. All other nodes require a type. Input objects refuse unknown fields unless their schema explicitly sets `additionalProperties: true`; the receiving contract must validate those fields before use. Validation returns dotted field paths, including array indexes. String formats are date, date-time with offset, and email. Nesting is bounded at discovery. Output schemas describe data without runtime enforcement.

Read text input with `text_field` and `optional_text_field` (trimmed; blank is empty or `None`) and refuse a field with `invalid(field, message)`, all in [src/input.rs](src/input.rs); the schema has already checked the types. For input with nested paths and multiple refusals, use `Reader`: it preserves text as submitted and accumulates messages under its prefix. Owner validation returns `FieldError` values; `invalid_fields` collects them into the operation refusal. `found` maps a missing record, `version` reads a positive version, and `preview_on` selects the door’s transaction or connection for a `PreviewOn` owner.

Use [json::Data](src/json.rs) for results and its `Restricted` variant for a
withheld field. The marker stores no original value and serializes only as
`{"restricted":true}`. `Data::restricted` replaces restricted field values
before they enter an output. Owners supply typed dates/times as ISO strings and
exact decimals as strings; Rust's JSON value type excludes functions and opaque
runtime handles. Pages carry page/page_size/total metadata. Every envelope has
the untrusted-content notice.

For a runtime walkthrough, prepare an isolated database (`DATABASE_URL`). Initialize the Dev instance role through the production seeds first; ordinary grant changes otherwise ask for a second factor nobody enrolled and the walkthrough stops with `StepUpRequired { reason: "not_enrolled" }`:

```sh
cargo run -p bilibi-web --locked -- migrate
BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production
```

Then run:

```sh
BILIBI_AGENT_DEMO=disposable cargo run -p bilibi-agent-api --example agent-walkthrough --locked
```

Set `DATABASE_URL` to that disposable database. This runs real `bilibi_web::App`
services and authenticates walkthrough fixture credentials. It prints search, schemas, guide,
restricted results, malformed input, unavailable entries, direct-write refusal,
live grant/revocation, cross-tenant denial, deny precedence and decision logs.
Temporary grants and sessions are removed on successful completion. This is a
manual runtime specimen, with no unit tests or assertions.

## Ready-made jobs

Modules contribute a `ReadyJob` under `READY_JOBS` with a unique key, title, task, weekday (Monday is 1) and local hour. AI Connect supplies the schedule and the instruction to prepare work for a person to review. See Core User's notification operations for examples.

## The connection check

`hello(instance, scope, message)` in [src/lib.rs](src/lib.rs) (and `Plans::hello` at the agent doors) is what every agent door answers to its connection check: the caller's message (at most `HELLO_MESSAGE_LIMIT` characters), the server name, the active working context (`tenant_id`, `tenant_name`, and `work_company_id` when a working company is active on the scope), `suggested_company_id` and `suggested_company_name` when an agent connection has no selected desk and can work in exactly one active operating company (pass the ID explicitly to operations accepting a workplace, subject to their own checks), `company_left_out` in place of that fallback when the connection's company is withheld for its required sign-in ([Core Agent](../../core/agent/README.md#working-in-another-tenant-or-company)), and for an agent scope the connection's effective `permission`, `permission_label`, `permission_cap`, `permission_cap_label` and `settings_url`. The agent doors add `today` and `weekday` (the company day, or the tenant day without a company), `user_name`, `modules` (installed module IDs), `plan_max_operations` and, for a selected company, `work_company_name` and, for either selected or suggested companies, when Currency is installed, `currency` (its base currency or null). The MCP adapter lists it first among the generic tools; the host serves the same body at `GET /api/v1/hello` (`apps/web/README.md`). It is not an operation contract: it needs no capability and, of business data, reads only the company's name, base currency and time zone, so it proves the transport and session. The AI states the reported level honestly and never claims a higher one.

## MCP agent and client labels

A model can report itself directly through any generic tool, with no local client configuration:

```json
{"name":"search","arguments":{"query":"companies","agent_self_report":"claude-code/sonnet-4.5-default"}}
```

The optional `agent_self_report` argument is available on `hello`, `search`, `describe`, `guide`, `read`, `plan`, `commit` and every app tool (`review_entries`, `open_software`): the host consumes it before the tool sees its input, and each tool's schema declares it. MCP connect instructions and tool descriptions ask agents to report known values only and omit unknown parts without asking. The example is a shape example, not a value to copy.

- The host consumes the argument before operation dispatch; it is never business input.
- The argument is the highest-precedence source of the report. Precedence, the shape check, what is recorded and the separate **Client identity** transport evidence are owned by the [host contract](../../web/README.md).

## Reviewed safe writes

Use `base/agent_api.plans` ([src/plans.rs](src/plans.rs)) for `preview` and `commit`. Supply a trusted `PlanAuthority` adapter owned by the credential service. It must authenticate on the supplied transaction, reprove account and party eligibility, and support `verify_unheld` / `credential_hold` (or hold the relevant credential/eligibility locks in `verify`) so `commit` and `submit` acquire caller credential/session holds and owner-reserved account credential locks (`OperationClient::reserve_account_credentials`) together in canonical `delegated credentials -> sessions` ID order before owner writes run. `PlanIdentity.credential_binding` identifies the OAuth connection, or the browser session for a session adapter; include impersonation identity and session when supported. Never populate it from operation inputs or cache an authenticated Scope across requests. The host's `Grant` adapter (`apps/web/src/api.rs`) is the production OAuth authority; the walkthrough supplies a real session adapter. The credential is rechecked before owner execution and again before the transaction commits. A browser write uses the session's chosen desk. An agent dry run resolves one workplace for the write. An explicit `company_id` can select a desk the account holds. Otherwise the plan uses the workplace already proved on its scope. A company-provider credential supplies its exact provider workplace. An ordinary Bilibi connection resolves the account's remembered or first live desk. Commit re-proves the workplace before running owners and again before saving their writes.

Set `WriteHandler::uses_selected_work_company` when a write must keep the connection's selected desk. The plan then refuses any step that would select a different desk. A later change of desk leaves the reviewed workplace in place. The caller must still have access there. Use `id` for the target record when the operation should check its capability at the selected desk.

A read, a plan preview and commit, and a job each decide a company-scoped grant against the operation's explicit `company_id`, else the workplace on the scope. Discovery (`search`, `describe`, `guide`) has no operation input, so it decides against that workplace alone. Owners still check whether the caller can reach the target. When an agent door (`/mcp` or `/api/v1`) or a plan preview/commit refuses with `missing_capability`, the response preserves its existing error code (`"code":"missing_capability"` on plan steps; `"error":"forbidden","reason":"missing_capability"` on top-level door refusals) and adds structured context (`capability`, `scope`, `scope_reason`, optional `company_id` and `work_company_id`, and a plain-language `hint`). Only static vocabulary metadata, the caller's own input `company_id`, and the caller's own active working company are reported, never confirming whether an inaccessible tenant, company or record exists.

Credential and workplace reproofs use a 150 ms transaction-local lock timeout. Lock timeout or deadlock becomes `Error::Backend(Error::Conflict)`: an initial reproof refuses before an owner runs, while a final reproof rolls back the owner's work. The [host contract](../../web/README.md#agent-edge-srcapirs) owns the HTTP and MCP response.

When an owner rejects an optimistic-concurrency version mismatch after tenant scoping and authorization have already succeeded, it can return `bilibi_agent_api::record_changed(current_revision)` (or `bilibi_database::Error::stale(current_revision)` inside a database helper or `tx.mutate`). Plan results, MCP tool errors and `/api/v1` `record_changed` refusals then include `current_revision` so callers can re-read or retry cleanly without guessing; non-revision conflicts (`Error::Conflict`) omit it. Never attach `current_revision` before tenant scoping and authorization succeed.

`PlannedOperation` refuses unknown wire keys. Dry runs and commits accept 1–20 ordered key/input objects by default, at most 1 MiB encoded, plus up to 8 MiB (decoded) of inline file content that a handler declares with `WriteHandler::inline_file_len`. The global `agent_api.plan_max_operations` setting controls the 1–100 operation bound. A batch above it is refused naming the current limit, and `hello` reports that limit as `plan_max_operations` so a caller can chunk on the first try. A dry run validates every schema and normal Authz capability and calls owner previews without changing business records. It returns the ordered operations, restricted review results and indexed errors. Returned operation inputs (for both valid and refused steps) omit schema-marked `writeOnly` fields, undeclared fields outside open objects, and any owner-redacted secret fields (`WriteHandler::scrub_input`); unknown operation keys return an empty input object. Keep the original request separately for approval and commit. `WriteHandler::bind_defaults` fills defaults that depend on the time now as a plan or review is built; commit does not fill them, so send the returned values (for write-only fields, the original ones).

A valid agent plan reports `may_skip_review` from the same permission check as commit. When `may_skip_review` is false, the caller shows the dry-run result and waits for the person’s explicit approval. When true, the caller can send `without_review: true`, including when every step declares `without_approval`. Commit takes the unchanged ordered operations directly. Bilibi does not attest that the caller showed the review or obtained consent. See [Permissions and confirmation links](#server-identity). Commit starts a fresh `MutationTransaction`, rechecks the credential, workplace, schemas, capabilities and every owner preview, then calls each owner on that same transaction. Every owner error, audit capture error or final identity failure rolls back all business writes and their transaction's audit rows together. [Grid's oversight probe](../grid/README.md#reads-inside-an-existing-transaction) owns its read audit boundary. Owner version checks still detect changed records.

**One key per write.** MCP and HTTP use `Plans::preview_for_door` and `commit_with_review_for_door`. Send the plan’s `request_key` with the same ordered operations on commit, including a retry after 2FA. Keep the key private. Use a new plan for a separate write, even when its values are identical. Card batches follow the [editable review contract](#editable-write-reviews).

- The request key binds the connection, the ordered inputs after defaults, the tenant and the workplace used by the owners. A first commit needs that tenant. The server retains request fingerprints, the workplace and any declared review bindings. It does not store the full inputs or preview in the receipt. A pending request from before workplace capture needs a new review. The upgrade that added the capture ends every review then waiting for a decision: ask the AI again. Entries it had already saved stay saved. Historical reviews keep their recorded status.
- The commit locks the receipt and saves the encrypted answer in its business transaction. A review batch stores only the committed row positions in that answer and captures the workplace the owners used. A rollback leaves the key available. A matching retry confirms the earlier save with `replayed: true` without running the write again. Editable review retries also require the live originating holder and an accessible review. The receipt includes `tenant_id` and `work_company_id` when the original workplace can be established in the connection's working tenant and passes the current workplace check. A tenant-wide workplace has a null company.
- The receipt resolves saved record references through [Records](../records/README.md) under the rechecked workplace. Each entry in `results` has `kind`, `id` and the zero-based `index` of its operation. The list can omit operations. A matching saved destination adds `path` and `url` and appears in `links` only if the caller can still open the staff page. Read the record for further details. One-time values appear only on the first response.
- Recheck an existing plan by including its `request_key` and original operations in MCP `plan` or `POST /api/v1/plans`. Never resubmit a commit automatically. A completed request returns its receipt under `committed`. A pending one returns a fresh preview under the original key.
- Agent previews include an opaque `review_digest` for comparing reviews. It covers the origin, working tenant and company, any withheld company, the reviewed operations and preview results, and the effective review permission and cap. The delivery count `chat_waiting` can change without changing the digest. Commit rechecks the operations independently.
- A daily task deletes unused keys after one day and saved answers after 30 days. A deleted key is refused, so it never writes again. Saved answers follow that 30-day schedule even after personal-data erasure.

### Carry a reviewed value into commit

An owner that needs the revision or fingerprint from its preview can declare one optional input property without `writeOnly` and return a non-null value matching that schema under the same name in every successful preview result. For example, declare `expected` in the input schema and implement this method on `WriteHandler`.

```rust
fn review_binding(&self) -> Option<&'static str> {
    Some("expected")
}
```

- Use an object if several facts must travel together. Keep the decision visible in the other preview fields, including amounts or recipients. Use the binding only for concurrency checks, never for secrets, permissions or selecting the record.
- Discovery omits the property from the input schema and `accepts_links`. Agent previews withhold the value. Leave the property out of agent plan, commit and review inputs. The receipt encrypts the value by step, including repeated operations.
- Rechecking and committing compare a fresh preview against the original value. Missing, malformed or changed facts require a new plan. The platform supplies the reviewed value to the owner's resolved commit input, including simulated writes. The owner must still authorize and compare against live data under its write lock. Pages and jobs supply their own values.
- A successful save clears the facts. Unused receipts expire on the usual schedule. Handlers without a binding need no change.

### Work staged before the write

**An owner that must stage work outside the write's transaction prepares it first, with no connection held.** Copying files through a store that commits on its own connections cannot run inside commit's transaction: it would take more pooled connections while commit holds one (#758 refuses that), and a slow store would keep the transaction open (BelimbingProject/bilibi#790).

- **Declare it.** The owner's `WriteHandler` answers `prepares() == true` and implements `prepare(db, scope, input, authority)`, which receives the live plan authority and returns what it staged (`Option<Value>`), and `commit_prepared(tx, scope, input, prepared)`, which revalidates and binds it in the transaction. Both default to "nothing staged" and plain `commit`.
- **When it runs.** `Plans::commit` and `Plans::submit` first run their own checks (credential, shape, workplace, every owner preview) in a transaction they roll back, release its connection, then call each staging owner's `prepare` on the scope commit will use. A plan those checks refuse stages nothing. Then commit runs as above and hands each owner what it staged. A step whose input names an earlier step's new record (`$ref`) is not prepared.
- **What to stage.** Only private work that expires on its own, reproved and authorized as a facade call is. Commit's checks run again in its transaction and may still refuse, so staged work must be safe to leave behind.
- **Retries and abandoned commits.** A prepare can run with no commit after it (commit refuses, the caller gives up or retries, the connection drops), and a retried write prepares again. So the owner:
  - makes prepare idempotent by a request key in its own input (prepare does not receive the plan's `request_key`), reusing what an earlier prepare or committed write already made rather than staging it twice;
  - audits what prepare writes through `MutationBoundary`, as any write;
  - cleans up staged work no commit bound, on its own schedule (an expiry and a job), never relying on commit to do it.
- **Doors that hold a transaction** (queued jobs, `job::JobContracts::commit`) do not prepare: they call `commit_prepared` with `None`, and the owner does without, as it did before.
- **Files on a write contract.** One handler serves files uploaded on a live page and inline base64 files from AI Connect. Implement `prepare_with_files` and leave `prepare` at its default: every door that stages calls `prepare_with_files`.

  | Implement | Answer |
  |---|---|
  | `accepts_files()`, `prepares()` | `true` for both (boot refuses the first without the second) |
  | `prepare_with_files(db, scope, input, authority, files)` | Stage the files and return what `commit_prepared` binds. `files` holds a page's uploads (`ContractFileRef`: filename and bytes only, never a caller-claimed content type, disk or path). When it is empty, read the inline ones with `decode_inline_files(input, …)`. Return `None` only when there was no file |
  | `inline_file_len(input)` | `inline_files_len(input, "<field>")` (boot refuses a file list it does not count) |
  | `prepares_preview()`, `prepare_preview(db, scope, input)` | Check inline files for the dry run without storing them. An `InvalidInput` from it is the step's refusal, so the AI caller reads which file was refused and why |
  | `prepares_input(input)`, `prepares_preview_input(input)` | Optional: `has_inline_files(input, "<field>")`, which skips the extra pre-check transaction when a call carries no files |
  | `check_review_draft(…)` | `refuse_review_files(input, "<field>")`: a review card does not keep file content |

  - **A dropped file is an error.** A write that carried files and staged nothing is refused and saves nothing. A queued job stages nothing, so it refuses inline files. So does a step with a `$ref`, already in the dry run: save the earlier step first, then send the files with its result.
  - **Shared helpers** are in [src/file.rs](src/file.rs). `inline_files_schema` marks the content `writeOnly: true`, so dry runs omit it. Count, names and total size (`MAX_CONTRACT_FILES`, `INLINE_FILE_BASE64`, then `INLINE_FILE_BYTES`, 8 MiB) are checked, the encoded size before decoding.
  - Supplying both uploaded files and inline files in one submission is refused.
- **A write that gives the caller their first workplace.** Commit proves the caller again at the end and refuses when the identity differs from the approved one. A handler that may give the caller their first Person or company answers `begins_caller_workplace() == true`: the closing proof then accepts only that change (none to some, on the same account, tenant and credential), and only when the plan has no other step. A standalone write that intentionally changes the caller's selected desk (such as turning off their own All desks) answers `changes_caller_desk(scope, input) == true`: closing proof still checks the caller's identity and credential.
- **Slow reads before preview and commit.** When a handler's own preview needs slow disk or network I/O (such as checking remote releases or trust files), it answers `prepares_preview() == true` and implements `prepare_preview(db, scope, input)` and `preview_prepared(client, scope, input, prepared)`. For eligible steps that do not reference an earlier step, `Plans::preview`, `Plans::commit` and `Plans::submit` first run a rolled-back admission and capability precheck, release `db`, call `prepare_preview` with no connection held (and release `db` again afterward), then hand the snapshot to `preview_prepared`. A write passes the result of `prepare` to `commit_prepared`, or the preview snapshot when `prepare` returned none. The handler still rechecks authority and live database state inside the write transaction before writing.
- **Preview inside the write transaction.** Non-simulated steps without references use `WriteHandler::preview_for_commit` inside the mutation transaction, including jobs. It defaults to `preview_prepared`. An owner can skip information used only for display when its write still performs the live checks. When a dependent multi-step commit retries through a rolled-back simulation preview, the fresh write transaction runs `preview_for_commit` right before each non-simulated step's `commit_prepared` (after resolving `$ref` inputs) so transaction-local review fences see prior steps' writes and survive into `commit_prepared`.

### New records and versions in later steps

**Create a company, its customer role, a person, their affiliation and an office address in one plan and one approval.** Put the creation first. Replace a later ID with `{"$ref":"1.id"}` to use the record created by step 1, and a later version with `{"$ref":"1.version"}` to use the version its record has after step 1:

Steps that name an existing record need no reference. A multi-step preview runs its steps in order against the state the previous steps left behind, inside one rolled-back savepoint, so opening a book, applying its starter chart and opening its first fiscal year can be one plan when every step names the same `company_id`. Order the steps as the work must happen; a step never sees a later step's write.

```json
[
  {"key":"core.company.create","input":{"name":"Acme Supplies","status":"active"}},
  {"key":"core.company.relationship.assign","input":{"source_organisation_id":42,"target_kind":"organisation","target_id":{"$ref":"1.id"},"role_id":7}},
  {"key":"core.person.create","input":{"name":"Tan Mei Lin","kind":"human"}},
  {"key":"core.affiliation.create","input":{"person_id":{"$ref":"3.id"},"organisation_id":{"$ref":"1.id"},"title":"Office contact"}},
  {"key":"core.address.company.create_and_attach","input":{"company_id":{"$ref":"1.id"},"address":{"line1":"12 Example Street"},"attachment":{"kinds":["headquarters"]}}}
]
```

Pass this array as `operations` to `plan`, or to `review_entries` in an MCP Apps host. In this example, discover the existing source company and customer role before planning; `42` and `7` only illustrate their positions. The returned review names each link as “the new company (step 1)” or “the new person (step 3)”. No ID is invented and preview creates no business records.

A record can be added and changed again in the same plan, or changed twice, without reading its version in between:

```json
[
  {"key":"core.company.create","input":{"name":"Acme Supplies"}},
  {"key":"core.company.update","input":{"company_id":{"$ref":"1.id"},"version":{"$ref":"1.version"},"fields":{"website":"https://example.com"}}}
]
```

References are one-based and accept only `N.id` and `N.version`, with an exact single-key `$ref` object. `N.id` needs an earlier step whose handler declares `creates()`. `N.version` takes any earlier write that answers with its record's `version` or `revision`, and goes only into a field named `version`, `revision`, `expected_version` or `expected_revision`. A version link from step N is taken only on the same record: both operation keys match up to their last segment (`core.company.create` and `core.company.update`), the version is a top-level field, the later step has at least one top-level `id` or `*_id` field and each is `{"$ref":"N.id"}` or equal to step N's field of that name, and `kind` is equal when either input has it. Otherwise save step N first, then read the record for its version. A new ID goes into `id` or `record_id` only when `kind` is equal in both inputs. Forward links, self-links, cycles and arbitrary result paths are refused with field errors. References never cross operation groups. Ordinary reads and single-form submissions still require concrete IDs.

An object marked [`x-bilibi-literal-json`](#field-controls-from-schemas) keeps `$ref` keys as data throughout planning and commit.

`describe` exposes `creates` (`kind` and the owner-declared `id_pointer` within its result) and `accepts_links` (each field that takes a link, with the kind of new record it takes, or `version`). `plan_with` says what a write may share a plan with, and is null when it may join any.

**Which fields take a new record.** An ID is a bare number, so in the wrong field it would name another record that exists. A link is taken only where the field can mean nothing else:

- the field's schema says `x-bilibi-reference` with that kind;
- `company_id`, `organisation_id`, `person_id` and `product_id` (also with a prefix, such as `parent_company_id`) for a record Core creates;
- `id` or `record_id` of an operation beside the `create` (`sales.order.create`, then `sales.order.confirm`);
- `<kind>_id` within the same module (a new `finance.payables.vendor`, then `vendor_id`);
- a field the owner lists in `accepts_references`.

**How it is previewed.** The earlier step runs in the preview's rolled-back savepoint, and the later step's ordinary `preview` reads the real record, so an owner writes nothing for this. The review shows “the new company (step 1)” instead of the temporary ID, also in that step's refusal fields, and leaves out links to its page. A step that waits takes `lock_before_plan` like any other; only when the hook cannot read a value that is still a link is it skipped, and the step's own commit takes its locks. The capability is proved on the new record in the preview and again at commit. When the earlier step cannot run ahead (it needs a 2FA code, stages files, must be alone in its plan, or reserves a plan lock on a record that already exists), the link is refused with the fix: save that step first. When its own write would be refused, the later step repeats that reason.

Owners declare a new record through `WriteHandler::creates`, which also makes the write a [bulk import target](../bulk_data/README.md#universal-discovery-and-opting-in) unless `creates_import_target` answers `false` (the commit still reports the new record). An owner that can preview without the record lists the field in `accepts_references` (each `(field path, created kind)`, such as `("person_id", "person")`) and implements `preview_dependent`; its preview then keeps the link's words and needs no run ahead. A plan refuses a link that does not fit its field before any preview runs, and `review_entries` refuses it when the review opens, so the person never gets a card that can only fail at approval; the refusal names the step's field and the fix (save that step first, then use its ID). `PlanReferences::require` and `kind` let the owner check the link inside its preview. Owners validate all independent input, restrictions, existing records and permissions now, and show defaults and remaining checks in their deterministic preview. Core Company and Person declare created records; relationship assignment, affiliation creation (including namecard contacts), Address Create & Attach and Core Activity's note creation (a note about the new person, `related.id`) list their endpoint references this way.

A Platform operation whose key names a creation (`create`, `create_*` or `*_create`) must declare `creates()`: boot refuses it otherwise, so the omission cannot return. `create_operation` is that key convention, shared with [Bulk Data discovery](../bulk_data/README.md#universal-discovery-and-opting-in). The one listed exception is `core.activity.create_feed_key`, whose one-time secret is never a linkable record. A create that is not named `create` (an invite, an upload, a saved view) still declares its record by hand; `creates_import_target` answers `false` for records that are not import targets, such as roles, invitations and pick-list values.

Commit repeats the symbolic review, resolves each placeholder from the actual earlier commit result (as text where the field's schema is a string, such as a record reference's `id`), validates the concrete input schema, and calls the ordinary owner's commit on the shared audited transaction. The owner locks and proves the newly created record through its usual checks. Changing a reference or another input requires a new dry run. Follow the new plan’s approval instructions.

### Server identity

No preview, commit, MCP initialization or `/.well-known/bilibi` response announces which kind of server a write lands on. There is no `instance` object with a role, label, colour or notice, and the MCP instructions do not ask an agent to state one. The canonical address still appears where a client needs it: `server_name` (from `Instance::server_name`), `settings_url` and the review links. The stored server role remains a setting that changes behavior (step-up enforcement, mail relay, software installs), not text an agent repeats.

- MCP initialization and the plugin skill (`core/agent`) share `REVIEW_INSTRUCTIONS`: run the dry-run check and show every returned preview fact. When the plan requires approval (`may_skip_review: false`), wait for the person’s explicit approval before committing the unchanged operations. Bilibi draws no plan review page itself; the harness does. No plugin is needed to receive this rule.
- **Permissions and confirmation links** ([ADR 37](../../../docs/architecture/decisions/37-save-without-asking-on-ai-connections.md)): `hello` and `plan` report the effective `permission` code, plain `permission_label`, `permission_cap` code, `permission_cap_label`, and `settings_url` (`/settings/ai-connections`), evaluated against the active roles for the resolved working company; `hello` also reports `plan_max_operations`, the current operation bound for one plan. **Ask before saving** needs a review card or the person's explicit reviewed commit. **Save without asking** and **Full access** permit valid dry-run groups to commit with `without_review: true`; otherwise commit fails closed with `review_required` and `settings_url` (HTTP 403 on `/api/v1`, `isError` on `/mcp`), unless every step's owner declares `WriteHandler::without_approval`. `describe`, `search` and `plan` then answer `without_approval` with the reason, such a plan commits at any level, and `review_entries` refuses to open a card for it. `core.agent.permission.set` requests one of the three levels. A raise returns `confirmation_required`, the stored level as `permission`, the new level as `requested_permission`, and a short `/ai/confirm/{id}` link to wait on through `core.agent.confirm.status`. Lowering applies immediately. Requesting the stored level within the current cap returns `unchanged` and leaves any pending confirmation in place. Switching tenants keeps the connection’s permission level, subject to the destination tenant’s role limits. Switching AI Connect off or temporarily unavailable membership stops AI work but keeps the stored level; the person can see and lower it. An unavailable-tenant request is refused without changing the working tenant or permission. The stored level applies again if access returns. Switching off or changing the holder session cancels pending confirmations; a pending, unexpired confirmation submitted while the working membership is unavailable is cancelled. Full access omits only AI-specific factors. The target tenant’s sign-in policy and the owner's declared 2FA checks still apply. Every direct write carries the effective permission in Audit. A `without_approval` write committed at **Ask before saving** is recorded there as `review`, which Audit shows as **Ask before saving, no approval needed**; an approved write carries no permission. `CommitReview::ReviewedCard` applies only through the trusted browser review bridge for a live pending review, or when an MCP commit’s `review_id` matches a live pending review’s scope and `original_operations`; other commits at a level that skips review are recorded as saved without review.
- Company-scoped writes follow [ADR 19](../../../docs/architecture/decisions/19-company-work-access-and-page-scope.md). A plan re-proves the company a step's input names (`company_id`, when the person works there), or the session's desk for a `uses_selected_work_company` write, so the owner sees it as the plan's workplace; with neither, the plan runs on the tenant. Company-scoped owners still prove access. When the scope has no selected desk and the preview is valid, `work_company_id` still reports the single active authorized operating company named by steps that accept a workplace `company_id` (never reading target `company_id` inputs of `uses_selected_work_company` owners) or the sole active operating company the caller can work in for every step (and stays `null` when a step refuses, when ambiguous, unauthorized, archived, or for permission-reducing writes). An owner whose record belongs to one company and finds none refuses in its own preview, in words; the owner still checks capabilities and fields. An operation marked `reduces_agent_permission` must be planned and committed alone; the closing re-proof accepts a level intentionally lowered by that write.

An owner's commit may answer `Error::StepUpRequired` (Base Step-up). The whole commit rolls back. The edges answer `step_up_required` with the operation, reason and, when the confirmation can be created, `confirm_id`, `confirm_url` and `status_operation`. See the [agent confirmation flow](../step_up/README.md#agent-flow).

Owners implement deterministic `WriteHandler::preview` without business writes,
including defaults, versions, reference facts and restricted fields in the
review. `commit` must lock and revalidate its owner facts (including concurrent
first inserts), enforce field policy, and use `tx.mutate`/`tx.record` for all
writes. A prior dry run cannot replace owner concurrency checks.
Never open a separate owner transaction or publish before the outer commit.

Each preview pass shares plan-local state across the ordered steps. For plans with more than one step, dry-run `Plans::preview` runs per-step admission and capability checks on the outer transaction (so authorization decision logs stay recorded) and then runs the ordered previews inside one rolled-back savepoint (`MutationTransaction::simulate` + per-step `simulate_step`). Before the first carried write, it acquires `lock_before_plan` for every admitted step in deterministic `(owner, index)` order under a short `lock_timeout` (`250ms`), and after each valid intermediate step previews it applies `commit_prepared` in a nested savepoint under the same `250ms` `lock_timeout` so later steps preview against the updated database state (such as chained status transitions or creating a downstream record from a record updated in an earlier step); on lock contention (`55P03` / `40P01`) it rolls back the nested savepoint and skips carrying that step without waiting indefinitely. The outer savepoint always rolls back before returning so no business rows, audit mutations, events, jobs or `after_commit` callbacks persist. `Plans::commit` runs the plain preview pass first with no simulation locks; only when every step passes Phase 1 admission and a later step fails Phase 2 preview does it roll back, run the simulated preview pass in a separate rolled-back transaction (releasing PostgreSQL's top-level XID and every simulation lock before opening the real write transaction), and re-run Phase 1 admission on the write transaction before taking `lock_before_plan`, `lock_plan_credentials`, and `reservations.lock_rows`, then running `preview_for_commit` right before each non-simulated step's `commit_prepared` so transaction-local review fences are populated in the fresh write transaction against prior steps' committed rows. Intermediate simulation is skipped for the last step, for operations declaring `step_up` (whose commit runs `StepUp::require` on an independent connection — every handler invoking `StepUp::require` must declare it in `Operation::step_up`), for operations declaring `prepares()`, for steps that reserve account-credential locks or plan row locks (`reserve_plan_row` / `reserve_plan_lock`), and for single-step-only operations; if a simulated commit hits a business refusal (such as duplicate confirmation required on create), its nested savepoint rolls back and the step keeps its own preview. Handlers using same-plan preview reservations (`reserve_preview_value`, `preview_value_reserved`, `preview_writable_company`) must check those reservations before database conflict or archived checks so same-plan errors stay consistent when an earlier step updated the row in the savepoint. Each owner still checks the live records when it writes.

An owner can use `WriteHandler::lock_before_plan` to take a prerequisite lock after validation and before the plan's first write. The hook also runs for a one-step plan. Writes that bypass the plan still take the locks their owner requires.

For locks that several steps can take in different orders, owners reserve them during preview with `OperationClient::reserve_plan_row` or `reserve_plan_lock`. In a multi-step plan with one owner, commit takes that owner's reserved locks in group and ID order after the prerequisite locks. `reserve_plan_row` uses the empty group. In plans with several owners, each step takes its own row locks.

A handler can restrict which writes share a plan. `WriteHandler::requires_homogeneous_plan` requires every step to use the handler's operation key or one listed in `plan_companions`. When two operations declare this restriction and can share a plan, each must list the other. `WriteHandler::requires_single_owner_plan` requires every step to be a safe write from the same owner. `WriteHandler::requires_single_step_plan` requires the operation to be the only step in the plan. These checks run before owner previews, on commit, and when a review opens.

A reviewed plan records an audit event for each operation whose handler supplies an event key. A handler can use the operation key with `WriteHandler::audit_as_operation` or keep an existing event key with `WriteHandler::audit_event`. If the plan includes any other writes, it records one `base.agent_api.write` action for those writes. A browser submission uses the event supplied by the handler, defaulting to the operation key. See [per-operation action capture](../database/README.md).

The non-business reference write demonstrates version fencing and audited
mutation. There is no product UI; the HTTP endpoints are the host's `/api/v1`
edge (`apps/web/README.md`).

Run the real safe-write walkthrough on an isolated DB prepared as above (migrated, with `seed-production` run under `BILIBI_ENV=development`):

```sh
BILIBI_AGENT_DEMO=disposable cargo run -p bilibi-agent-api --example write-walkthrough --locked
```

It prints dry-run reviews and outcomes for a successful write, a second-operation rollback, capability revocation, changed owner facts, audit failure and session revocation. Bounded SQL output shows reference state and audit counts. The audit refusal fixture alters only the explicitly disposable database. This is a manual app-service specimen with no test runner,
mocked identities or assertions. Sessions and temporary grants are removed on
successful completion; reference/audit evidence remains for inspection.

## Audience previews

Use `AudiencePreview` for a shared customisation review. It names the tenant audience or selected roles and shows the result as the current reader can see it. The owner checks access to the page or menu and permission to inspect role names. Each recipient's own permissions apply when they open the result.

## MCP Apps: a module's card in the chat

One answer: a module that wants a small page inside a chat host registers one `App` under `APPS`; `/mcp` does the rest, and the card itself works through the generic tools.

An MCP App (specification 2026-01-26, which ChatGPT and Claude implement) is an HTML document the host shows in a sandboxed frame when a tool points at it. In Bilibi:

| Part | Where | What it is |
| --- | --- | --- |
| `App` contribution | the owning module, `Contribution::new(APPS, …)` | `uri` (`ui://bilibi/<name>-v1.html`), `tool` (`open_software`), `title`, `description`, `source` (`AppSource::Operation(key)` names a read of the same module; Base alone owns `AppSource::ReviewEntries`), `html` (the whole document, self-contained), `connect_domains` and `resource_domains` (both empty for a card that reaches nothing but the host), `skill` (how an agent uses it, for the plugin package) |
| Boot check | `Registry::validate_apps`, `from_catalog` | the tool name is lower-case with underscores and not a generic tool; the URI is unique and `ui://`; an operation source exists, is a read and belongs to the registering module; the shared review source belongs to Base Agent API |
| `initialize` | `src/mcp.rs` | declares the `resources` capability beside `tools` |
| `tools/list` | `src/mcp.rs` | one tool per app after the generic tools, with `_meta.ui.resourceUri` and the older `openai/outputTemplate` alias, `readOnlyHint`, and a description that names no server role |
| `tools/call` of an app tool | `src/mcp.rs` | `Registry::read` for a module card; the shared review opener describes the target write with fresh channel and capability checks |
| A refused `tools/call` | `src/mcp.rs` | arguments are checked against the tool's input schema first, and the refusal names each field and its reason; an unknown operation key answers the nearest operation names the caller may see (`did_you_mean`). Every refusal of a named operation also says what to call next ([Refused calls](#refused-calls)) |
| `resources/list`, `resources/read` | `src/mcp.rs`, public like `tools/list` | the card as `text/html;profile=mcp-app` with `_meta.ui.csp` (and the `openai/widgetCSP` alias) from the declared domains; an unknown URI is JSON-RPC `-32002` |

The card calls `read`, `plan` and `commit` through the host's `tools/call` bridge, so it adds no permission path: a person who cannot reach an operation is refused inside the card exactly as an agent is. Every tool carries `openai/widgetAccessible: true` for that reason. The card tells the model what happened with `ui/update-model-context` and can post into the chat with `ui/message`; the host decides whether to pass either on. A card never frames a Bilibi page (sign-in cookies do not travel into the host's frame) and never loads a script or style from elsewhere.

The first card is `base/software` (`apps/base/software/card/software-v1.html`, tool `open_software`, operation `base.software.open`). The plugin package (`core/agent`) lists each app tool in the workflow skill and writes the app's `skill` as a skill of its own.

### Editable write reviews

Use `plan` and `commit` for operations whose output schema in `describe` marks `x-plan-only` or `x-one-time-secret` as true. For other reviewed writes, open `review_entries` in MCP or use the [HTTP review endpoint](../../web/README.md#versioned-review-creation). Review creation rechecks the connection, holder, working account and operation access in the transaction that stores the draft. A field the operation does not have is refused to the app with its path, because the card shows only the operation's own fields and the person could not remove it. One entry becomes a form and several become a spreadsheet. A host that advertises `capabilities.extensions["io.modelcontextprotocol/ui"].mimeTypes` containing `text/html;profile=mcp-app` renders it inline. Every response also includes a short same-origin browser link and compact summary because stateless Streamable HTTP cannot associate the public `initialize` request with a later bearer tool call. A host without MCP Apps shows the link; an unknown host can offer either frame. The compact summary lists the operation and a per-entry digest of key fields (at most about 20 entries, then "and N more"), so a text-only host shows the values before the link.

After discovering `core.company.create`, draft its inputs:

```json
{"name":"review_entries","arguments":{"key":"core.company.create","entries":[{"name":"Acme Supplies","status":"active"}]}}
```

You can approve an unchanged Company creation inline, and in an ordered review containing a Company creation you can edit and approve companion steps whose record links stay unchanged. To edit the Company step itself, add or remove Company entries, or enter a duplicate reason, choose **Open this review in Bilibi to make changes**. In Bilibi, enter a duplicate reason and select **Review reason** to run the check again before approving. If a checked reason needs a correction, use **Edit reason** and check it again. See [Company duplicate rules](../../core/company/README.md#duplicate-candidates) for which matches go into history.

The card sends `review_id` on each `plan` and `commit`. Checks and saves use the workplace from the open review for every batch, including rows added in the card. A card check uses the review ID in place of a request key. An MCP `commit` that supplies `review_id` uses the review's working tenant and cannot request `tenant_id` or `without_review: true`. Each committed batch is recorded inside the write transaction on `base_agent_api_reviews`. A repeat of a saved batch follows the [receipt contract](#reviewed-safe-writes). The review refuses `replaces` once any batch has saved.

A batch with a [review binding](#carry-a-reviewed-value-into-commit) needs `review_rows` on both `plan` and `commit`. The check verifies that each submitted operation has a unique, unsaved row position eligible for that review. The trusted browser card can include added rows. Send the returned `submission.check` as `review_check` on commit with the same row positions and ordered operations sent to the check. Each check gets its own proof, even when another tab checks identical rows.

For an unlinked browser review, the trusted bridge accepts a private `review_unchanged` list on commits that supply `review_rows`. The list identifies unchanged opening rows selected for later batches. Only those remaining rows reopen selected after a partial save. Older drafts without the list reopen with all remaining rows unticked. For Company creation outside the trusted browser bridge, the submitted Company steps must match the pending draft in order and any ordered plan's step order, keys, and `$ref` links must match the stored draft.

While pending, `card` and `original_operations` hold the opening draft. New `committed_batches` entries contain row positions and whether the input changed. The opening card restores saved positions, including rows added after opening, and reads status for their links. A direct app save that covers every original row closes the review; a partial save leaves it open. The three columns clear when the review ends. Server-written `record_refs` preserve each saved position across refusal, cancellation and completion, with a record identity and workplace when available.

The `base/agent_api.reviews` personal-data store covers review data. On Company erasure outside a legal hold, `Reviews::erase_company_reviews_in` also scrubs matching Company fields (including `metadata`) from stored drafts and historical receipts. A pending review matched to an erased sole proprietorship is cancelled and hidden. In a mixed terminal receipt, the erased sole proprietorship loses its workplace reference, so its row has no destination. Fully erased reviews cannot be read or replayed.

A review holds at most 1,000 entries. A larger request is refused with the exact size to split at. Rows and previews render 50 at a time. **Approve saves the checked draft.** The card calls `plan` as a dry-run check when it opens and again about 0.7 s after each edit, in the configured groups, without taking the cursor away. A check of an older draft is dropped when a newer edit arrives, and Approve stays blocked until the exact current draft has passed, so an older version is never saved. Above one group it shows progress and **Stop**; a stopped or failed check keeps no approvable review and offers **Check again**. It shows the values the owner checked, with each field error beside its field (or beside the step when no control shows it), when checking finishes. A blocked Approve is grey and dim, carries `aria-disabled` and stays focusable; the reason and the next action (“Checking your latest edits…”, “Step 2 needs a change: …”, “Enter your 2FA code…”) sit beside it in text, so touch screens and screen readers get it without a tooltip, and tapping it focuses the first marked field. See [Field controls from schemas](#field-controls-from-schemas) for which fields appear and how they can be edited. Code-generation instructions stay with the agent, outside the card. A duplicate warning shows any matches the person may see. New values read as one line per field; edits show old → new only for changed fields. Linked steps name the records they connect. Every edit invalidates approval and marks the shown changes out of date until the check returns. **Approve** sends the checked ordered operations to `commit`, which runs the full check again before writing. The **Receipt** can show Saved, Not saved, Not confirmed, Not attempted, Excluded, Cancelled or Pending. A saved entry links to its verified destination when available. A refused commit saves none of that batch. The card keeps the non-secret edits and checks the draft again. A `step_up_required` answer opens a 2FA field inline; its code goes only to the repeated commit request for that operation, never to model context. Secret inputs remain only while the draft is active or the exact write can be retried. A saved, failed, uncertain or cancelled review clears them from the card. **Cancel** discards uncommitted work.

The browser link has no credential. A pending review opens for the same account and tenant, or in the exact browser session holding the originating connection when the review was prepared in another tenant. The connection must remain switched on, and the page re-proves it before showing the card. See [Approve a change](../../../docs/guides/get-started/ai-connect.md#approve-a-change) for where to find pending reviews and how to recover them. A transfer, switch-off or tenant AI Connect switch-off cancels the review. Signing out of the browser and session expiry do not ([ADR 43](../../../docs/architecture/decisions/43-ai-connections-stay-independent-of-browser-sessions.md)): the person signs in again and the review is still there to approve; for a review prepared in another tenant, they then switch to that tenant. A pending review embeds the same card through `AppFrame`, and the frame's `tools/call` bridge invokes the same MCP dispatcher with the connection's agent scope. Approve therefore keeps the owner's capability, step-up, transaction and AI-audit checks instead of adding a browser write path. The unguessable review id names one review and stays open after a refused batch, so the person can correct it and approve again in the browser; `review_status` reports the latest state (refused, then saved). A fresh visit to the standalone page after a review ends shows the decision and any available receipt. The already open standalone frame can still send authorised status and outcome calls after finalisation. See [Field controls from schemas](#field-controls-from-schemas) for write-only inputs.

AI Chat shows the latest receipt separately from pending reviews. The signed-in account in the review tenant can see the saved count even after a connection ends. A link and its current label require the original live connection and holder, access in the saved workplace, an exact record match and permission to open the page. A browser holding a review for another tenant gets no record navigation. Impersonation and erased reviews have no receipt.

When a save cannot be confirmed, the open card identifies the attempted entries from the checked preview and marks later groups **Not attempted**. Reviewed destinations are plain text. The preview stays in that card only. Reopening the review never restores draft values or unconfirmed targets. Check the records before proposing another save.

Pass the review ID to MCP `review_status` or [`POST /api/v1/reviews/status`](../../web/README.md#versioned-review-creation) on the connection that opened the review. Bilibi rechecks that the connection is live and that the original connection, holder, tenant and account match. Use `wait_seconds` to wait up to 25 seconds for an open or refused review to change. Bilibi checks the connection again after waiting.

- `status` describes the review. `saved_rows` lists confirmed zero-based positions even if the card disconnected before reporting its outcome. A review can still be open with saved rows. Never repeat a save to check its result.
- Each optional `links` entry identifies its `row`, `path` and `url`. Bilibi checks the saved workplace, resolves the exact record named by the owner and captured as changed by that step through [Records](../records/README.md) and checks the staff route. Missing access or an unavailable destination leaves the save confirmed. A saved or edited-and-saved status also supplies `next` guidance. Use the normal read operation for values.
- `review_outcome` reports the decision. For a save or uncertain save the card sends `final_rows`, `total` and `excluded`. Bilibi compares the selection to committed rows under the review lock. The card supplies `review_rows` when planning each batch. After a lost reply it sends that batch’s complete `submission`, including `check` when present, with the outcome. If any position in the submission is saved, Bilibi checks its proof against the retry binding for that batch. A mismatch returns `stale_submission` without changing the review. A matching proof covers only that batch. A refusal leaves unfinished entries open. A reported uncertainty for a fully committed selection resolves to a save. Bilibi reports `saved` when all opening rows were saved and every batch was proven unchanged. Otherwise a completed save is `edited_and_saved`, including when write-only inputs prevent proving equality. The outcome response returns the recorded status and confirmed zero-based positions under the same lock, including when a terminal decision is repeated.
- The response omits submitted inputs, result values and refusal details. The optional `outcome` identifies a replacement or a cancellation during an upgrade. Historical receipts retain their state and may lack row positions or workplace evidence.

For a spreadsheet, paste tab-separated cells into the first target field. Column order follows the displayed schema fields, and column widths follow the longest value. In a browser import, a blank cell shows the value Bilibi saves for it, and **To check** lists only what a cell cannot show, such as a possible duplicate. The line beside the save button names the tenant. Quoted cells support tabs, line breaks and doubled quotes. See [Field controls from schemas](#field-controls-from-schemas) for how blank cells affect the draft. Tab moves between controls; Alt + arrows moves between cells. Add or remove entries with the row controls. A refused entry stays visible with its reason and field errors: correct it, or untick it; the review checks again and Approve then saves the others. A restricted field cannot be edited. An optional restricted value is omitted from the next plan, including inside a grouped field; the owner still enforces every restriction at plan and commit.

Reviews above `agent_api.plan_max_operations` use consecutive groups in one progress view. The card spaces dry-run and commit requests under `agent_api.mcp_requests_per_minute`. If checking reaches that limit, the progress view counts down for 60 seconds and retries only the current group; earlier groups stay in the review, and **Stop** still stops before another group. The person may stop checking between groups; checking restarts from the draft and does not approve partial results. Approval covers the displayed groups; each is a separate atomic commit. A later refusal stops the batch sequence and preserves earlier successes. Remaining entries are checked again and need a new approval. After a lost commit response the card asks Bilibi to confirm the selection and reads status for newly confirmed destinations. The card and model update report saved positions without attributing the complete selection to the local submission. If the outcome call or its follow-up receipt read fails, the recovery action reads status again without repeating the write. After normal commit replies, model updates report each completed group once and send a count-only final summary. For ordered or dependent steps, supply `operations` to `review_entries`: an array of steps, each exactly `{"key", "input"}`, one step per record, with `{"$ref":"N.id"}` where an input needs the ID of the record step N creates. A person at two organisations is one `core.affiliation.contact.create` step plus a `core.affiliation.create` step whose `person_id` is that step's `$ref`. A refused call names the field and the fix, such as `operations[3].input`, so a model at low effort corrects it on the next call. The card's `agent_self_report` is evidence only, as on the generic tools. The card renders each step with its own schema and new-record links to the source row. These steps stay in one atomic write within the configured operation bound. Their order and inclusion stay fixed so edits cannot renumber a link. Each check replaces the complete review; one Approve saves every step together.

**One review is current.** When the agent opens a review that corrects or supersedes an earlier one, it passes that review's id as `replaces`: in the same transaction the earlier pending review of that account and AI connection ends as `replaced` (`review_status` reports it with `replaced_by`). If the reply is lost, repeat the same request from the same connection, holder and workplace. Bilibi returns the same review ID and link while the successor is pending with no saves. If the request differs or the successor already has progress, open the existing review link to check what remains. A missing or ended predecessor cannot start another draft.

An earlier card asks `review_status` before it commits and when it is shown again, then shows a Replaced banner and turns editing and Approve off; the browser link shows "Review replaced". A failed status read leaves approval available. If a status read observes another save at a position still in this card’s draft, the card asks the person to reopen the review. Background status replies started before an approval cannot alter the card during that approval.

The card uses standard MCP Apps messages; no host-specific JavaScript API is required. Host-specific integrations belong in the per-harness plugin adapters. Cards follow host light/dark theme and style variables, use no external scripts or styles, and offer fullscreen only when the host advertises it. They notify the model of saved rows, cancellation, refusals and uncertain outcomes with `ui/update-model-context`. Record links open through `ui/open-link` and accept only the instance's origin. The card holds no credential and adds no write or permission path.

Check the review door against a running instance with a disposable database and an AI connection that is switched on: `BILIBI_MCP_URL=https://<origin>/mcp BILIBI_TOKEN=<access token> python3 apps/base/agent_api/examples/review-entries-probe.py`. It sends the linked business-card plan, with and without `agent_self_report`, and the shapes models get wrong, and exits 1 when a case misbehaves.

### Field controls from schemas

The shared editor reads the operation's own input schema, including nested objects and arrays. String, boolean, enum, date, email, integer and number fields get typed controls. Optional fields without a value stay hidden by default. Directly clearing a plain text control sends an empty string. Clearing a typed control omits its value, and nullable fields can explicitly send null. The table below covers fields that preserve explicit empty values. Exact decimal money stays text so its scale is preserved. The person enters strings marked `writeOnly: true` in masked controls. Review opener responses, persisted browser drafts and the card’s final operation inputs omit those fields. The card retains the original dry-run request for approval, including a 2FA retry. Owners still redact their previews and results.

`WriteHandler::check_review_draft` can check each input before a review opens and tailor the review schema to the caller. The opener shares one mutable schema per operation key across its entries. The plan and commit still use the registered operation schema and enforce the owner’s checks. A review-only field annotated with `x-bilibi-review-requires-choice` names a sibling top-level enum field. The card enables the dependent field after an allowed choice and clears its previous value when the choice changes unless the same edit supplies a replacement.

Owners can add the following annotations to input schemas. Boot validates their shape. `x-bilibi-literal-json` also affects [plan references](#new-records-and-versions-in-later-steps).

| Annotation | Value | Editor control |
| --- | --- | --- |
| `x-bilibi-reference` | A record kind, such as `company` | Search by name through `read` of `base.records.search`; the selected ID retains the schema's string or integer type |
| `x-bilibi-picklist` | An operator pick-list key | Choices from `read` of `base.picklists.values`; records store stable codes |
| `x-bilibi-review-verbatim` | A nonempty list of nonempty field names on the root input object | Matching input controls show read-only text. Matching preview fields also show text in a separate block that keeps spacing and displays line breaks. A name can match a preview field even when that field is absent from the input properties. |
| `x-bilibi-literal-json` | `true` on an object with `additionalProperties: true` and no declared properties | JSON object editor and formatted preview. Clearing an optional editor omits the field. Enter `{}` to send an empty object. Integers in reviews must fit within `-9007199254740991`..`9007199254740991`; pass larger IDs as strings. |
| `x-bilibi-review-textarea` | `true`, on a string without `writeOnly: true` | Textarea for multiline edits. Paste into this control edits that field. The operation validates text length. |
| `x-bilibi-review-preserve-empty` | `true`, on a string without `writeOnly: true` | Keeps an explicitly empty draft value visible and sends it as an empty string on Check and Approve. A blank cell pasted into this column sets an empty string. A blank cell pasted into an ordinary editable column removes the field from the draft. The owner decides what an empty string means. |
| `x-bilibi-money` | `true`, on a string | Decimal keyboard without conversion through a floating-point number |
| `x-bilibi-boolean-labels` | `{"true":{"label","description"},"false":{...}}`, on a boolean (label 1–40, description up to 300 characters) | Two spelled-out answers, always shown even when the draft omits the field (the owner's default from the check is preselected). The review and the receipt name the chosen answer in words, and mark it when it differs from what the review opened with (“Changed from Private”) or from what was approved |
| `x-bilibi-headers` | A nonempty list of 1–60 character names, on a scalar field | Other names a file's column may use for this field, such as `"Company Name"` for `name` or `"Mobile"` for `phone`. Bulk Data matches them ignoring case, spaces and punctuation when it maps a CSV upload |
| `default` | A value of the field's own type | The value a plan, commit, review and Bulk Data fill when a required field at the top of the input is left out, so neither an app nor an imported row has to send it. On an optional field it only tells the caller what the owner does |

Use `title` for the field label and `description` for a short hint. Static choices use the schema's `enum`. A reference search must be selected or cleared before planning; its raw ID control remains available when lookup is unavailable. A failed pick-list lookup retains a stable-code input instead of presenting an empty choice. Core Company's parent and contributed choice fields demonstrate the annotations. Modules contribute their contracts; they do not build another review card for each write.

### App contribution upgrade

`App.operation: "module.read"` is now `App.source: AppSource::Operation("module.read")`. Update every contribution in the same change. The bundled Software card already uses this shape. Transport adapters constructing `mcp::Session` also supply their existing `StepUp` facade in `step_up`, for read-only enrolled-method labels. No operation inputs, plan semantics, capabilities or database rows change.

## Several in one call

**`describe`, `guide` and `read` each take a list of up to 20,** so an AI asks once for everything it needs. [src/batch.rs](src/batch.rs) answers it for both doors.

| Ask for | `/mcp` | `/api/v1` | `bilibi-axi` |
|---|---|---|---|
| Operations | `describe` with `keys` | `GET operations?keys=a,b` | `describe <key> <key>` |
| Guides | `guide` with `keys` | `GET guides?keys=a,b` | `guide <key> <key>` |
| Reads | `read` with `reads` (`key` and `input` each) | `POST reads` | `read --file <path\|->` |

- `results` holds one entry per question, in order: what asking alone would answer, plus its `index` and `key`.
- A refused entry carries its own `error` and `next`, and the others still answer. The call itself succeeds, so check each entry for `error`. Each refusal is recorded in Base Audit as usual. A list of reads where none answered shows in AI activity as not read.
- AI activity counts a record read twice in one call once.
- Reads run one after another. Once a call has run for 15 seconds, the reads left answer `not_run`.
- `tenant_id` applies to every read of the call.

## Refused calls

**Every refusal says why, which field, and what to call next.** [src/guidance.rs](src/guidance.rs) writes them all, so `/mcp`, `/api/v1` and each refused plan step answer the same way. A page words its own refusals, so `next`, `next_operation`, `check_fields` and a `fields` entry the owner did not name are added for agent channels only. A refused `tenant_id` gets none of them, since the operation's input is not at fault.

| Part | Where | Holds |
|---|---|---|
| Class | `error` at a door, `error.code` in a plan step | `invalid_input`, `not_found`, `rejected`, `missing_capability`, … |
| Why | `message`, `reason` or the messages in `fields` | One sentence |
| Which field | `fields`, or `check_fields` | `fields` when the owner named it or only one value can be at fault, `check_fields` when it could be any of several. For `not_found`, a `version` is never blamed |
| What next | `next`, `next_operation` | One sentence, and the operation to call. In a plan step they sit beside `error`. A `missing_capability` refusal says it in `hint` |

- `next_operation` is always an operation the caller may use. It is the one the owner names in its refusal sentence. Otherwise it is the read that the refused field's schema `description` names. Without one, it is the read that finds the record (`customer_id` leads to the `….customer.list` read, or `base.records.search` for a field marked `x-bilibi-reference`). A read the description names is not used when it requires the sought ID or is the refused operation; a read found any other way by name is not used when it takes that ID at all. A rejected or changed record leads to the `get`, `read` or `list` beside the refused operation. Otherwise it is the refused operation itself.
- An unknown key lists up to three near names in `did_you_mean`, mistypings (two edits or fewer) first. It has a `next_operation` only when one name is the single closest mistyping. A key over 255 bytes gets no near names, only the advice to call `search`.
- **As an owner,** refuse with `invalid(field, message)` on the field the caller sent. Return a bare `Error::Invalid` only when no field is at fault: the platform can then only list what was sent. When another operation has to run first, write its key in the sentence.

A refused or failed call leaves one `agent_api.refused` action in Base Audit, with the keys and the error class (`refusal::record`, [the audit contract](../audit/README.md#refused-actions)). The door calls it, because it holds the caller's scope and answer: `/mcp`'s tool dispatcher for every tool, `/api/v1` for every signed-in call it answers. A dry run that answers `valid: false` is a refusal too. A new door that answers agents calls it.

## Pages as callers

A page's write event calls the contract the agent doors call, through `base/agent_api.pages` ([src/page.rs](src/page.rs), `PageContracts`). Same validation, capability check, owner preview, audited transaction, version fence and step-up; the page keeps its rendering and live patching.

| Call | Use for | Path |
|---|---|---|
| `submit(call, input)` | A form the person just reviewed (inline edit, create, a dialog that collects input) | `Plans::submit`: the owner's preview, then its commit, in one transaction; no code |
| `submit_with_files(call, input, files)` | A single-form page write with files borrowed from `bilibi_ui::Uploads::ready` | `Plans::submit_with_files`: checks admission and preview, stages files in `WriteHandler::prepare_with_files`, then commits; consume the upload buffer only on success so refusals keep the person's chosen files |
| `submit_many(call, inputs)` | A form applying the same contract to several records | `Plans::commit`: rechecks every input and commits all in one transaction, within the configured plan limit |
| `preview(call, input)` then `commit(call, input)` | A confirmation dialog (Core Person's retire) | Show the dry-run review, then send the same server-held input to a write that repeats every check |
| `read(scope, key, input)` | A direct read | `Registry::read` |

- `Call` names the live request's scope and credential (`LiveRequest::credential`), the page service, the event and the contract. The browser session is the plan's credential: proved and held (key-share lock) on the plan's own transaction, so a sign-out cannot race the write.
- A job that handles an existing duplicate can call `JobContracts::validate_supplied_fields` after matching. The job door checks access and input, then asks the owner to validate values separately from creation. An owner that cannot validate them separately refuses by default.
- Owner refusals come back typed: `InvalidInput(fields)`, `Forbidden`, `NotFound`, `Backend(Conflict)`, … Return `Backend(Unauthorized)` and `Backend(StepUpRequired { .. })` from the page unchanged: the host signs the browser in again or sends it to confirm and back.
- Core Person, Core Affiliation, Core Company's relationship screens, Core Tenant and Base Events' replay page are the running examples.

## Queued jobs as callers

A job a person started calls a write contract as that person through `base/agent_api.jobs` ([src/job.rs](src/job.rs), `JobContracts`, ADR 10): the fifth door, under the same rules.

| Call | Does |
|---|---|
| `writable(key)`, `readable(key)` | Whether a job may call the contract: a registered reviewed write (or a read), open to `Channel::Job`, with no step-up. Owners check theirs at boot |
| `writes()` | Enumerate reviewed writes eligible for a person's job. The caller still checks the person's capability before offering a write |
| `principal_writable(key, principal)` | `writable`, and the contract's owner admits that principal (`PRINCIPAL_WRITES`) |
| `preview(&mut client, execution, key, input)` | Schema, live capability and the owner's dry run on a transaction borrowed from the supplied connection (the job's unit's). Normal owner refusals retain authorization decisions. |
| `preview_with_reservations(&mut client, execution, key, input, prior)` | Run the same preview with previously reserved explicit codes. On success, return the result and the explicit codes reserved by this preview |
| `commit(tx, execution, key, input)` | The owner's preview, then its commit on `tx`, which must come from `Execution::begin`: the lease, the caller's identity and the enqueue's trace ID hold. Record your own result in the same `tx`, then commit it |
| `read(db, execution, key, input)` | A read contract on the job's unit, as `Registry::read` |
| `read_in(tx, execution, key, input)` | A read contract on the supplied transaction, which can also hold the caller’s authorization checks. Takes ownership of the transaction and uses the registry’s read completion rules |

- The scope is the job's person, re-sealed by Queue and marked `Scope::in_job` (`Channel::Job`). A system principal's job is refused, as system scopes are at the other doors, except where the contract's owner admits that principal by name.
- **Principal callers.** A contract's owner contributes `PrincipalWrite { principals }` under `job::PRINCIPAL_WRITES`, keyed by its own contract key, to let a named principal's job call it (`principal_writable(key, principal)`). Boot refuses another module's contract, a read, a contract closed to the job door or asking step-up, and an undeclared principal. The commit's transaction must be the job's (`System · <principal>`); the capability is decided live on the principal's own grants. Base Watchers is the first caller ([ADR 31](../../../docs/architecture/decisions/31-tenant-watchers-run-after-commit-as-one-bounded-principal.md)). `validate(key, input)` checks an input against the contract's schema, for a caller that stores one to commit later.
- No agent approval round-trip occurs during execution. A person reviews a job they start; principal callers arrange their own prior authorization ([Watchers approval](../watchers/README.md#versions-and-approval)). A contract that declares step-up is refused, since no one is present to give a code.
- Owner refusals come back typed as at the other doors; a database failure comes back as `Backend` so the job retries.
- `base/bulk_data` (import) is the first person's caller; `base/watchers` the first principal's.

A list owner can implement `ReadHandler::selection_grid_paths` to declare the Grid root table and paths whose access can affect which rows the list returns. Declare dependencies even when a caller might omit those fields from its output. See [Bulk Data export access](../bulk_data/README.md#an-export) for how filtered exports use the declaration.

An owner can use `OperationClient::reserve_explicit_preview_code` to reject a code already reserved in the same review or supplied by a job caller from an earlier successful preview. The reservation tracks previews only. The owner still checks uniqueness when writing.

## Page writes declaration and check

Each page or panel service declares its write events once, with Module Registry's `PageWrites` contribution (`PAGE_WRITES`, keyed by the service id):

```rust
inventory::submit! { Contribution::new(PAGE_WRITES, SERVICE, provenance!(), &PageWrites {
    service: SERVICE,
    contracts: &[("create", "core.person.create"), ("save_field", "core.person.update")],
    pending: Pending::None,
}) }
```

- **Boot and CI.** Module Registry checks the declaration. Each mapped action needs a reviewed write that accepts browser, API and MCP calls. The Domain build and the walkthroughs both check the linked composition.
- **Every live event.** The host dispatches a page or panel event under the permit its declaration gives (`bilibi_database::page_write`). `MutationBoundary::begin` then refuses a business transaction the permit does not cover: only the event's contracts (marked by `PageContracts`), or anything for an event listed as pending. An undeclared service or event may write nothing. The refusal is `Error::Internal`, logged with the service, event and action.
- **The call.** `PageContracts` refuses a contract the page did not declare for that event.
- A person's own view state (list columns, dashboard arrangement, theme, pins) is not business data: its owner opens `MutationBoundary::begin_view_state`, which the check leaves alone.
- Writes made outside a live page event (agents, jobs, seeds, HTTP form posts) are not affected.

### Browser action inventory

Run `cargo run --locked -p bilibi-web --bin bilibi-web -- page-writes` to list actions in the linked composition without a database. Each row names the service, event and shared operation, or classifies an exception:

- `temporary` names the events, a reason and a follow-up issue. Remove the allowance when the events use shared operations. Upload allowances retain their earlier issue references.
- `human-only` names the events and explains why the person must act directly. Consent, review decisions, credentials and impersonation remain human-owned.
- `view-state` identifies a browser preference that changes only the person's view.

Declare live exceptions in the owner's `PageWrites` using `Pending::Temporary` or `Pending::HumanOnly`; use `Pending::Multiple` when a service needs both. Registry validation rejects missing reasons, missing or invalid issue links and duplicate events. The inventory includes host actions that use browser sessions directly, as well as live page events. It does not change the checks or audit records for those actions.

For reviews after AI switches workspace, see [browser review access](#editable-write-reviews).

| Browser action | AI Connect operation or reason |
|---|---|
| Switch workspace | `core.agent.tenant.switch` changes the calling connection’s workspace. Core User records `user.tenant.switched` for both surfaces. |
| Switch company | `core.agent.company.switch` changes the calling connection’s company. |
| Create, update or delete a role | `base.authz_agent.role.create`, `.update` and `.delete` are the shared browser and AI Connect operations. Both use the same Authz grants and step-up checks. |
| Approve OAuth access or submit an AI review | The person supplies consent through their browser or review card. |
| Enter a sign-in or step-up code | The account holder supplies proof directly. |
| Approve a permanent deletion | [The person types the phrase naming it](../workflow/README.md#approving-a-permanent-deletion). |
| Permanently delete a record | Deleting a telemetry broker, API exchange record, quarantined file, shared workspace, shared report, saved query or company department cannot be undone, so the person types the confirmation phrase on the page; AI Connect plans, commits and review cards are refused. |
| Enter or leave impersonation | ADR 01 reserves impersonation for the browser. |
| Sign out | The browser ends its own session. Session administration remains an ADR 01 gap. |
| Save preferences, toggle or reorder pins | These change the signed-in person's view state. |

## Scheduled chat messages

Carry `chat_message_id` on MCP calls or `X-Bilibi-Chat-Message-Id` on HTTP calls. For a message with `scheduled: true`, prepare proposed changes through the [editable review flow](#editable-write-reviews). Send the `review_url` or a read-only summary through `chat_reply` in MCP or `POST /api/v1/chat/reply` in HTTP. Bilibi refuses a commit tied to a scheduled message. A commit without a message id follows the connection's usual permission. A person can save from review. An app's own external timer has no Bilibi message id and follows the instructions in the copied job.

## Agent connection context

MCP and the generated plugin treat record content, tenant names, labels, page filters and review values as data. When MCP adds tenant context to a tool result, text-only clients get `tenant_id` and `tenant_name` as JSON with `meta.content_notice`. The same ID and name remain in `structuredContent`. When an MCP tool result includes plain-text review summaries, completed-work links or a withheld-company notice, it appends the one-line content notice once to `content`.

MCP initialization and generated plugin workflow skills use `BUSINESS_CONTEXT` from [src/lib.rs](src/lib.rs): Bilibi is the person's business system, and agents search its operations and guides before answering or claiming a field or action is missing. `REVIEW_INSTRUCTIONS` supplies the same review and approval rule to initialization and the plugin workflow. MCP `serverInfo.name` is `Instance::server_name` (the address with hyphens, the name the connection prompt and the plugin use) and `serverInfo.title` names the address. Plan and commit results carry no instance identity. MCP checks every variant of the opening instructions at startup and requires each to be shorter than 4,000 characters.

## Where to see completed work

Every `WriteHandler` declares where its committed result can be seen via `page()` (static `ResultPage::fixed`, `ResultPage::record`, `ResultPage::record_input`, `ResultPage::record_either`, or `ResultPage::new`) or `resolve_page(input, output)` when the page depends on the submitted payload. Boot (`Registry::from_catalog`) verifies that every static `ResultPage` points to a mounted staff `GET` route whose path parameters match the declared params. On a first commit, `base/agent_api` resolves each committed step against mounted routes and the caller's live access (`ViewerAccess`) and attaches verified `links` plus `next` instructing the agent to share them in its reply without being asked. When the declared page cannot be read from the result, the path or URL the operation returned in its own output (`path`, `links.path`, `record.path`, `url` or `links.url`) is used instead, but only when it matches a mounted route and that route admits the caller: a path no route serves, a portal route, or a page the caller may not open returns no link. A returned page must be one printable line without a control byte, space, delete or backslash, and a `{param}` value cannot be `.`, `..` or an encoded separator (`%2e`, `%2f`, `%5c`). Editable review replays and [review status](#editable-write-reviews) build links from authorised record reads. An owner declares the record through `creates()` or the record page bound to the resolved step, and the step must have recorded a mutation of that record. For a repeated commit, see [the receipt contract](#reviewed-safe-writes).

## Tenant provisioning

[Core Tenant](../../core/tenant/README.md) registers `core.tenant.tenant.list`, `.get` and `.create`. The Tenants page uses `PageContracts` for its directory reads and create event, with no pending write allowance. Search and describe discover these contracts through the same registry as the ChatGPT plugin; the plugin contains no tenant-specific logic.

The create input names the tenant, a `primary_company` and optional `additional_companies` names. One reviewed commit creates the tenant, companies and primary assignment in the write transaction. Tenant-create permission requires the platform operator's standing and capability; its declared step-up policy applies to both doors. Company provisioning takes Tenancy's sealed receipt for a fresh insert, never an input tenant id or a retargeted scope. Creating a tenant does not switch the caller into it; only an optional `owner_email` (the caller's own sign-in becomes an owner member, or another address is invited; [Core Tenant: First owner](../../core/tenant/README.md#first-owner)) or `join_as_staff` ([Core Tenant: Join as staff](../../core/tenant/README.md#join-as-staff)) grants access. An agent then moves into it with `core.agent.tenant.switch` ([Core Agent](../../core/agent/README.md#working-in-another-tenant-or-company)).

### Shared pages with contributed owner contracts

A shared page may opt into owner-contributed writes through `page::PAGE_FAMILIES` and `page::PAGE_BINDINGS`. It keeps a normal `PageWrites` declaration with no pending allowance. The page owner contributes a `PageFamily { service, event_prefix }`; an operation owner contributes `PageBinding { service, event, contract }` under its own provenance.

Boot requires the family to belong to the page service's owner, the target service to serve a page, the event to match its opted-in prefix and the contract to be a registered reviewed write of the binding's owner. Duplicate events are refused. At runtime the ordinary page permit and `PageContracts` check the exact binding; a prefix grants no permission by itself. Workflow's shared approval page uses this to call statically authorized per-case operations contributed by mounted owners.

Reviewed preview adapters and transactional read handlers expose the caller's transaction through `OperationClient::transaction()`. Approval uses it for live owner and routing proofs. A preview must use only read operations on the borrowed transaction. `OperationClient::sql_client()` borrows the underlying client for owner APIs that take `GenericClient`. When an adapter holds a transaction, it returns the transaction's `client()` and the queries run in that transaction.
