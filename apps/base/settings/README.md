# Settings storage contract (P2)

**Use it for:** any value an operator could reasonably set, per installation, tenant or company, with secrets encrypted.

**Not for:** constants, environment-only values or a settings table of your own.

Contribute `Setting` payloads to `base/settings.definitions` using the registry's
`Contribution` and the declaring module's provenance. The contribution ID is the
setting key or wildcard pattern. Exact keys win, then the longest matching
pattern (lexical order breaks equal lengths). Definitions and runtime claims
share one ownership namespace, so duplicate ownership fails at discovery.

`Definition` owns JSON type, allowed scopes, default, nullable/encrypted flags,
numeric bounds, custom validator and optional P3 editor metadata. Defaults are
validated at discovery, and every write validates again. `RuntimeClaim` permits
operational JSON at any scope, has no default, rejects null writes, and is never
a secret: use an encrypted definition for secrets. Undeclared keys, wildcard
requests, overlong keys, wrong types and forbidden scopes refuse before writing.
Writes are bounded to 1 MiB of JSON.

An owning module explicitly delegates one exact, tenant-scoped editable definition to tenant administrators by contributing `TenantAdmin` under `base/settings.tenant-admin` with the setting key as the contribution ID. The owner must be the setting's owner; wildcard, runtime, non-tenant and non-editable settings refuse at boot. Delegation makes the setting reachable through Settings Editor's tenant agent operations; merely allowing `ScopeKind::Tenant` or adding editor metadata does not. The definition remains the one source of its label, validation, field capability and encryption policy.

An owning module explicitly delegates one exact, company-scoped editable definition to company administrators by calling `definition.manage_capability("your.settings.manage")` (or `.with_manage_capability(...)` after `.principal_read(...)`). The capability must be nonempty and registered as a tenant or company capability in the Authz vocabulary; wildcard, runtime, non-company and non-editable settings refuse at boot. Definitions without `manage_capability` keep operator-only management (`base.settings.global.manage`). Delegated settings let a staff account with a desk in the target company and a live grant of `manage_capability` there view and edit only those company-scoped settings on `/system/settings` and through `base.settings_editor.company.*`, with secrets masked on read and write-only on save.

An encrypted definition whose editor sets `reveal_duration_ms: NEVER_REVEALED` (0) is never shown back, not even through System Settings' stored-secret reveal; its holder re-enters it instead. Every other editor reveals for 1,000 to 60,000 ms, and boot refuses `NEVER_REVEALED` on an unencrypted definition. `base/ai` uses it for provider API keys.

Resolve using `Settings::get` or `resolve_many` from `base/settings.store`. Reads accept `&dyn bilibi_tenancy::ReadClient`, including PostgreSQL clients and transactions and the operation handler's `&dyn OperationClient`. Pass the handed client so a plan sees its earlier writes and rollback keeps every change together.
`Settings::get_tenant(client, tenant, key)` (accepting `&dyn bilibi_tenancy::ProofClient`) reads one non-secret tenant-scope value for unattended work that has no session, such as mail sent from a reset token; `get_global` does the same for a global value. Use `get` wherever a `Scope` exists.
Resolution is user → selected company → tenant → global → declared default,
filtering to the definition's allowed scopes. A stored JSON null is a real
nullable override; missing runtime state resolves to null. `Resolved.source`
is absent for a default; `overridden` means a row at the exact requested target.
`resolve_many` reads stored values for the requested keys and scope identities in one SQL snapshot.

**While a page opens, each scope is read once.** The first setting a page load asks for reads every value saved at the scopes it may come from, and the rest of that load answers from them, so ask for a setting where you need it instead of passing values around. A secret or a value over 8 KB is always read by its key. Any write forgets what was read, and a live action, posted form, job or agent call reads every time; the redraw after a live action is a load of its own ([One page load asks once](../authz/README.md#one-page-load-asks-once)).

When upgrading a wrapper that reads Settings, change its client argument so it also accepts an operation's handed transaction:

```rust,ignore
// Before
async fn layout(client: &(impl tokio_postgres::GenericClient + Sync), settings: &Settings) { /* ... */ }
// After
async fn layout(client: &dyn bilibi_tenancy::ReadClient, settings: &Settings) { /* ... */ }
```

Normal PostgreSQL clients and transactions implement `ReadClient` automatically. A custom `OperationClient` implementation must move its `query` method into an implementation of `ReadClient`; `OperationClient` is now a marker extending that trait. Keep its existing `ProofClient` implementation. Writes still take `MutationTransaction`.

`Settings::get_global` is the ambient read: a non-secret, global-scope value for consumers with no session (signed links, workers). Encrypted definitions, runtime claims and keys without a global scope refuse; a secret needs an explicit, authorized `get`. `get_global_resolved` retains `source` and `overridden` for a consumer that supplies its own default unless the operator stored a value. `bilibi_settings::saved` checks whether one key has a saved value at the global or tenant scope, and `saved_many` checks several keys in one query; neither reads a value.

Use `Settings::get_global_with_row` when a decision needs a global setting and one record from the same database snapshot. Settings runs the supplied query and reads the setting in one statement on the caller's connection or transaction. It checks the key using the same rules as `get_global` and returns `None` if the query finds no record. When a record exists, Settings returns the validated value or its error alongside the record so the caller can use the record when the decision does not depend on the setting. A missing stored value uses the declared default.

**A constraint (`CONSTRAINTS`) is a rule over 2–8 defined, unencrypted settings at one scope.** Each must be defined at that one scope only (boot refuses otherwise), so no value of the rule is inherited from another scope and a write elsewhere cannot break it. Writing any of them locks all of them in key order, then refuses the write (`Invalid`) unless the rule holds for the values that scope resolves; a refusal, or any failure while checking, poisons the transaction, so no other value of that save commits; `constraint_messages(key)` gives the rule's sentence, which System Settings shows beside the refused value. `base/privacy` uses it so a retention period is never below its legal minimum.

`company_values(client, actor, key)` returns the tenant's stored company values for one non-secret, company-scope key, for rules such as audit legal minimums. `company_values_for(client, actor, key, ids)` reads values for the supplied IDs that the Company directory finds in the actor's tenant, including archived companies. It returns no values when no Company directory is installed. The caller must authorize access to the supplied IDs. Both reads omit companies with no stored value and return `Invalid` if a selected row fails validation. Within one page load the same key and company set is read once and shared until a write or the load ends.

`Target` is a request, not permission. The actor is a sealed Tenancy `Scope`.
User means the actor's own account; tenant means their tenant. A named system
principal's scope (SP1, `Scope::principal()`, the scope Queue hands a system
job) reads plain values like any scope, has no user target, writes no global
value (that reproves the operator).

To give a scheduled job access to a stored secret, contribute the encrypted definition with `definition.principal_read("your.capability")` and grant that capability to the named system principal in its tenant. The capability must be nonempty and registered in the Authz vocabulary. Settings checks the grant through Tenancy's `Authorization::authorize_scope` on the same connection before decrypting. If you leave out `principal_read`, Settings checks the editor capability for the principal. A missing capability or grant returns `Forbidden` when the read resolves to a stored encrypted value. The Settings Editor still applies its [human access and reveal rules](../settings_editor/README.md).

An owning module marks an exact, global-scoped definition seeded during installation (such as storage paths or `instance.role`) by calling `definition.install_seeded()` (or `.with_install_seeded()` on an existing `Setting`). Boot refuses `install_seeded` on wildcard patterns or definitions without `ScopeKind::Global`. Settings Editor preserves install-seeded global settings during Global Restore Defaults and refuses clearing them to an empty default, while still allowing operators to set a new value directly.

Use `Setting::definition()` when reading a contribution's metadata. It accepts `Setting::Definition` and the builder variants returned by `principal_read`, `manage_capability` and `install_seeded`.

`Settings::new` leaves that decision unbound, so a principal is refused until `with_authorization` binds Tenancy's decision (the module factory does). Each single-target company read,
write, and delete calls `base/tenancy.parties` on the same DB connection. A missing
provider refuses. A read resolves an archived company's values (its reports stay readable); a write or delete needs the organisation proof, which refuses an archived company. Core owns this binding; Settings never queries Company tables.
Global writes/delete additionally reprove the explicit platform operator.
The calling owner/HTTP adapter must freshly guard its session and authorize
route/field capabilities on **every** save, delete and reveal. The storage API
is not a browser endpoint and does not grant arbitrary settings-edit authority.
P3 owns capability-filtered forms and password/throttle/audit controls for reveal.

Write through `put`/`delete` with a shared `MutationTransaction` whose actor and
tenant match the supplied scope. Delete removes only the selected row and is
idempotent. `put_if_absent` writes only while the target has no override, under
the same per-identity lock as `put`, and reports whether it wrote: use it for a
late automatic default that must never replace an explicit choice. The shared mutation capture and action capture must succeed before
commit. Secret old/new values are redacted before calling capture. Per-identity
transaction locks serialize first inserts as well as updates. Multiple owner
writes compose in one transaction and roll back together.

Set `BILIBI_SETTINGS_KEY` to 64 hex characters encoding 32 random bytes before
boot. Missing/invalid keys are tolerated until an encrypted value is read or
written; those operations then refuse. Keep the key stable and outside the DB.
`./bilibi start` reads this variable from `.local/dev/settings.key` when it is unset. The first run creates that file (64 hex characters, mode 0600). Later runs reuse it. The launcher leaves an existing file as it is, because a new key cannot open secret settings or authenticator keys sealed with the old one.
AES-256-GCM envelopes have random 96-bit nonces and bind the setting key, tenant
and scope through authenticated associated data. Wrong keys, copied ciphertext,
malformed envelopes and encryption-policy mismatches refuse; there is no
plaintext fallback and no Laravel codec. Deleting ciphertext needs no key.
`Resolved` and `Encryption` deliberately have no Debug implementation. Callers
must never log values or put stored secrets into generic editor HTML.

An owner that keeps a secret in its own table (Core User's authenticator
keys) seals it with `seal_owned(owner, tenant, record, value)` and opens it
with `open_owned`: the same key and envelope, with associated data in a
separate `bilibi-owned-secret-v1` domain naming owner, tenant and record, so
the ciphertext opens neither under another record nor as a setting.

No value outlives the page load that read it: transaction reads see their own writes,
rollbacks publish nothing, and other processes read committed changes directly.
`Settings::subscribe` emits identity-only notifications after commit; lagged
subscribers must reload. Cross-process consumers can LISTEN on
`bilibi_settings_changed`; PostgreSQL releases those identity-only notifications
at commit. These notifications are refresh hints, not a durable work queue.

## Manual walkthrough

On a disposable database, run the host's `migrate` command first.
Explicitly appoint fixture tenant 1 with
`INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1)`; the
production migration deliberately appoints nobody. Set `DATABASE_URL`,
`BILIBI_DISPOSABLE_SETTINGS_DEMO=yes`, and a specimen `BILIBI_SETTINGS_KEY`, then
run `cargo run -p bilibi-settings --locked --example settings-walkthrough`.
The command prints inheritance, override/delete fallback, own-transaction reads,
rollback/commit notifications, ciphertext metadata, invalid-key/type refusals,
company-provider revocation, tenant isolation, and nonoperator refusal. It uses
only `walkthrough.*` keys and never prints the stored secret. It binds its own
fixture-only Company proof provider; there is no production Company binding.
Run again with `-- inspect` to read persisted state from a separate process.
This is an opt-in service demonstration, with no test harness or assertions.
The example's contributions are linked only into the example executable.
