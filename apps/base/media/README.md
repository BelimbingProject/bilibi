# Media storage contract

**Use it for:** uploading, storing, scanning and streaming files, and private attachments on your records.

**Not for:** `std::fs` writes, a files or attachments table, or a download route of your own.

`base/media` owns private asset storage: operator-mapped disks, asset metadata
(`base_media_assets`), content-checked uploads, malware scanning with
quarantine, the staging of resumable uploads, signed single-asset streams, the
trusted subject-owner seam and private subject attachments
(`base_media_attachments`: draft/submitted state, ULID public ids,
owner-checked downloads and draft cleanup).

Owners call `base/media.store` (`Media`) **after** authorizing their own
workflow. Nothing here is a browser endpoint except the signed stream route the
Web host mounts at `/media/assets/{id}/stream`, and the Malware scan page.

## Operator setup

Settings (global scope, editor group Media, platform capability
`admin.system.media.manage`): `media.disks` maps durable disk names to existing
absolute directories with mode `0700`, not under a `static`, `public` or
`assets` path and with no symlink anywhere in the path. `media.max_bytes`
(default 10 MiB, at most 512 MiB), `media.stream_max_bytes` (default 256 MiB, at most 512 MiB; see Streamed attachments), `media.attachment_allowed_types`, `media.audio_allowed_types` (see Audio),
`media.attachment_disk`, `media.stream_ttl_seconds` (default 300),
`media.scan.policy` and `media.scan.timeout_seconds` (see Malware scanning),
`media.upload.staging_disk` and `media.upload.staging_hours` (see Resumable
uploads).
The production seed sets `local` to `data/media` under `BILIBI_INSTANCE_DIR`, or under the working directory when no instance directory is set. The first upload creates that default folder with mode `0700`; a custom disk folder must already exist. The seed preserves an operator's saved mapping, including an empty one.

Keep disk roots stable while assets reference them; `external` is a reserved
sentinel for linked (not stored) assets and cannot be a disk name.

Boot with `BILIBI_MEDIA_SIGNING_KEY` set to 64 hex characters (32 random
bytes). It is separate from `BILIBI_SETTINGS_KEY`. Without it, uploads still
work but signing and verifying refuse (`Error::SigningUnavailable`). The host
also needs the `file` command with its libmagic database; without it uploads
refuse with `MimeDetectionUnavailable` instead of trusting the client.

## Writing assets

- `put_upload(db, scope, disk, directory, Upload, metadata)` checks size, detects the MIME type from the bytes (never the filename or a claimed content type), refuses empty files and active content, writes `tenants/{tenant}/{directory}/{uuid}` exclusively with mode `0600` while holding no idle pooled connection, then registers it in its own audited transaction. A failed registration deletes the file off-connection. Active types are HTML, XHTML, XML, SVG and JavaScript MIME types. libmagic cannot tell script from prose, so script-like text is stored as `text/plain`; what protects it is delivery (below), not detection.
- `put_public_image(db, scope, directory, Upload, max_bytes)` stores a PNG, JPEG, GIF or WebP brand image on the attachment disk. A page with no session (a portal sign-in card) shows it with `tenant_stream_url(client, tenant, id)`, the signed link of `stream_url` for a tenant the caller took from its own record, never from the request.
- `put_public_raster_image` is the identity-image variant for company marks and account pictures: PNG, JPEG or WebP only, with the same byte inspection, size bound and signed delivery.
- `put_derivative_bytes(db, scope, Derivative, Placement, bytes, metadata)` stores a derivative under an existing original with the type detected and bytes written off-connection, then locks and rechecks the parent inside the registering transaction.
- `register_original` / `register_derivative` record bytes an authorized owner already placed, inside the owner's `MutationTransaction`; they touch no file.
- Asset and attachment calls that write, read, stream or remove stored bytes take `db: &mut Db` on purpose (erasure byte removal below still takes `&mut Client` per row-locked transaction): files and rows cannot share a rollback so Media owns its transactions, and Media releases any idle pooled connection across upload inspection, load-slot waits and disk I/O. Do not start a transaction you might roll back around a file write.
- `delete_asset(db, scope, id)` commits the row deletions first (tree, children first), releases the idle checkout, then removes files off-connection. A file that cannot be removed reports `CleanupFailed`; the operator reconciles the disk. A legal hold (`base/privacy`) on any asset of the tree refuses it (`Held`).
- A write whose registration fails removes the new file again, unless the failure was the commit itself: the server may have committed, so the file stays rather than leave a row naming a missing file.
- When files and rows part anyway (a crash between them, `CleanupFailed`, a restored backup), list both sides with the host command below. It reads every mapped disk and every tenant and changes nothing; the operator removes or restores what it names.

      bilibi-web media-reconcile

  It prints each file no row needs (no asset names it, or its asset was purged, and no erased attachment still waits for its bytes to go), each asset with no file (not purged and not being purged), and each disk it could not read safely. Files younger than an hour (bytes are written before their row) and `staging/` (resumable uploads, swept separately) are skipped.
- Every row is tenant-scoped through the sealed `Scope`; another tenant's id is
  `NotFound`. Audit records name the asset but never its storage key or metadata.

## Images from AI Connect

**An agent stages a profile picture, public site logo or image setting with `base.media.image.upload`, then gives the returned `asset_id` to that image's own save, which claims it inside its transaction.**

- **Input.** `file_name`, `content` (base64, bounded before decoding to at most 8 MiB decoded), `for` (`{"kind": …}` plus whatever that destination needs, such as a setting's `key`, `scope` and `company_id`), and optional `request_key` (1–128 printable characters).
- **Limits are the page's.** A module whose save takes an image's asset id contributes an `ImageDestination { owner: &OWNER }` to `IMAGE_DESTINATIONS`, id = the `kind`. Its `ImageOwner::rules` checks, as the save does, that the caller may change that image, and answers the directory, size limit and `ImageTypes` its page passes to `put_public_image` / `put_public_raster_image`; `ImageOwner::target_key` names the destination target key when `for` carries more than `kind`. Media takes no dependency on the owner, and a destination from a module that does not depend on `base/media` fails the boot.
- **Registered today.** `profile_image` (core/user, saved with `core.user.profile.update` `image_asset_id`), `public_site_logo` (base/public, `base.public.site.set` `logo_asset_id`, GIF allowed) and `setting` (base/settings_editor, `base.settings_editor.image.set`).
- **Staged lifecycle.** A dry run checks the caller, size, type read from the bytes, request-key conflicts, pending caps and stored-byte quotas, and writes nothing to disk or the database. Commit stages the file in `prepare` as a private `base_media_assets` original (`private = true`, tracked in `base_media_staged_images` with a 1-hour expiry) on Media's audited path, serialized per tenant. While staged, the asset is unservable (streams and signed URLs return `NotFound` / HTTP 404). Retrying with the same `request_key` (or identical bytes when omitted) for the same uploader and destination reuses the staged asset; reusing an explicit `request_key` with different bytes is refused. Pending staged uploads are capped at 10 per uploader and 30 per tenant, and total stored image bytes across staged uploads, active destination slots and retired images awaiting deletion are capped at 16 MiB per uploader and 64 MiB per tenant; hitting a cap sweeps expired staged rows and due retired rows first before refusing.
- **Claiming, slot ownership and cleanup.** Each destination's preview calls `Media::check_image(client, scope, asset_id, ImageClaim)` and its commit calls `Media::claim_image(tx, scope, asset_id, ImageClaim, previous_asset_id)` inside its `MutationTransaction`. Claiming verifies the uploader, destination, target key, expiry and readability, deletes the staging row, flips `private = false` with an audited `base/media/asset` change, and records active ownership in `base_media_image_slots`; a failed or rolled-back save leaves the upload staged and unservable. Replacing or clearing a destination (`Media::release_image`) queues any previously owned asset with no remaining slot or `ImageOwner::referenced_assets` live references in `base_media_retired_images` with `delete_after = now() + media.stream_ttl_seconds`, keeping in-flight signed URLs working until they expire. Upgrade backfill migrations adopt existing profile pictures, public site logos and built-in image settings into `base_media_image_slots`. Expired unclaimed stages (`Media::cleanup_staged_images`) and due retired images (`Media::cleanup_retired_images`, rechecking all registered `ImageOwner::referenced_assets` before deleting) are removed (rows and disk files, skipping held or still-referenced assets) hourly by `base/media-draft-cleanup`, on demand by `bilibi-web media-cleanup`, and opportunistically when a staging cap or byte quota is reached. A review card refuses `content`: use plan and commit.

## Text from an unsaved PDF

Call `Media::pdf_text(db, scope, bytes)` after authorising the action. It reads one complete upload from memory, returning untrusted UTF-8 text. Nothing is stored. A later upload still goes through all ordinary checks. Never pass a stored asset to this method instead of checking read access.

- The file must be an unencrypted PDF with selectable text, at most 5 pages and 8 MiB. Longer files return `TooManyPdfPages` before extraction so the caller never receives a partial document. The installation's smaller upload limit and attachment type restrictions still apply. Scans, damaged documents and output over 64 KiB are refused.
- A bound scanner checks the bytes first, subject to its tenant permission, size and timeout. The same scan policy as storage applies. No stored verdict, background job or retry follows a refusal.
- The Linux host needs Poppler (`pdfinfo` and `pdftotext`), `prlimit` and Bubblewrap with `--disable-userns` under `/usr/bin`; [`install-server.sh create`](../../../docs/server-install.md#supported-systems) installs them. A host or service that cannot build the sandbox refuses reads with `PdfReaderUnavailable`, with no unisolated fallback.
- Under systemd the sandbox needs two settings, both in [`bilibi@.service`](../../../scripts/server/bilibi@.service): `/proc/sys/user` stays writable beside `ProtectKernelTunables`, and on Ubuntu the service has an AppArmor profile that allows user namespaces. Prove a change to either, or to the sandbox, under that unit: a read that works in a shell can still fail in the service.
- Two reads can run at once per process (a third returns `Busy`). The parsers share a three-second deadline after scanning. Each has a 256 MiB address space and two CPU seconds, with read-only libraries and character maps, no network and no document path. Diagnostics are discarded.

Run the `pdf-text` mode of `scan-walkthrough` below to check the host and scan policy.

## Malware scanning and quarantine

Every stored file carries a scan state; only a readable one is ever served. Decision and rejected alternatives: [ADR 12](../../../docs/architecture/decisions/12-malware-scanning-fails-closed.md).

| State | Meaning | Served |
| --- | --- | --- |
| `unscanned` | No scanner was bound when it was stored, it predates scanning, or it was larger than the scanner accepts | Only under `when_available` |
| `pending` | Waiting for the scanner | Never |
| `clean` | The scanner found nothing | Yes |
| `infected` | Quarantined: the scanner named a signature | Never |
| `failed` | No verdict after the last scan attempt (`scanner_unavailable`, `file_unavailable`), no verdict could be recorded (`scan_error`), or too large under `required` | Never |

### The scanner seam

- An Extension implements `Scanner` (`name`, `version`, optional `max_bytes`, `scan(file, ScanFacts) -> Verdict`) and calls `Media::bind_scanner` once from its service factory, declaring a dependency on `base/media`. A second scanner refuses boot.
- `Verdict` is `Clean`, `Infected { signature }` or `Unavailable`. The scanner gets the bytes, the detected type and the size: never the tenant, record, filename or uploader.
- `file` is an `AsyncRead` of the stored bytes: pass it on in chunks, never collect it, and read to the end before answering `Clean`. A read that fails leaves the attempt without a verdict (`file_unavailable`), whatever the scanner answered.
- `scan` runs outside every transaction and is cut off after `media.scan.timeout_seconds` (60, 5–600). Do network IO through `base/integration` or a local socket; connection settings and secrets are the Extension's own.

### What happens to a new file

- While a scanner is bound, every file Media stores (`put_upload`, `put_derivative_bytes`, `upload_attachment`, `upload_attachment_stream`, `register_*`) starts `pending`, and the `base/media-scan` job is queued in the registering transaction.
- The job runs as system principal `media-scanner`, which holds `media.file.scan` in every tenant as installed (`apps/base/authz/README.md`). A tenant that denies it keeps its files `pending`.
- `Unavailable`, a timeout or an unreadable file retries with Queue's backoff; after 8 attempts (about eight minutes) the file is `failed`.
- An attempt that cannot record its verdict (a store, audit or notice error, a crash, a lost lease) retries the same way. After the eighth, up to three more attempts (about thirty minutes) ask no scanner and settle the file `failed` with reason `scan_error`, so none is left `pending`.
- Each job carries the file's scan generation, which a rescan raises. A verdict is recorded only while the file still awaits that generation, so an older scan still running cannot decide a rescanned file.
- A file larger than the scanner's `max_bytes` (the default sets none), measured from the stored bytes and never from the size an owner declared, is never sent: `failed` under `required`, `unscanned` under `when_available`, with reason `too_large`.
- Each verdict is an audited `Change` on the asset by `media-scanner`: state, scanner, version, signature and reason, never filename, key or bytes.
- An infected file notifies its uploader (a person; a system principal has none) and the tenant's accounts holding `admin.media.quarantine.manage` (live accounts only, at most 500). The notice names the file by its id and the record it is attached to (`File 42, attached to orders.order 7`), never by its name: a file name can be personal data, and a notification is never erased.
- An impersonated session cannot store files while a scanner is bound: Queue refuses to enqueue for an impersonator.

### Policy (`media.scan.policy`, global)

| Value | No scanner bound | Unscanned files |
| --- | --- | --- |
| `when_available` (default) | Files are stored `unscanned` | Served as before |
| `required` | Uploads refuse with `ScanningRequired` before any bytes are written | Refused (`NotScanned`), including every file stored before; rescan them first |

### Reads and owners

- `stream_url`, `display_url`, `read_signed_asset`, `open_signed_asset`, `put_derivative_bytes`, `register_derivative`, `open_attachment`, `open_attachment_range`, `read_attachment` and `disclosed_attachment` (as `File::Withheld`) refuse a file that is not readable: `ScanPending`, `Quarantined`, `ScanFailed` or `NotScanned`. `open_attachment` asks the owner first, so a refused reader learns nothing more.
- When either media route refuses a file for one of these scan errors, it returns `423 Locked` with a message that explains the scan state.
- When deciding whether an unscanned file is readable, Media checks the policy against the file state at the same point in time. A requested purge makes the file unreadable (`Quarantined`).
- `Asset.scan_state` and `Attachment.scan_state` say where a file is; show "Checking file…" while `Pending`. Use `inspect_attachment(client, scope, public_id)` to read private attachment metadata and the verdict even while scanning holds the file. It requires the subject owner's `Inspect` permission, opens no bytes and grants no tenant-wide quarantine view. `Media::scanning()` says whether a scanner is bound.
- When an operation needs metadata for a file that can be served, call `inspect_readable_attachment(client, scope, public_id)` on the caller's connection or transaction. After the subject owner allows `Inspect`, Media reads the metadata in the same database snapshot used to check readability. Inspection applies the same scan refusals as a download without opening the file. A later download still checks `Download` permission and readability again. For a list of files, `inspect_readable_attachments(client, scope, &[public_id])` returns one result per id in the same order with the same per-file checks, errors and refusals (`NotFound` for an invalid, missing or foreign id), reading the attachment rows and the scan policy together in one batch snapshot (through `Settings::get_global_with_rows`).
- A `pending` draft may be submitted and stays unreadable while it waits for a verdict. An `infected` draft cannot be submitted (`Quarantined`). Discard and draft cleanup work as before.
- Linked (`external`) assets are never stored here, so they are never scanned.

### Quarantine

Tenant capabilities `admin.media.quarantine.view` and `admin.media.quarantine.manage`.

| Call | Agent operation | What it does |
| --- | --- | --- |
| `scan_counts(client, scope)` | (in `base.media.quarantine.list` as `counts`) | How many files each scan state holds and how many there are in all, each counted up to 10,000 (so clean files the scanner passed are counted, not only held ones). A file whose contents a purge removed counts in `all` only, so `infected` and `failed` reach zero once nothing is left to deal with; a file still purging keeps its count; each count is the `total` of that state's list |
| `quarantine(client, scope, QuarantineQuery)` | `base.media.quarantine.list` | This tenant's files in the given states whose name contains the search (any case, read through a trigram index), newest first; a file whose contents a purge removed is listed only when every state is asked for: one window (`before` an id, `offset`, 1–1,000 rows) and the `total` that match, counted up to 10,000 (`more` past that) |
| `quarantined_file(client, scope, id)` | (the write previews) | One file, whatever its state |
| `rescan(tx, scope, id)` | `base.media.quarantine.rescan` | A file that is not clean and not purged goes back to `pending` with a new job and scan generation; needs a bound scanner |
| `purge(tx, scope, id)` | `base.media.quarantine.purge` | Purges an `infected` or `failed` file (below); requires a person presenting the typed confirmation phrase (AI Connect calls are refused); the row, verdict, attachment binding and audit stay |

- The reads take the caller's client (`&dyn ReadClient`). A write's preview passes the `OperationClient` its plan hands it, the plan's own transaction, so concurrent plans never wait on the pool for a second connection.
- Search and paging run in SQL. A read counts and skips at most 10,000 matching files (`QUARANTINE_LIST_CAP`), so a render costs the same however many files the tenant keeps; the page then reads "of 10000+ results" and its pages stop there. Older files are reached by narrowing the search, or with `before` set to the last id read, which the agent operation pages by.

Purge never deletes bytes inside the manager's transaction:

1. `purge` commits `purge_requested_at` as an audited `Change` together with the `base/media-purge` job. From then nobody can open or rescan the file. Any failure before that commit (audit, queue, commit) leaves the row and the bytes as they were.
2. The job runs as system principal `media-purger`, which holds `media.file.purge` in every tenant unless a tenant denies it. Under its fenced lease and the row's lock it removes the bytes, then records `bytes_purged_at` as an audited `Change`. Bytes already gone count as removed, so a retry after a lost record finishes the removal.
3. A failed removal retries with Queue's backoff for about an hour (12 attempts). The file then stays purging, unreadable, and a repeat purge queues the removal again. Once the bytes are gone a repeat is a no-op. A tenant that denies `media-purger` keeps purged bytes on disk.
4. A legal hold on the file (`base/media/asset`) or on its attachment (`base/media/attachment`) keeps the bytes: the job ends `legal_hold`, the file stays purging and unreadable, and a purge repeated after the hold is released removes them.

An impersonated session cannot rescan or purge: Queue refuses to enqueue for an impersonator.

The Malware scan page (`/system/media/quarantine`, exported as `QUARANTINE_PATH` for notices that link to it, Administration › Security) lists every file by status (Needs attention, Quarantined, Scan failed, Being checked, Not scanned, Clean and All). The count per status above the list is the only status filter: clicking one lists that status and clears the search, since a count is of the whole tenant. A purged file reads Purging until its contents are removed and keeps its place and its Purge contents button, so a removal that gave up or met a legal hold can be queued again; once Purged it leaves Needs attention, Quarantined and Scan failed and their counts, and stays under All. Per row, the list shows when it was scanned and which scanner and version decided it. A clean file is listed so a file the scanner let pass is on record, not missed; it has no actions. Managers get Scan again on a file that is not clean and not purged, and Purge contents on a quarantined or failed one. Purge confirms first. A database trigger keeps a purged file's verdict fixed and both purge times final.

`Media::quarantine_managers` returns the tenant's live staff holders of `admin.media.quarantine.manage` (at most 500, read in the caller's transaction), so another module can tell them about a file it holds; Core Document uses it for failed and unscanned document files.

## Resumable uploads

A live file input declared with `UploadSpec::resumable` keeps its chunks in a staging file here while they arrive, so a dropped connection, a restarted server or a reloaded page carries on from the bytes already there. Once every byte is there and checked, the file is held in the page's memory until the page takes it, as any upload is. The browser contract is [`docs/live-pages.md`](../../../docs/live-pages.md) (Resumable uploads); the decision is [ADR 14](../../../docs/architecture/decisions/14-resumable-uploads-stage-on-a-media-disk.md).

| Setting (global) | Default | Meaning |
| --- | --- | --- |
| `media.upload.staging_disk` | `local` | The disk staging files live on. While it names no configured, safe disk, resumable inputs hold their bytes in memory, at most 64 MiB |
| `media.upload.staging_hours` | 24 (1–720) | Hours an unfinished upload is kept for the person to carry on |
| `media.max_bytes` | 10 MiB | Also the largest resumable file, though never below 64 MiB |

- The Web host is the only caller. `staging(client)` resolves the disk, the size limit (`Staging::limit`: `media.max_bytes` clamped to 64–512 MiB, the same figure the host's `UploadSpec::limit` refuses a larger file by) and the lifetime once per announcement (`None` without a safe staging disk); the connection then goes back to the pool. `Staging::stage(scope, StagingRequest)` opens a `StagedUpload` without one, which writes chunks in order (`write`), hands over the bytes once all of them hash to the announced SHA-256 (`finish`), and `remove`s the file.
- A file lives at `staging/tenants/{tenant}/accounts/{account}/{key}` with mode `0600`. The key is the SHA-256 of the impersonating operator, the page service, the input, the size and the file's SHA-256, so only the same person choosing the same file in the same input finds it. Its length is the offset to resume from; reopening it hashes the bytes already there again.
- The first hash mismatch empties the file and the browser sends it again from the start; a second refuses.
- An account keeps at most 20 staging files: opening another removes the account's files nobody wrote to within `media.upload.staging_hours`, then its least recently written.
- The `base/media-staging-sweep` schedule runs hourly (`apps/base/schedule/README.md`). It removes every staging file nobody wrote to within `media.upload.staging_hours`, in every tenant. Files on a disk the setting no longer names are left for the operator.
- **`base/media-staging-sweep` runs as installed.** It removes the staging files of an account that never uploads again; they stay on the staging disk, which is usually the disk that also holds attachments. If an operator disables or pauses it, those files stay.
- Staging files are transport, not records: nothing about them is audited, and they are never scanned. The bytes reach an owner only through the completed `Uploads` entry ([File uploads](../../../docs/live-pages.md#file-uploads)), and whatever the owner stores goes through the usual checks and scan.

## Reading bytes back

**The Web host's two media routes send a file as they read it. A whole-file read waits for its own slot, and a privacy export streams** (issue 569, issue 1218).

| Call | For | Bound |
| --- | --- | --- |
| `open_signed_asset(db, id, token)`, `open_attachment(db, scope, public_id)`, `open_attachment_range(…)` | The host's Media routes and authorized [portal attachment deliveries](../../web/README.md#downloads) | A `FileStream`: the file opened off-connection after pre-flight authorization, then rechecked (and audited for attachments) before returning, with its `len`, `delivery(private)` and `into_reader()`. At most 64 streams can open at once. The next open returns `Busy`, which the host answers with `503` and `Retry-After: 1`. The slot is freed when the reader drops |
| `read_signed_asset(db, id, token)` | An owner that needs the bytes in memory (an image in a PDF) | At most 4 whole files in memory at once; the next waits without holding a pooled connection, then rechecks access, token expiry and scan state before returning bytes |
| `read_attachment(db, scope, public_id)` | Upload settlement only, which has to hand Artifacts the whole file | Its own 4 slots, not the stream slots and not the load slots, held until the caller drops the returned slot. The next settlement waits. Open downloads cannot fail it or make it wait |
| `copy_attachment_to(db, scope, public_id, writer)` | Upload settlement that stores the file from a file, never holding it whole | The same 4 settlement slots and the same checks and download audit as `read_attachment`; the caller flushes `writer` |
| `disclosed_attachment(db, scope, grant, subject, public_id)` | A privacy export | A `File::Stream`, with no slot. The bundle copies the file in chunks; the export does not hold it ([`base/privacy`](../privacy/README.md#documents)) |
| The scan job | The bound scanner | The scanner reads the file from disk as a stream; Media never holds it whole |

- The checks are the same either way (one code path each): the token or the owner's `Download`, the private-tree rule, the scan rule, and the download audit action before anything is returned (for byte ranges, see [Playback and byte ranges](#playback-and-byte-ranges)).
- Media releases any idle pooled connection before waiting for a load or settlement slot or opening/reading storage, and rechecks live authorization, token expiry and scan state before returning a stream or bytes; the connection is back in the pool before the first byte is sent, and the response carries `content-length`.
- No read of a stored file depends on `media.max_bytes` or `media.stream_max_bytes`: they limit new files, so lowering one never makes a stored file unreadable.
- The scan job measures the stored file before reading it: one larger than the scanner's `max_bytes` is never read.

## Signed streams

`stream_url` / `display_url` return `/media/assets/{id}/stream?token=...` where the token is `v1.{tenant}.{expires}.{hmac}` binding asset id, tenant and expiry. The token alone authorizes access to that public asset until it expires. The route verifies the token in constant time, then rechecks the row, tenant, private-tree rule and disk. Invalid or expired tokens and private assets get 403. Missing assets, linked files and unavailable storage get 404. See [Reads and owners](#reads-and-owners) for files held by scanning.

Only JPEG, PNG, GIF and WebP render inline, with no source filename in the response. Everything else is an
`application/octet-stream` attachment. Every stream sends `nosniff`,
`Content-Security-Policy: default-src 'none'; sandbox` and `private, no-store`;
build headers with `StreamFile::delivery`, never by hand. The Web host's
default security headers only fill gaps, so these win.

An asset in a tree containing a `private` row (a private attachment) is refused
by streams, derivatives, listing and deletion in either direction. The database
backs this: a private asset is always a lone original, and no row may name a
private asset as its parent.

## Subject owners

A module that needs private files for its records depends on `base/media` and contributes `Subject { owner: &OWNER }` under a stable lowercase key (`orders.order`) to `SUBJECTS`. `Media::authorize_subject` calls the owner's `SubjectOwner::authorize` with the caller's sealed scope and a `SubjectAction`. The owner resolves its live record and checks its own capability. Unknown subjects have no access.

For stored attachment downloads (including byte ranges) and metadata inspection, Media calls `SubjectOwner::authorize_attachment` with the subject ID and the attachment's public ID from the caller's tenant. The default delegates to `authorize`. If files can be removed independently from a shared subject, override the method to check access to the live subject and confirm that the specific attachment is still accessible. Batch inspection asks `SubjectOwner::authorize_attachments` for all files of a subject at once; its default calls `authorize_attachment` for each, and an owner may override it to check the batch with the same rules and per-file answers in fewer round trips. `count_attachments` is a subject-level count and continues to ask for subject-level authorization.

An owner whose records are about a person answers `person_subject` too, so a privacy request reaches their files (Personal-data erasure, below). Contributions from modules that do not depend on `base/media` fail at boot.

A module that only needs other modules to point at its records, not to hold files for them, registers a record kind with Base Records instead: [`../records/README.md`](../records/README.md). Its `RecordOwner` follows the same access pattern as `SubjectOwner`.

## Private attachments

Attachments are files a user, or a module's background job, adds to *someone else's* record (a ticket photo, an expense receipt, a file attached to received mail). Bytes are a `private` asset and the attachment row binds them to `(subject type, subject id)` with a state: `draft`, then `submitted`. `AttachmentSubject { kind, id }` names the record; `kind` is the key the owner contributed to `SUBJECTS` and `id` is the owner's own id, passed as text.

| Call | Takes | What it does |
|---|---|---|
| `upload_attachment(db, scope, subject, Upload, Rules)` | `&mut Db` | Owner `Upload` check, off-connection size/libmagic/allowlist checks (`Rules` may only narrow `media.max_bytes` and the allowed types: `media.attachment_allowed_types`, plus the [audio types](#audio) for a subject that accepts them), the draft cap (below), off-connection private write to `media.attachment_disk`, owner `Upload` check again inside the registering transaction, then a draft with a fresh ULID. A failed pre-commit registration deletes the file off-connection. |
| `inspect_attachments(db, scope, subject, &[UploadRef], &Rules)` | `&mut Db` | Read-only dry-run check for a batch of contract files (`UploadRef` borrows filename and bytes with no caller-claimed MIME type): checks batch size, refuses impersonation, authorizes `Upload`, verifies disk, scan policy (`ScanningRequired` when required with no scanner) and live draft cap, and runs off-connection size/libmagic/allowlist checks without writing bytes or database rows; reports batch vs indexed file refusals (`AttachmentBatchError`). |
| `upload_attachments_for_plan(db, scope, authority, subject, &[UploadRef], &Rules)` | `&mut Db` | Plan-scoped batch staging for a write contract's `prepare` / `prepare_with_files`: inspects every file off-connection before writing any bytes to disk (so a refusal on file #2 writes zero disk files and zero draft rows), writes each file to a server-generated private key, and registers each draft after re-proving `authority` (`SET LOCAL lock_timeout = '150ms'`), re-authorizing `Upload`, and enqueuing `base/media-scan` when a scanner is bound; any pre-commit failure deletes the new file off-connection and best-effort discards earlier drafts in the batch. |
| `upload_attachment_stream(db, scope, subject, StreamUpload, Rules)` | `&mut Db` | `upload_attachment` for a file read from an `AsyncRead` as it arrives; see Streamed attachments below. |
| `submit_attachments(&mut tx, scope, subject, ids)` | owner's `MutationTransaction` | Locks the rows in id order, requires every id to exist in this tenant and belong to this subject, asks the owner for `Submit`, then marks drafts submitted. Repeating it changes nothing and adds no audit row. |
| `retain_drafts(&mut tx, scope, subject, ids)` | owner's `MutationTransaction` | Same checks with `Retain`; sets `retained_at` so cleanup spares the draft. Submitted rows pass through. |
| `release_drafts(&mut tx, scope, subject, ids)` | owner's `MutationTransaction` | Same checks with `Retain`; clears `retained_at`, so cleanup removes the draft once it is older than 24 hours. For a draft the owner kept only while it needed it (a held upload until its scan settles). Unretained and submitted rows pass through. |
| `open_attachment(db, scope, public_id)` | `&mut Db` | Tenant-scoped lookup and owner `Download` check, off-connection open (releasing any idle pooled checkout), then live owner `Download` and scan-state recheck before recording the audit action `media.attachment.downloaded` (or `media.attachment.download_refused` with a reason code) and returning the `FileStream`. It is returned only after the action is recorded, so a download that cannot be audited is refused. Send it with `FileStream::delivery(true)`: private files always download as `application/octet-stream` (a media element's request for a playable recording is the one exception, see Audio). A caller that needs the bytes (a mail message, say) reads this stream. When every stream slot is taken it answers `Busy`: try again later. |
| `read_attachment(db, scope, public_id)` | `&mut Db` | For upload settlement only. The same checks and the same download audit as `open_attachment`, then the whole file with its settlement slot (4 at once). Keep the slot until the bytes are stored. It never takes a stream slot, so reader load cannot fail or delay it. |
| `copy_attachment_to(db, scope, public_id, writer)` | `&mut Db` | The same settlement checks and audit, copied into an `AsyncWrite` instead of held whole. |
| `stream_limit(db)` | `&Db` | The `media.stream_max_bytes` ceiling, so an owner reports the same limit a streamed upload is held to. |
| `open_attachment_range(db, scope, public_id, Option<ByteRange>)` | `&mut Db` | `open_attachment` narrowed to one byte range, for a player that seeks; see Playback and byte ranges below. |
| `discard_draft(db, scope, public_id)` | `&mut Db` | Uploader only (the same account, or the same system principal), drafts only, not while a legal hold names the attachment or its asset (`Held`), owner `Discard` check; commits the row deletions, releases the idle checkout, then removes the file off-connection (`CleanupFailed` if it cannot). |
| `cleanup_drafts(db, tenant, older_than)` | `&mut Db` | Trusted callers only. Removes that tenant's unretained drafts older than the age, re-locking and rechecking each and passing over any a legal hold names (on the attachment or its asset), releasing the idle checkout before removing each batch's files off-connection. Attributed to system principal `media.attachments.cleanup`. |

Every id is a request, never proof: a public id from another tenant is
`NotFound`, malformed or lowercased ids are `NotFound`, and the owner is asked
fresh on every call, so closing the record or revoking the capability stops the
very next download. Impersonated sessions are refused for submit and retain
because the row cannot name the operator. Submitted attachments have no delete
or update path: the API refuses (`ImmutableAttachment`), a database trigger
refuses raw writes, and the asset foreign key refuses removing the bytes.
Audit records name the binding, never filename, key or bytes.

`submit_attachments`, `retain_drafts` and `release_drafts` compose into the owner's business transaction, so a rollback undoes the binding. The other attachment calls above take `&mut Db`, so Media owns its transactions and releases any idle pooled connection across disk I/O.

For metadata only, see the [attachment inspection calls](#reads-and-owners).

The Web host serves `GET /media/attachments/{public_id}` for a signed-in
session only (no session redirects to `/login`; not found and wrong tenant are
404; an owner refusal is 404 when the owner answers `NotFound`, as for a removed file, and 403 otherwise, before any range is looked at). It never uses signed links. It serves one byte range on request (below).

### Streamed attachments

**A file too large to hold in memory (a call recording a connector fetches) is streamed straight to disk with `upload_attachment_stream`.**

- `StreamUpload { filename, reader, sha256 }`: any `AsyncRead + Unpin + Send` reader, and the SHA-256 the sender declared, if any.
- The same owner checks, draft cap, scan policy, registration and cleanup as `upload_attachment`. No pooled connection is held while the reader is read, so bound its time yourself (a fetch through `base/integration` does).
- The type is detected by libmagic from the first 7 MiB (libmagic reads no further from a pipe) before anything is written; active content and types outside the allow-list are refused with nothing on disk.
- Then each 64 KiB chunk is counted and hashed as it is written: one byte past `media.stream_max_bytes` (narrowed by `Rules::max_bytes`) refuses at once (`InvalidSize`), a declared SHA-256 the bytes do not match refuses at the end (`InvalidUpload`), and so does a reader that fails. Every refusal removes the partial file.
- Memory held: the 7 MiB prefix and one chunk, whatever the file's size.
- The file is scanned like any other: the scanner reads it as a stream, unless it is larger than the scanner's `max_bytes`, which makes it `too_large` (`failed` under `required`, `unscanned` under `when_available`).
- `media.stream_max_bytes` is separate from `media.max_bytes` because files that are held in memory (page uploads, `upload_attachment`) are the ones `media.max_bytes` keeps small.

### Audio

**Audio is accepted only by a subject whose owner opts in.**

- A `SubjectOwner` that answers `accepts_audio()` yes (default no) adds the operator's `media.audio_allowed_types` to the attachment types for its uploads, streamed or not. `Rules::allowed_mime_types` may still narrow them.
- `media.audio_allowed_types` admits only `audio/` types. Its default is the types libmagic names that browsers play: MP3, WAV, Ogg/Opus, FLAC, M4A/MP4, AAC and WebM audio.
- Play a recording with `<audio src="/media/attachments/{public_id}">` in your page. For a request a media element makes (`Sec-Fetch-Dest: audio` or `video`), the attachment route sends a default audio type as itself, `inline` (`FileStream::player_delivery`), and still sends `nosniff`, `default-src 'none'; sandbox` and `private, no-store`. Every other request, such as opening the link in a tab, downloads it as `application/octet-stream` like every other private file: the sandbox policy would block a player page from loading it anyway. Any other audio type an operator allows always downloads.

### Playback and byte ranges

**`GET /media/attachments/{public_id}` serves one byte range, so a player can seek in a long recording.**

| Request | Response |
| --- | --- |
| No `Range` | `200`, the whole file, `accept-ranges: bytes` |
| `Range: bytes=a-b`, `bytes=a-` or `bytes=-n` | `206 Partial Content`, `content-range: bytes a-b/size`; a last byte past the end is the end |
| A first byte at or past the end, or `bytes=-0` | `416 Range Not Satisfiable`, `content-range: bytes */size`, no body |
| Several ranges, another unit, a malformed value, a number past 64 bits, or an `If-Range` | `200`, the whole file (RFC 9110 lets a server ignore a range) |

- Parsing (`ByteRange::parse`) takes digits only, refuses a last byte before the first, and checks every bound against the length the file had when it was opened, so a range never reads outside it.
- Every request, ranged or not, asks the owner before and after the file is opened, rechecks the scan state and audits a refusal (`media.attachment.download_refused`). A refused reader gets `404` (the owner answered `NotFound`) or `403` and no bytes or size.
- **Download audit:** a whole download is always recorded as `media.attachment.downloaded`. One playback sends many ranged requests, so a delivered range is recorded (with `range` in the payload) unless the same reader's delivery of the same file was already recorded within the last 10 minutes by any server process (the window is kept in `base_media_playback_windows`, one atomic upsert per ranged request). Every reader who gets bytes is on record at least once per file per 10 minutes; a seek does not add a row. An unsatisfiable range delivers nothing and records nothing.

### Abandoned drafts

**Unsubmitted drafts cannot fill the disk** (issue 570).

- An uploader (an account, or a system principal) keeps at most 200 unretained drafts per tenant: one submit binds at most 200. At the cap an upload first removes that uploader's own drafts older than 24 hours, then refuses with `TooManyDrafts` before any bytes are written. Concurrent uploads by the same uploader may pass the cap together.
- The `base/media-draft-cleanup` schedule (hourly, each tenant) removes every tenant's unretained drafts older than 24 hours through `cleanup_drafts`, expired staged image uploads through `cleanup_staged_images`, and due retired slot images through `cleanup_retired_images`. Like every Base schedule it runs as installed, unless an operator disables it or the tenant withdraws scheduled work (`apps/base/schedule/README.md`, Per-tenant reach).
- Remove one tenant's abandoned drafts, expired staged images and due retired images now with the host command:

      bilibi-web media-cleanup --tenant ID [--hours POSITIVE_INTEGER]   # default 24

### Stored by a system principal

**A declared system principal may upload, submit, retain and discard attachments exactly as a person does** (issue 434, migration `base-media-005-system-uploader`). A mail import or connector job keeps the files it receives without a person present.

- Seal the job's scope with `SystemAuthentication::for_system` and pass it to the same calls; write with `scope.mutation_context(..)`, so audit shows `System · <principal>`.
- Media refuses an anonymous system scope, a principal no module declares (even one sealed with `Authentication::for_principal` directly), and a transaction whose context is not that scope's principal. An impersonated session is still refused for submit and retain.
- Your `SubjectOwner` decides which principal may act on a subject, as it decides for a person: answer `Upload` only for the principals you accept (`scope.principal()`), or check a capability granted to the principal by name.
- Nothing is more trusted: size, libmagic type, active-content refusal, the allow-list, `Rules`, malware scanning, the `required` policy and the owner's `Download` check are the same.
- The row records `uploaded_by_type = 'system'` and `uploaded_by_principal`, with `uploaded_by_id` empty; the asset records `created_by_principal`. `Attachment::uploaded_by` is `Uploader::System(name)`.
- An infected file it stored has no account to tell, so only the tenant's quarantine managers are told. The quarantine list and `base.media.quarantine.list` show `uploaded_by_principal`.
- `cleanup_drafts` removes its abandoned drafts like a person's.
- A system principal stores only private attachments: `put_upload`, `store` and derivatives stay a person's (`Forbidden`).

### Personal-data erasure

**Only a sealed `base/personal_data` grant reaches a subject's files for a request** ([ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md), migration `base-media-004-erasure`).

- A grant reaches a subject when its kind is in some store's `person_subjects` and its ID is one of the contact records of the request's person (`People`), or when its registered owner answers `SubjectOwner::person_subject` yes for those records: a record about a person (a case) whose ID is not a person ID. A sweep grant names no person: it reaches a subject only when its registered owner answers `SubjectOwner::swept_subject` yes, that is, the owner's own retention sweep erased that record.
- The owner vouches for the whole subject, never one file: yes reaches every attachment filed under it. Answer yes only when every file under that subject belongs to the grant's person. If one record holds different people's files, file each person's attachments under a separate subject (for example, a note) that the owner can vouch for. The default answers no.
- The owner answers from its own live record on the caller's connection (inside the erasure's transaction for `erase_attachments`), for `scope`'s tenant. A held erasure may resume much later, and `remove_erased_bytes` asks again after commit: keep the subject linked to the person until no hold keeps any of its files and their bytes are removed.
- `disclosed_attachments` / `disclosed_attachment` (with `Disclosure`): every live attachment of the subject, and a stream of one file's bytes, for an export; the subject's owner is not asked to authorize (only, for a subject that is not a person ID, whether it is the person's). `disclosed_attachment` returns `bilibi_personal_data::File::Stream` (see [Reading bytes back](#reading-bytes-back)). A file that is not readable (pending, infected, failed, purged, or unscanned under `required`) is `File::Withheld(NotCleared)` and one whose bytes are gone `File::Withheld(Missing)`, which the bundle lists instead of failing (issue 567). A disk that cannot be read is still an error, never a shorter export.
- `erase_attachments(tx, scope, &Erasure, subject, &Holds)`: each attachment no hold names, on the attachment or on its asset, becomes a tombstone and its asset row goes, through `base_media_erase_attachment` (the only path the guard admits). The asset's change records `original_filename` as `[erased]`; the caller clears both kinds' evidence (`base/media/attachment`, `base/media/asset`). `erased_by` names the user, or is empty when a system principal erased (owed cleanup after a hold). The asset kind's personal field is declared in `base_personal_data_kinds` by this migration.
- `remove_erased_bytes(client, scope, &Erasure, subject)`: one file per transaction, in id order, claimed under its row lock, removed and recorded once; `Removal.more` says files remain. A file that will not go is passed over for the rest of the call, so later files still go, and the call then answers `CleanupFailed`.
- **Retention sweeps** (`base/privacy` record classes): the owner's sweeper marks its record swept, then calls `erase_attachments` in the sweep's transaction (holds on an attachment or its asset keep it, as for a request), returning the erased attachment and asset rows as `ErasedRecord`s so their evidence is cleared. Its `Sweeper::after_sweep` then calls `remove_swept_bytes(client, scope, &Erasure, kind)`: under the sweep grant only, it removes the bytes of erased files of that kind's subjects whose owner answers `swept_subject` yes, through `remove_erased_bytes`, at most one batch per call (`more` says call again); a subject the owner does not vouch for is left for its own request. `swept_subject` answers from the owner's live record, so keep the record marked swept until no hold keeps any of its files and their bytes are removed.
- `count_attachments` counts a subject's files for a reader its owner allows.
- An erased row never changes again. `ImmutableAttachment` still refuses every other update or delete.

## Manual walkthroughs

### Scanning

`scan-walkthrough` binds a fixture scanner that lives only in that executable: a file holding the EICAR test string is infected, everything else is clean, and it answers `Unavailable` while `<BILIBI_MEDIA_DEMO_ROOT>-scanner-down` exists. While `…-scanner-slow` exists a scan takes three seconds, a scan that starts while `…-scanner-stale` exists calls the file infected (`Stale-Signature`), and it accepts at most 1 MiB. Run it like `media-walkthrough` below. `prepare` (default) runs Queue's executor in process and prints pending then clean or infected files, refused downloads and submissions, notices, the quarantine list per tenant, a stopped scanner ending `failed`, rescan, a rescan overtaking an older scan still running, the size limit read from the stored bytes, a verdict that cannot be recorded settling `failed` (`scan_error`), a purge whose audit row is refused leaving the bytes and the row as they were, purge with its removal job, a tenant that denies the principal's declared capability, and the verdicts, purge requests and removals in the audit trail. It ends with a declared system principal (`walkthrough-mailbox`) storing a clean and an infected file, the refusals (active content, an undeclared, anonymous or unaccepted principal, another tenant, an impersonated user), submit, discard and cleanup. `no-scanner` shows both policies without a scanner. `pdf-text` checks `Media::pdf_text` and `UploadEntry::share` against the real sandbox: single- and five-page selectable PDFs, refused over-five-page (`TooManyPdfPages`), blank, damaged, non-PDF and oversize inputs, the `required` scan policy with infected and clean inputs leaving no stored asset, and upload-budget release. `-- serve` (with `APP_ORIGIN`, `BIND_ADDR`, the signing keys, and `BILIBI_SCAN_FIXTURE=none` for no scanner) runs the real host with the fixture scanner, the fixture ticket owner and the executor, for the Malware scan page and `/media/attachments/{id}`.

### Streamed recordings and playback

`playback-walkthrough` (run like `media-walkthrough` below) streams a 200 MiB WAV into a fixture `walkthrough.recording` subject that accepts audio and checks the process's peak memory grew by under 48 MiB. It also shows a range whose audit record fails claiming no window, and, with both size settings lowered, the recording read back and scanned in full within the same memory budget. It shows each streamed refusal leaving no file (audio to a `walkthrough.memo` subject that does not accept it, one byte over a ceiling, a wrong SHA-256, HTML, an empty file, a reader that fails, another tenant), `Range` parsing, ranged reads yielding the source's bytes, `416` cases, the inline audio headers, one download record for five ranged reads, and an owner refusal that delivers nothing for any range. It exits non-zero when a proof fails. `-- serve` (with `APP_ORIGIN` and `BIND_ADDR`) runs the real host with the same owners, to play the printed recording in a browser and fetch ranges with `curl`.

### Attachments

`attachments-walkthrough` covers the attachment lifecycle; its fixture subject
owner is the `walkthrough.ticket` rows in a `walkthrough_tickets` table the
example creates in the disposable database. Run it like `media-walkthrough`
below (adding `media.attachment_disk` is done for you); it prints outcomes for
uploads, ULIDs, rejected files, tenant and owner rechecks (including one removed file refused while its sibling still opens), submit, retain,
discard, immutability and audit, checks that a delivery (also one made while impersonating) and an owner refusal each record their download action without naming the file, checks that `read_attachment` still returns the file while every stream slot is taken, checks that an uploader's 201st unsubmitted draft is refused until one of their drafts is older than 24 hours (which the next upload then removes), and finishes by printing ids. Then
`-- serve` (with `APP_ORIGIN` and `BIND_ADDR`) runs the real host with the
fixture owner registered: sign in with the walkthrough fixture accounts and fetch
`/media/attachments/{id}`, or change the ticket row with `psql` and watch the
next request flip to 403 (ticket closed) or 404 (the attachment's ID added to
`denied`). Backdated drafts can then be removed with
`bilibi-web media-cleanup --tenant 1`.

### Images from AI Connect

`image-upload-walkthrough` (`scripts/run-walkthroughs.sh media-image-upload`, a seeded database) connects an agent and, through MCP plan and commit, stores a PNG for `profile_image`, a GIF for `public_site_logo` and a PNG for the `branding.logo` setting, and saves each with its own operation. It shows the refusals: text named `.png`, one byte over the profile picture's 1 MiB, a GIF for a profile picture or a brand image, an unknown `kind`, an unknown asset id on the profile save, and a viewer storing the site logo or brand image (their own picture is allowed).

### Assets and subject owners

On a disposable database run the host's `migrate`. Set
`DATABASE_URL`, `BILIBI_DISPOSABLE_MEDIA_DEMO=yes`, `BILIBI_MEDIA_SIGNING_KEY`
and `BILIBI_MEDIA_DEMO_ROOT` (a scratch directory the command makes `0700`), then
run `cargo run -p bilibi-media --locked --example media-walkthrough`. It appoints
tenant 1 operator, stores a PNG and a note, shows rejected active-content,
oversize, empty and unsafe uploads, derivative and private-tree rules, tenant
isolation, token refusals and subject owners, checks that 64 streams open at
once, a 65th is `Busy`, a stream yields exactly the stored bytes and a
dropped reader frees its slot, and prints signed paths. Start the
app with the same signing key and `curl` those paths; run again with
`-- delete <id>` for a separate-process delete. It is a demonstration, not a
test harness; its fixture subject owner lives only in the example executable.
