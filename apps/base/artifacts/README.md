# Private artifacts (A1, A2)

**Use it for:** private documents a record keeps: generated PDFs, sensitive uploaded evidence, their retention and encryption.

**Not for:** ordinary record attachments and uploads (use `base/media`).

Use `base/artifacts.store` and `Artifacts::for_owner(scope, company, &ConcreteOwner)`
for sensitive uploaded/generated documents. Implement `Owner` in the business
module and declare a dependency on `base/artifacts`. Select the concrete adapter
in server code; never select one by a request parameter. Its stable `owner_id`
and Rust type name are persisted together. Renaming either needs an explicit
owner-reviewed data migration. There is no Base query of Company tables.

Every callback must prove a live company in the tenant, current actor authority,
and the live subject for that operation. `Purge` has no reference and requires
company maintenance access. Base reauthenticates the sealed account on every
operation and refuses changed identity or lost desk access to the bound company. The file company may differ from the selected desk when the person still has access there; the owner still authorizes every action. An owner whose own grants decide access may return `false` from `Owner::requires_desk(operation)` for the operations those grants cover; those staff operations then omit the desk check, while live identity, tenant/company binding, owner authorization and audit still apply. The owner must prove the live company and the current grant on every such operation. Core Document waives it for reads only, because a named person's document grant decides them (ADR 23). Bulk Data waives it and applies its own [import](../bulk_data/README.md#a-run) and [export](../bulk_data/README.md#an-export) access rules. All other operations and owners retain their desk checks. System-principal and approved privacy actions retain their existing authority.
The owner validates upload MIME/content
and scanning policy; `content_type` is descriptive metadata only.

```rust,ignore
let documents = artifacts.for_owner(&scope, company_id, &DocumentOwner);
let metadata = documents.put(db,
    Reference { subject: record_id, kind: "evidence".into() },
    &bytes, "application/pdf").await?;
let document = documents.read(db, &metadata.id).await?;
documents.delete(db, &metadata.id).await?;
let report = documents.recover(db, 100).await?;
```

Storage-facing methods (`put`, `put_expiring`, `put_retained`, `store_pdf`, `persist_unprotected_pdf`, `read`, `read_checked`, `delete`, `delete_batch`, `recover`, `purge_expired`, `retry_purge`, `resolve_purge` and `Artifacts::sweep_expired`) take `&mut bilibi_database::Db`, outside any business transaction. Each releases the pooled connection (unless the caller marked session state) before running blocking filesystem or digest work on Tokio's blocking pool (`spawn_blocking`), then reacquires a connection to revalidate and commit. Reservations and tombstones must commit before filesystem work. No file path, filename or content enters audit payloads. Metadata returned to an owner contains no storage path. Reads authorize before loading bytes, read and verify 0600 regular-file mode, byte count and SHA-256 outside the checkout, then lock affected owner records (`Owner::lock_for`) before locking the artifact row, recheck permission and expiry, and commit audit evidence before bytes escape. Owners whose authorization depends on mutable records (such as prepared report exports or privacy requests) override `Owner::lock_for` to lock those records `FOR SHARE` in deterministic order before `base_artifacts` rows are locked. Owners' authenticated download routes must call `read` or `read_checked` every time and return attachments with `Cache-Control: private, no-store` and `X-Content-Type-Options: nosniff`. Use `read_checked` when file eligibility also depends on owner-specific checks. Its callback runs in a repeatable-read transaction both before loading bytes and in the final read transaction after loading bytes. Expiry is judged again on the live clock after the callback returns, immediately before committing, so a slow callback cannot carry a read past the deadline. A read the owner refuses rolls back, then the owner decides again outside it, so the decision log keeps the denial. A1 adds no public download route or screen.

**A large document never has to be held in memory.** `Artifacts::scratch_file(db)` gives an unnamed private file on the storage volume, gone when dropped; `put_file` and `put_file_expiring` store a document from such a file as `put` and `put_expiring` do; and `Owned::open` is `read` returning the verified file instead of its bytes. All of them take `&mut Db` under the same rules as the methods above.

`Owned::readable_ids` checks artifact metadata and authorizes the readable references as a batch on the supplied client. It returns IDs only. Download callers still use `read` or `read_checked`.

Keep the eligibility callback read-only. On a serialization failure, Artifacts can repeat the entire checked read, including the callback, in a fresh transaction up to twice.

Operator Settings owns these installation values, gated by
`admin.system.artifacts.manage` and explicit platform operator identity:

- `artifacts.storage_root` (Private document folder): the server's private `data/artifacts` folder, saved by `seed-production`. Installed servers use `BILIBI_INSTANCE_DIR/data/artifacts`; a local checkout uses `<working directory>/data/artifacts`.
- `artifacts.retention_days`: 2557 days (7 years) unless an administrator sets another value. This is the declared default; the seed does not store it.
- `artifacts.max_bytes`: initially 10 MiB, maximum 512 MiB.
- `artifacts.purge_batch_size` (100), `artifacts.purge_retry_minutes` (60) and
  `artifacts.purge_max_attempts` (5): retention purge pacing, see below.

The first document creates the built-in default folder (`data` and `data/artifacts` under the instance folder) with 0700 mode. A folder an administrator has chosen is never created: if it is missing, the save is refused with a message naming the folder and the Private document folder setting. Existing folders must already have safe permissions; Bilibi never changes them. The seed preserves every saved administrator value, including an explicitly cleared policy. Administrators can change both settings in Global settings. Files use exclusive random UUID names,
0600 mode and `O_NOFOLLOW`. Root components cannot be symlinks or named
public/static/assets. The root and parents must be controlled by trusted OS
operators; never expose them through a proxy/static server. Root changes affect
new artifacts only. Keep old roots accessible until their records are purged.
Back up metadata and the durable private volume together.

Publication prepares the storage root and hashes bytes outside the checkout, commits an audited reservation, writes and syncs bytes to a private per-attempt staging file (`.staging-<id>-<attempt>`) outside the checkout, then opens the publication transaction: it locks affected owner records (`Owner::lock_for`) before locking the reservation row `FOR UPDATE`, rechecks authority and reservation state (`!deleted && !ready && !expired && !purged`), links the synced staged file into `<root>/<id>` via non-following, non-overwriting `linkat`, and commits `ready` and `artifacts.publish`. After commit, it releases the checkout, unlinks the staging name and syncs the root directory off-connection. Because `<root>/<id>` is linked only under the reservation row lock while live, a delayed or cancelled writer can never recreate a purged path. If writing, permission, SQL or audit fails, the inaccessible reservation remains tracked. An ambiguous commit may have published: never blindly remove bytes after a database error.

Deletion commits a tombstone first. Owners deleting one logical record with several artifacts use `delete_batch`, which checks every file's retention and legal hold before tombstoning any of them. An owner about to move or rewrite protected documents (a merge) first calls `ensure_unprotected(client, ids, lock)` on its own connection: `Retained` or `LegalHold` refuses, and on its transaction `lock` holds the rows so a new hold waits for the owner's commit. Physical cleanup verifies delete authority and tombstone state, releases the checkout to unlink `<root>/<id>` (plus any leftover `.staging-<id>-*` files) and sync the directory off-connection, then rechecks authority under the row lock and marks the tombstone purged in an audited commit. A failed unlink leaves a retryable tombstone. If the purge commit fails after unlink, retry accepts an absent file and commits the evidence. Purged metadata remains; database guards forbid hard deletion, authority substitution and lifecycle reversal.

`recover` authorizes maintenance before selecting an ordered bounded batch for this tenant/company/concrete owner, then reauthorizes deletion per candidate. It reconciles pending tombstones and unpublished reservations older than one hour. Rechecking under the row lock protects a writer that published after candidate selection, and staging plus locked `linkat` ensures a cancelled or paused background write never recreates a purged path. Recovery reports individual errors and keeps failed rows eligible; callers own retry pacing and operational alerts. `recover` skips documents held for an operator (see Retention purge).

## Simple PDFs (A3)

Use `artifacts::pdf::render` for text and table documents rather than a
module-local PDF serializer, and store through `Owned::generate_pdf` or
`Owned::store_pdf` rather than calling `put` with unchecked bytes. HTML
printing and signed render URLs are below (A4); AES-256 passwords and queued
rendering are in the last sections (A5).

Use `pdf::check_layout` to check whether a document will fit and print before a download. It applies the same limits as `pdf::render` and discards each completed page.

Implement `PdfOwner` on the trusted adapter. `generate_pdf` authorizes `Create`, then calls `pdf_data` with the unit's read client to select the facts the actor may see. It releases the connection before calling `render_pdf` with those typed facts, then reacquires it to validate and store the PDF. Storage rechecks authority, so refused output stores nothing.

```rust,ignore
impl PdfOwner for DocumentOwner {
    type PdfData = Document;

    fn pdf_data<'a>(&'a self, client: &'a dyn ReadClient, scope: &'a Scope,
        company: OrganisationId, reference: &'a Reference, data: &'a Value)
        -> PdfDataFuture<'a, Self::PdfData> {
        Box::pin(async move {
            Ok(Document {
                title: "Record summary".into(),
                metadata: Metadata { author: Some("Document owner".into()), ..Default::default() },
                blocks: vec![Block::Text("Facts selected by the owning module.".into())],
            })
        })
    }

    fn render_pdf(&self, document: Self::PdfData) -> RenderFuture<'_> {
        Box::pin(async move { pdf::render(&document) })
    }
}
let metadata = documents.generate_pdf(db, reference, &json!({})).await?;
```

Layout is fixed: A4, built-in Courier 10 pt, 85
characters per line, 48 lines per page, equal-width columns (1–20) that wrap
without truncation, repeating table headers, rows that fit a page kept together
(larger rows continue across pages), blank lines preserved, tabs as spaces, CR/CRLF
as newlines. Explicit breaks never leave an empty trailing page. At most 2000
pages per document; split larger reports. Body text is printable ASCII plus Latin-1
U+00A0–U+00FF; anything else is `Error::UnsupportedText`, never substituted.
Metadata (title, `author`, `subject`, `keywords`) supports Unicode. Invalid shapes
return `Error::InvalidDocument`; errors never echo contents. Output is
deterministic: no timestamps, IDs or environment data, and content operands are
escaped so text cannot inject PDF syntax.

`pdf::validate` runs on every PDF before storage, whoever made it: `%PDF-` header,
`%%EOF` trailer and a `startxref` offset landing on an xref table or indirect
object. It is not a complete validator; the producing renderer owns content. Size
and retention policy are the existing `artifacts.max_bytes` and
`artifacts.retention_days` settings.


## Records-grade retention and legal hold (A2)

Documents a law requires the business to keep (statements, invoice scans,
contracts) are stored with a retain-until instead of an expiry. The owner derives
the time from its own obligation; Base never guesses a period. Every call below
needs an owner `Operation::Retain` grant, except `retention_history`, which needs
`Read`. Retention is irreversible, so grant it to people trusted with that
commitment.

```rust,ignore
let metadata = documents.put_retained(db, reference, &bytes, "application/pdf",
    Retention { retain_until, legal_hold: false, reason: Some("Income Tax Act 1967 s.82".into()) }).await?;
documents.retain(&mut client, &id, later, Some("contract renewed")).await?;
documents.place_hold(&mut client, &id, Some("case 12")).await?;
documents.release_hold(&mut client, &id, None).await?;
let events = documents.retention_history(&client, &id).await?; // oldest first
```

An owner that attaches an ordinary Artifact to its own record inside a
`MutationTransaction` may call `retain_in(tx, id, until, reason)` **after** the
attachment row is written, so the owner record and Base retention commit or
roll back together. It applies the same `Retain` authorization, future-time and
extend-only guard, audit action and append-only retention event as `retain`;
it does not open another transaction. `retention_statuses(client, ids)` returns
at most 1000 owned, attached artifacts' retain-until, hold and due state without
reading bytes or paths, after checking the owner's `Retain` grant on each. A
missing or unauthorized artifact refuses the batch. Base checks the live account
and desk once for the batch and asks `Owner::authorize_all` for the whole set;
its default asks `authorize` for each, and an owner whose rule is a set query
overrides it so a batch costs a few statements instead of a few per file.

An owner can call `keep_in(tx, id)` to keep an ordinary Artifact for as long as the record needs the file. Call it in the same mutation, after writing the attachment row. Clearing a temporary expiry writes an `artifacts.kept` audit action. The owner's `Retain` grant is required because the Artifact is exempt from `artifacts.retention_days` and `purge_expired`. The Artifact has no retain-until and can be removed by an explicit `Delete`. For a records-grade Artifact the call leaves the existing retention in place. An already expired ordinary Artifact returns `NotFound`. See [when Documents keeps or locks a file](../../core/document/README.md#tenant-retention-and-due-documents).

A records-grade document has `expires_at: None`; reads keep working before and
after retain-until, and `purge_expired` never selects it. `delete` answers
`Error::LegalHold` while a hold stands and `Error::Retained` before retain-until
(each refusal commits an `artifacts.delete_refused` audit action); after
retain-until an explicit, `Delete`-authorized call deletes it and nothing deletes
it automatically. `retain` makes an ordinary document records-grade (its expiry is
gone for good, even if already expired but not yet purged) or moves retain-until
later: equal or earlier is `RetentionNotExtended`. Retain-until is a `SystemTime`
that must lie in the future (at most 200 years). Call `Retention::latest_deadline(now)`
to get the upper bound for a given instant. A reason is at most 255 characters
and must exclude document content. Invalid deadlines or reasons return
`InvalidRetention`. A hold needs a retained document (`NotRetained`). Placing a
hold twice returns `AlreadyOnHold`. Releasing a missing hold returns `NotOnHold`.
Retention at creation is applied in the publication transaction, so a failed
upload stays an ordinary reservation that `recover` can tombstone.

The database guards the same rules for any client (`base_artifacts_retention_guard`,
`migrations/002-retention.sql`): retain-until cannot be cleared or moved earlier, a
retained row cannot be tombstoned, purged or removed while on hold or before
retain-until, at most one of expiry and retain-until is set, and a hold needs
retain-until. Each change writes one row to `base_artifact_retention_events`
(`retained`, `retention_extended`, `hold_placed`, `hold_released`) with the
retain-until and hold state after it, the reason, and the attributed actor (user,
agent or system principal, plus any impersonator). PostgreSQL stamps `recorded_at`;
updates, deletes and truncates are refused, so history survives tombstones. The
change is also an `artifacts.<event>` audit action and a refused audit log refuses
the change.

### Retention purge

`purge_expired` authorizes `Purge` (nil reference), then considers an ordered
batch of this owner/company's expired ordinary documents and unfinished deletes,
rechecking `Delete` per document. A failed or refused purge records its attempt
count, last error code and time (`artifacts.purge_failed`); retention skips that
document until `artifacts.purge_retry_minutes` passes, so later expired documents
are still reached. At `artifacts.purge_max_attempts` it records
`artifacts.purge_held` and the batch excludes it. `list_purge_holds` lists held
documents; `retry_purge` releases the hold (`artifacts.purge_released`) and purges
now, and `resolve_purge` records bytes an operator removed out of band
(`artifacts.purge_resolved`), refusing with `BytesPresent` while the file exists
or while a hold or retain-until still protects the document. All three need
`Purge`. The owning module wires `purge_expired` into its own schedule and
alerting on `failed`; Base enumerates no companies.

### Data-subject requests

**`subject_documents(client, scope, owner, subject)` lists one subject's live documents of an owner** in every company of the tenant, keeping those the owner lets the scope `Read`, however many ([ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md)).

- An approved request carries a sealed `base/personal_data` grant: `disclosed_documents` and `for_disclosure(.., &Disclosure, subject).read` read that subject's published documents; `erasable_documents` and `for_erasure(.., &Erasure, subject).delete` delete every unpurged document, including unpublished reservations that may already hold durable bytes. Subject and disclosure reads remain published-only. The owner is not asked for that subject's documents; the account must still be live, retention and legal holds still refuse, and every step is audited. An erasure's subject must be the grant's person ID under a declared person-keyed kind, or one the owner's `erasure_subject` confirms is that person's (default: none). A disclosure read's subject is likewise the grant's person ID under a person-keyed kind, or one the owner's `disclosure_subject` confirms (default: none); `disclosed_documents` takes only the first.
- A portal customer reads through `for_portal(&PortalScope, company, &Owner).read` (ADR 16). The tenant files a document under its own company, never the customer's, so the check that keeps a business customer to its own company's files is not made there; only `read` is allowed, the owner's `authorize` still decides it with the customer's live scope, and the read is audited as the customer. Every other customer use of `for_owner` keeps that check.
- `PdfOptions::retained(Retention)` publishes a rendered PDF records-grade, as `put_retained` does.

`purge_expired_kind` limits the owner's company purge to one artifact kind. It passes that kind with an empty subject when asking the owner for `Purge` authority.

### Scheduled sweep across tenants

`purge_expired` needs a person in the document's tenant and company, so the
expired bytes of a company nobody works in again would stay. An owner's
scheduled job (Schedule's `scheduler` principal) calls
`Artifacts::sweep_expired(db, &owner)` instead: one bounded batch of that
owner's expired or deleted ordinary documents in every tenant, with the same
batch size, retry interval and attempt limit. Each document is purged in its
own tenant's audited transaction as the `artifacts-sweeper` system principal,
which holds `artifacts.document.purge` in every live tenant through a standing
grant (a tenant may deny it; its bytes then wait for a person's purge). A
tenant that refuses the sweeper is left out for the rest of the run after its
first refusal, and the batch is filled from other tenants, so a refusing
tenant's older documents never starve another tenant's. It
never takes a retained or held document, records a failure as
`artifacts.purge_failed` (and `artifacts.purge_held` at the limit) like any
purge, and answers `purged` and `failed` for the job to report by code. Base
Bulk Data's `base/bulk_data-file-sweep` is the first caller. The sweep calls `Owner::expire` for an eligible expired file in the same audited transaction, before taking the artifact row lock. An owner can clear data derived from the file there. If the locked file is no longer eligible, that owner work rolls back.

## HTML PDFs (A4)

Use `Owned::render_inline` / `render_view` (`src/render.rs`) to print an owner's
HTML template, rather than a module-local browser, `wkhtmltopdf` call or your
own render route. `Owned::store_pdf` remains the only way to store bytes you made
elsewhere. Implement `HtmlOwner` (an `Owner` extension) on the trusted adapter:
`render_html(client, scope, company, reference, data)` selects only the data the
actor may see, reading its own records through `client` (the caller's
connection, ADR 38), and returns a complete HTML document. Styles, images and fonts must be
embedded (`data:` URLs). Never print user-supplied HTML or URLs, and never log it.

```rust,ignore
let metadata = documents.render_inline(db, reference, &json!({})).await?;
let metadata = documents.render_view(db, reference, &json!({})).await?;
```

For a business document from Base Templates, pass its compiled `InlineDocument` to `Owned::render_inline_document`. The owner authorizes the source snapshot before compilation. Artifacts checks `Create` before Chromium starts and rechecks authority at publication. The document carries a typed A4, Letter, or custom millimetre size (`PdfPaper::Custom { width_mm, height_mm }`, 20–1000 mm, with 3 mm margins) into Chromium. The other rendering methods keep the installation's paper setting.

The `business-print-walkthrough` stores and reads back English A4 and Bahasa Melayu Letter PDFs using 230 rows on a migrated disposable database, and prints a 100 × 150 mm custom label PDF. It uses the same environment as the HTML PDF walkthrough and needs no app listener.

Both authorize `Create` before the template runs, print with an isolated Chromium
and store through `store_pdf` (validate, reserve, publish, reauthorize, audit). A
refused or failed render stores nothing. `render_inline` gives the browser the HTML
directly with no network at all. `render_view` has it fetch the page from this
app's single-use signed route, `GET /pdf/render/{token}` (`RENDER_ROUTE`), so the
template runs in the app process; that needs `pdf.render_origin`.

Claims never leave the process. The token (`id.HMAC`, per-boot key, 24 random
bytes) only names the waiting `render_view` call; the route takes no session,
actor, template or data. The call reauthorizes the live actor, then runs the
template. An unknown, forged, expired, replayed or refused token is an empty 404
and a template failure an empty 500, always with `RENDER_HEADERS` (no-store,
noindex, nosniff, a CSP that allows only embedded styles, images and fonts). The
token is a transient capability, never a download link: do not log these paths at a
proxy. Restart discards pending tokens; the caller retries with a fresh URL. In
a multi-node deployment `/pdf/render/*` must reach the node that issued the token.
The Web host mounts the route (`apps/web/src/pdf.rs`) and refuses modules that
overlap it. Nothing else in a template can reach the route: it only answers once.

Resource policy (`src/engine.rs`): the browser talks over a private DevTools pipe
(no debugging port, Node or npm package), keeps its sandbox, runs with scripts and
downloads disabled, and may make one network request, the signed document. Every
other request (subresources, frames, redirects, `file:`, other hosts) is refused
by a DevTools Fetch policy, name resolution is disabled except for the origin and
all other traffic is sent to a dead proxy, so not even a speculative connection
leaves. A template that navigates its own page away (meta refresh, redirect) fails
the render instead of printing a blank page.

Each render creates a random `0700` directory under `/tmp` for Chromium's profile and sets the browser's `TMPDIR` to that directory to keep Unix socket paths short. Bilibi kills the browser's process group and removes the directory it created on success, failure, timeout and cancellation. Crashes can leave `bilibi-pdf-*` temporary directories under `/tmp`. Include them in the host's private temp cleanup.

Tool output is discarded and callers see only fixed errors (`PdfEngineUnavailable`, `PdfFailed`, `PdfTimeout`, `RenderOrigin`, `RenderTokensFull`).

A module that prints for a person maps the render's error with `.map_err(bilibi_artifacts::Error::into_print_error)`. A missing engine (`PdfEngineUnavailable`) or a timed-out one (`PdfTimeout`) then becomes a refusal whose sentence names the PDF engine and the settings an administrator changes, the same on every page. A database error passes through and anything else stays an internal error. `Error::print_refusal` gives the sentence alone, for a reason shown later, such as beside a background job. The server installer installs the engine ([server install](../../../docs/server-install.md#supported-systems)).

Operator Settings (same capability as the artifact settings): `pdf.chromium.binary`
(bare name searched on `PATH`, or absolute; default `chromium`), `pdf.render_origin`
(http(s) origin the browser can reach, such as `http://127.0.0.1:3000`; empty
disables signed-URL printing), `pdf.signed_url_ttl_seconds` (60),
`pdf.launch_timeout_seconds` (60: how long the browser may take to start and answer its first command), `pdf.render_timeout_seconds` (30: the render itself, counted from that first answer, so a cold start after a restart or on a slow disk does not use it up, #707), `pdf.max_render_tokens` (100),
`pdf.paper.format` (`A4`) and `pdf.paper.print_background` (true). Rendered size is
bounded by `artifacts.max_bytes`. The walkthrough ran with Google Chrome 154 and the
Snap Chromium. Password protection and queued rendering are the next sections.

`examples/html-pdf-walkthrough.rs` binds the real app, a browser-facing proxy and
a hostile probe to free local ports (`BILIBI_PDF_DEMO_PORT` fixes only the app
port) and runs real Chromium against a disposable database (see the variables
above, plus `BILIBI_PDF_DEMO_OUT` and `BILIBI_PDF_CHROMIUM`). It prints both
render modes, a hostile template whose every outside resource it counts at a
probe port, replayed and altered tokens, expiry, permission revoked in flight
and before publication, and each refusal. It writes `inline.pdf` and `view.pdf`
for inspection.

## Password-protected PDFs (A5)

Every PDF writer goes through `Owned::persist_pdf(db, reference, bytes,
&PdfOptions)`; `render_inline_with` / `render_view_with` (and the queued handler)
call it, rather than `store_pdf` plus a module-local encryption step. It validates,
authorizes `Create`, optionally encrypts, then stores through `put`, so a protected
request never stores an unprotected copy: if protection is unavailable or fails
nothing is written. `protect_with_password(db, &source, &user, owner)` stores an
encrypted copy of an existing artifact and leaves the source unchanged. Both return
a `PdfArtifact` (artifact metadata plus template/data version, producer and
production time; `to_map()` has no path or credential). A protected artifact's
data version gains ` (encrypted)`.

Passwords are `Secret` values, not strings: they must be 1-127 bytes of printable
UTF-8 (the R6 handler ignores bytes past 127, so a longer password is refused rather
than silently weakened), and a `Secret` cannot be printed, cloned or serialized. An
empty password is therefore never "no protection"; build the options without one.
An omitted owner password falls back to the user password.

```rust,ignore
let options = PdfOptions::default().template_version("statement-v1").data_version("run-17")
    .password(Secret::new(password)?, None);
let artifact = documents.render_inline_with(db, reference, &data, &options).await?;
let copy = documents.protect_with_password(db, &artifact, &user, Some(&owner)).await?;
```

Encryption runs `qpdf` (10.6 or newer; the walkthrough used 12.3.2) with a
`--job-json-file`, so passwords never appear in argv or the environment. The plaintext
PDF, the job file and the encrypted output live in a random `0700` directory
(`bilibi-pdf-*`, files `0600`) that is removed on success, failure, timeout and
cancellation; qpdf leads its own process group, which is killed on every exit; its
output is discarded and callers see only `PdfProtectionUnavailable`,
`PdfProtectionFailed` or `PdfTimeout`. Output is checked as a PDF and against
`artifacts.max_bytes`. Operator Settings (same
capability): `pdf.qpdf.binary` (bare name on `PATH` or absolute; default `qpdf`) and
`pdf.qpdf.timeout_seconds` (60, 1-600). `Artifacts::protection_available` says whether
the executable resolves, for a caller deciding whether to offer protection.

## Queued rendering and completion (A5)

An owner renders in the background by contributing its own queue worker and
binding this module's handler. Three pieces, all in the owner's module:

1. `impl QueuedPdfOwner for ConcreteOwner` (it also implements `PdfOwner` and
   `HtmlOwner`; return `Error::Invalid` from the render method a mode never uses):
   `worker_id`, `pdf_request` and `pdf_rendered`.
2. Contributions: `Contribution::new(WORKERS, WORKER_ID, prov, &RENDER_WORKER)` and
   `Contribution::new(HANDLERS, WORKER_ID, prov, &HandlerBinding { service, capability })`
   with the owner's own capability (the actor must hold it on every attempt) and
   the same module provenance.
3. A service whose factory returns `artifacts.pdf_handler(Arc::new(owner))`
   (`Arc<Artifacts>` from `base/artifacts.store`) as the bound `HandlerService`.

`documents.enqueue_pdf(&mut tx, &reference, request_id)` authorizes `Create` and
enqueues in the owner's own `MutationTransaction`, so the owner's request row, the
job and the audit evidence commit or roll back together. Only `company_id`,
`subject`, `kind` and `request_id` enter the job: `validate_render_job` is an exact
allowlist that refuses a password, data, HTML or actor rather than stripping it. The
actor is the one Queue captured and re-proves on every attempt; the owner is fixed by
the worker ID chosen in trusted code. Queue and audit rows hold references and fixed
failure codes only (`pdf_forbidden`, `pdf_request_failed`, `pdf_render_failed`,
`pdf_completion_failed`, ...), never data or errors.

Per attempt the handler re-authorizes `Create`, calls `pdf_request` (the owner
resolves current data, versions, mode `Inline`/`View`/`Document`, routing metadata
and any password from its own secure store, with the `Execution` in hand), renders
and stores through `persist_pdf`, then calls `pdf_rendered` with a `Rendered`
(`request_id`, `job_id`, `PdfArtifact`, metadata: no input data, no password). A
refusal cancels the job; anything else retries up to 3 attempts and then discards.
Delivery is at least once, completion included: a failing callback retries the whole
job and the retry stores another artifact (retention owns cleanup), so key the
business effect on `request_id` and do callback writes inside `execution.begin(..)`,
which fences them against an expired or cancelled lease. Everything runs on
the job's one unit of work (ADR 38): `pdf_request`, `render_html` and `pdf_data` get its connection as a read client for the owner's own records. Document rendering receives the prepared facts after the unit releases its connection; `pdf_rendered` gets the unit itself (`db`) for `execution.begin(..)`. `View` needs the Web host's `/pdf/render` route and
`pdf.render_origin`, so a private host without HTTP renders `Inline` or `Document`.
No Domain owner is wired yet: the production worker catalog stays empty.

**An owner whose request waits for the document binds the ending hook**, so a job that is cancelled (refusal, AI Connect switched off, an owner cancel) or discarded (out of attempts) leaves the request in a final state, never waiting.

1. Implement `QueuedPdfOwner::pdf_ended(tx, scope, &Unrendered)` (the default does nothing). `Unrendered` has `request_id`, `job_id`, `state`, `failure_code`, `company` and `reference`. Move the waiting request to a final state (failed, or ready to ask again) in `tx`, audited, and return `Ok` when nothing waits on this job any more. Key it on the request ID: a request that already has its document is not failed.
2. Declare a narrow system principal with one tenant capability of the owner's.
3. Register `artifacts.pdf_ending(Arc::new(owner))` as an `EndingService` of the owner's module, and contribute `Contribution::new(ENDINGS, WORKER_ID, prov, &EndingBinding { service, principal, capability })`.

`examples/queued-pdf-walkthrough.rs` is a running proof, not a test: against a
disposable database it links a specimen owner and runs the real executor, Chromium and
qpdf (see the variables above plus `BILIBI_PDF_QPDF`). It enqueues protected inline,
signed-route and document renders and shows the job arguments, the completion events,
`qpdf --show-encryption` (R=6, AESv3), `pdftotext` refused without and accepted with
the password, an unprotected control, a completion callback that commits then fails
(retry, one idempotent business effect), permission revoked in flight (cancelled, nothing stored),
qpdf missing (retries then discards, nothing stored), a hanging and a failing qpdf
(group killed, no leftover directory), `protect_with_password`, password rules, peer
refusals, a cancelled render job reaching `pdf_ended` and failing its request, the argument allowlist, and a scan of every table for the password (only
the owner's store holds it).

No unit tests. `examples/artifacts-walkthrough.rs` (A1) and
`examples/retention-walkthrough.rs` (A2) are explicit disposable-DB walkthroughs
of real facade calls, raw-SQL guard attempts and injected DB/filesystem outages,
with output for manual inspection. They run no assertions and use no test harness.

Run the walkthrough after migrating an isolated database (`cargo run -p bilibi-web --locked -- migrate`: the walkthroughs install the fixture, which needs the tables):

```sh
export DATABASE_URL=postgres://bilibi@127.0.0.1:55481/bilibi_a1
export BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes
export BILIBI_ARTIFACTS_DEMO_ROOT=/absolute/private/task-directory
cargo run -p bilibi-artifacts --example artifacts-walkthrough
cargo run -p bilibi-artifacts --example artifacts-walkthrough -- recover
```

The first command leaves durable failed reservations/tombstones and a ready
control document. The second starts a fresh process, reconciles the failures
(including a successful unlink whose audit commit failed), and preserves the
control. Repeat `recover` to see an empty successful batch. Fixture clock and
failure triggers are confined to the explicitly opted-in disposable database.

`examples/pdf-walkthrough.rs` does the same for PDFs, on a migrated database too. With only
`BILIBI_PDF_DEMO_OUT=/absolute/dir` it writes the deterministic fixture PDFs and
prints the renderer refusals (`-- fixtures`); with the disposable-DB variables
above it also generates, stores and reads back an owner-selected PDF and shows
unauthorized, cross-tenant, non-PDF and truncated-output refusals leaving no
artifact behind.

Run the retention walkthrough the same way, on a migrated database. It publishes records-grade documents,
exercises holds and refusals, tries raw SQL against the guards, then breaks and
restores storage to show purge retries, an operator hold and recovery. It waits
about 14 seconds for a short retain-until to pass. `report` prints the durable
ledger and retention events from a fresh process:

```sh
cargo run -p bilibi-artifacts --example retention-walkthrough
cargo run -p bilibi-artifacts --example retention-walkthrough -- report
```
