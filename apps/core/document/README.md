# Documents

`core/document` is the shared library for named business documents, their revisions and the records they relate to.

## What this module owns

- One document record with a name, filing company, publication date, category, optional subcategory, type, status, optional tenant-unique integration sync ID and optional [relation to another document](#document-relations).
- Numbered revisions with their own date, change log, optional label, optional reference to an earlier revision of that document, and internal file or external HTTPS link.
- Links to registered records. A link helps people find an already-authorized document; it never grants access.
- Explicit user grants for view, download, manage and share permissions.
- Shares with portal customers: one customer Person, or a Company for every business customer who signs in for it, and the portal's own read of them (`/portal/documents` and the `portal.documents` panel).
- Personal favourite and follow marks: a person's own flags, never shared. A follower is notified of a new revision while they can still see the document.
- Library actions: one-step add, find duplicates, copy, merge and delete one or many.
- The file ledger and the `core.document` Artifact owner.
- One Documents list, one document record page, metadata CSV export, file downloads and agent operations.
- The Documents panel on Core company and Core person pages, and on any Domain record page that renders the `record.documents` slot.

Base owns private bytes, malware scanning, retention and legal holds. Domains own their approval, signature, employment, purchasing, fulfilment and customer-portal workflows.

## Access

Every metadata read starts with `core.document.view` and an explicit grant for the signed-in user. A file download also needs `core.document.download` and the grant's download permission, with no desk required in the filing company; the record page links a revision's file only for a reader who holds both. Changes need `core.document.manage` and the grant's manage permission. Access changes need `core.document.manage` and the grant's share permission.

Creating a document gives its creator view, download, manage and share permissions. Sharing accepts only an active account; there are no whole-company, role or team grants.

**System-principal filing.** A named system principal (such as a verified webhook identity) has no desk and cannot call `store_file`, `store_file_stream`, or `create` without a company. Instead, `Documents::store_file_for_company`, `store_file_stream_for_company`, `create_for_company`, and `preview_create_for_company` (and `core.document.create` with `company_id`, refused for a person) store and file both internal uploaded files and external links under an explicit live operating company of the principal's own tenant that its `core.document.manage` system grant names (`authz_system_grants.company_ids`); another company, a trading partner, an archived company, a cross-tenant company, or a principal whose saved grant names no company is refused. The principal is recorded in `stored_by_principal`, `created_by_principal` (and `linked_by_principal`, `protected_by_principal`, `granted_by_principal`), with `created_by` `0` in Rust structs and `NULL` in SQL (migration `core-document-021-system-filer`), and shown as `System · <principal>` on the record page. **A system-filed document starts with no `core_document_access` rows**, so staff cannot find, open, or manage it until access is granted; callers should `share` (with `email: false`) for the relevant active user accounts in the same transaction. While the principal holds `core.document.view`, `core.document.manage`, and that named company on its grant, it may read, update, add revisions (including new stored files), link, unlink, protect revisions, share, unshare, delete unprotected documents, and merge the documents it filed (email links and customer shares remain user-only). Proof: `apps/core/document/examples/system-filing-walkthrough.rs`.

**A sharer gives at most what their own grant holds.** Share refuses:

- your own account: nobody changes their own grant, so a sharer cannot lift their own end date or add download;
- download or manage when your own grant lacks it;
- no end date, or a later one, when your own access ends (**Access until** must be no later than your own last day);
- the creator's account, unless you are the creator; `unshare` likewise removes the creator's grant only for the creator, and nobody removes their own.

Links, filing-company membership and access to a linked record do not expose a document. List results, record reads, related-record filters, search, CSV export, revision metadata and Artifact reads all apply the same explicit grant. Global search uses Base Search over the grant-filtered Grid source, matching name words and integration sync IDs through a generated, GIN-indexed vector, plus parts of the name and close spellings through a trigram index (migration 018); a view-only grant exposes metadata but never file bytes.

## Sharing by email, and when access ends

- **Share** gives one active account an explicit grant. With **Access until** (`until`, the last day on the filing company's [calendar](../../base/datetime/README.md#company-days)) the grant stops working after that day: every read, download and edit rechecks it, so an ended grant hides the document like no grant at all.
- **Email them a link** (`email`) mails the grantee a link to `/documents/{id}`. The link carries no token and no file: it opens only for that account, only while the grant lasts, and the sharer needs the share permission as before. Emailing a name out is a disclosure, so it is durable, limited and audited:
  - The request is one audited `core_document_emails` row (`core.document.email` changes, ids and a reason code only, never an address, name or link), written in the share's own transaction, with a durable Queue job (`core/document-email`) for a queued one.
  - Limits, counted under a lock: `core.document.email_actor_per_hour` (20), `core.document.email_recipient_per_day` for one person and one document (3) and `core.document.email_tenant_per_hour` (200). Over a limit the grant is still saved and the request is recorded `rate_limited`; the page and `core.document.share` say so.
  - Delivery rereads everything: the sender may still share the document, the document is not being deleted, and the recipient still holds an unended view grant and the view capability. Otherwise nothing is sent and the row settles `suppressed`. The message carries the document's name as it is *now*.
  - Outcomes `sent`, `failed` (after five attempts) and `suppressed` are audited. A crash between sending and recording sends once more.
  - A job Queue ends without settling the row (the sender lost the right to share first, or it ran out of attempts) is told to the owner by Queue's ending hook, as `document-monitor` (which holds `core.document.email.fail`): the row settles `failed` with `cancelled_email_refused` or `discarded_…` as its reason, fenced by the row's `job_id`, so it never waits in `queued` or counts against the limits for ever. Share again with **Email them a link** to send it once more; a failed row counts for no limit.
- Still named people only: an email address gives no access by itself, there are no public links, and merge carries a source's live grants (an ended one is dropped; a grant with no end beats one with an end).

## Shared with portal customers

A customer signed in to the portal (ADR 16) sees only the documents staff shared with their own record, and downloads their latest file.

- **Who shares:** someone with `core.document.manage` and the document's share permission, as for an account grant, on the record page's **Customer sharing** card or with `core.document.customer_share`. The recipient is a contact (`person`, one customer) or a company (`company`, every business customer who signs in for it); it must be a record the sharer may see (`base/records`). Only a document that keeps a file can be shared: a link is refused.
- **Available until** (`until`, the last day on the filing company's [calendar](../../base/datetime/README.md#company-days)) ends the share after that day. Sharing again with the same customer replaces the end. **Stop sharing** (`core.document.customer_unshare`) revokes it at once.
- **What the customer sees** (`Documents::shared_with_me`, `portal.document.view`, which every invited customer holds through `portal_customer`): documents with an unended share to their Person, or to the Company they sign in for (a private individual has none), in their tenant, not being deleted and not past their expiry date. A document linked to a record protected by that owner's `base/records` portal Step-up rule stays out of the rows and count until this portal session holds the same operation. Name, publish date, last update, the latest revision's file name and size, when it was shared with them and when the share ends; never the filing company, grants, links, other revisions or change logs. Nothing else is listed or counted.
- **Share time** (`SharedDocument::shared_at`): the latest `shared_at` among the unended shares that reach this customer (their Person's and their Company's). Sharing again with the same recipient moves it to that moment. Another customer's share never counts, even on a document both can see.
- **Order** (`PortalFilter::sort`): `Sort::LastRevision` (the default) ranks by the latest revision; `Sort::SharedAt` ranks by the share time above, so a document shared today comes first even when others have newer revisions. Every order breaks ties by document id in the same direction, so pages never repeat or skip a row. `Name`, `PublishDate` and `Created` work as in the staff list. The staff list orders `Sort::SharedAt` as `Sort::LastRevision`, so it reveals nothing about customer shares.
- **List consistency:** candidate links, owner protection checks, counts and rows use one read-only `REPEATABLE READ` transaction, so a concurrent share cannot introduce a document whose linked records escaped the protection check.
- **Download** (`/portal/documents/{id}/file`, `Documents::read_shared_file`): the latest revision's file, only when its scan is clean. On phones, both the list and the panel show the file, when the share ends and either **Download** or the availability message. The facade applies the linked-record Step-up restriction above before reading bytes; a protected document returns `NotFound` and audits `record_step_up`. Files are read through `Artifacts::for_portal` so Base audits the read as the customer and the Artifacts owner rechecks the share, the scan and the document inside that read. The route opens on `portal.account.view`, so the facade decides and audits every refusal.
- **Legal hold and retention** keep a file; they never hide or show it. A held document stays shared until a share ends or is revoked, and cannot be deleted while held. Deleting a document removes its customer shares with it; a merge moves a duplicate's live shares the survivor lacks; a copy has none.
- **A Domain's portal page** (a live page) mounts the panel: a `PanelSpec` whose `embed` is `document.portal-documents` (slot `portal.documents`, `EmbedContext::Portal`) and whose path holds `panel` (its anchor) and, to narrow to its own record, `kind` and `id`, as staff record pages pass them to `record.documents`. The panel lists at most 10 shared documents related to that record, newest first, and **View all** opens `/portal/documents?related=<kind>:<id>`. The record filter only narrows what is shared with the customer; it never shows more.
- **Times** on the portal show in UTC: a customer has no company zone. **Available until** is the last day on the filing company's calendar.
- **Proof:** `apps/core/document/examples/customer-share-walkthrough.rs` (below).

```sh
BILIBI_DOCUMENT_CUSTOMER=disposable BILIBI_DOCUMENT_CUSTOMER_ROOT=/an/empty/folder cargo run -p bilibi-document --example customer-share-walkthrough --locked
```

On a migrated, fixture-holding, seeded disposable database (as for the audit coverage check), it shares files with an individual customer, a business customer's company and nobody, then checks that each customer lists and downloads only their own, each entry carries that customer's own share time and `Sort::SharedAt` ranks a document shared again ahead of newer revisions (ties by id, pages agreeing with the whole list) while `Sort::LastRevision` is unchanged, a document linked to a protected record is absent before Step-up and listed and downloadable after it, a pending and an infected file are refused, a revoked or ended share disappears, another customer, another tenant's customer and a customer without the capability are refused, and every download and refusal is audited as the customer.

## Expiry and its reminder

- Set **Expires** (`expires_on`) when adding a document or edit it in place on its page. Past it, the page and the list show it as expired whatever its status says; the list filters **Expired**, **Expiring in 30 days** and **Needs a reminder**. All of these use the filing company's [day](../../base/datetime/README.md#company-days).
- Changing an expired document’s expiry to today or later, or clearing the date, restores **Active** in the same update. An explicit status in the update takes precedence. Other statuses and unchanged dates keep their status.
- An hourly per-tenant scheduled job (`core/document.expiry`, worker `core/document-expiry`, `Reach::EachTenant`, [ADR 17](../../../docs/architecture/decisions/17-per-tenant-scheduled-work.md)) finds active (`status = 'active'`), non-deleting documents whose `expires_on` has passed in their filing company's time zone (`localization.timezone`, falling back to the tenant default, then `Etc/UTC`) and sets `status` to `expired` with one audited `core.document.document` change per document. `draft`, `archived`, and custom statuses are left unchanged. Like every `EachTenant` definition it runs as installed; an operator can disable or pause it on `/system/schedule`, and a tenant administrator can withdraw scheduled work on Automation access (`scheduler` + `admin.schedule.tenant-work.execute`) or run it on demand with tenant **Run now**.
- `active` and `expired` are `.locked()` starting codes on `core.document.status` (seeded via `core-document-picklists-v2`), so operators can relabel, translate, or reorder them without retiring the codes. The sweep writes the stable `expired` code directly, so it never fails if a tenant relabels `expired` or has not reconciled `core-document-picklists-v2` yet. Proof: `BILIBI_DOCUMENT_EXPIRY=disposable cargo run -p bilibi-document --example expiry-sweep-walkthrough --locked`.
- The second seed restores either reserved code if retired and adds a missing code when the list has room. If a list already has 500 values and lacks `expired`, it keeps the values and logs the tenant and missing code; a missing `active` still refuses reconciliation. See [Pick-lists](../../base/picklists/README.md#starting-values) for the capacity rules.
- Setting the date attempts to create one Core Activity task, "Document <id> expiry", related to the document and due `core.document.expiry_reminder_days` (default 14, Settings › Documents) before the date at 09:00 where your current company is. It is private to its owner (`expiry_user_id`) and rings their bell through Core Activity's reminder sweep; there is no second reminder system. The task is made only when the actor holds `core.activity.manage`; known eligibility failures save the date and store `expiry_reminder_reason` while database or audit failures roll back. Date corrections preserve an eligible chosen owner.
- `core.document.get`, `core.document.list`, committed create/update results, `core.document.reminder.set`, the document page and the Documents list all use one batched `Documents::reminders` read. `expiry_reminder` is null without a date; otherwise its status is `missing`, `stale` (deleted, unlinked or owner access ended), `private` (for a document manager who cannot view another person's private task), `unavailable`, `open` or `closed`. Visible tasks include `activity_id`, `assignee_user_id`, `due_at`, `reminder_minutes`, `alerts_can_run` and `site_reminders_off`. Previews on create and update return `expiry_reminder_plan`. Saving the same date retries a missing or stale reminder without replacing a live open or completed task. Renaming alone preserves the task.
- **Set reminder** and **Assign cover** call `core.document.reminder.set` with the document's version, verifying Document and Activity rights and the assignee's active document access without granting access or retaining old guests.
- The task names no document and no date, so a bell or email it sends discloses nothing to someone who has lost access; its related-record pill names the document only to a reader who may still view it.
- Changing or clearing the date, deleting or merging the document, or removing the reminder person's access removes the old task in the same transaction through `Activities::delete_related`, whoever created it. A task that cannot be removed fails the change.

## Custom fields

Documents is a `base/custom_fields` record type (`document`): an administrator adds the field types offered by Base Custom Fields without a release (ADR 21). Values live in `core_documents.custom_fields`, checked with `CustomFields::validate_locked` in the same write as every other change. A several-choices value is a JSON array of codes; a record value is the record's id as text.

- **Page:** the active fields show as facts that edit in place (`save_custom_field`, through `core.document.update`). Several choices edit as a multi-select (the ticked codes, joined by commas, become the array). A record field shows the record's pill, named with the reader's access (Restricted when they cannot see it); an editor gets a picker that saves a pick at once (`pick_custom_reference`) and clears it with Remove (`clear_custom_reference`), each naming the field as `key`, searching on `custom_reference_change`. A refusal shows under the picker.
- **Agents:** `core.document.create` and `.update` (inside `patch`) take `custom` as `{key, value}` pairs (`value` text, or null to clear) or `{key, values}` for several choices (an empty list clears); one pair carries exactly one of them. `core.document.get` returns `custom` as `{key, label, type, value}` for the active fields, with `target` (the record kind) for a record field; `value` is the stored JSON (an array for several choices, an id for a record: name it with `base.records.resolve`). Find keys with `base.custom_fields.list`.
- The copy icon carries the values over, checked again for the copier (a record they cannot see is refused); **merge** keeps the survivor's.
- Not yet: a custom field as a list column or filter, and a field in the New document dialog.

## Library actions

- **Marks:** `mark` sets the reader's own favourite and follow flags on a document they may see. The list filters on them (`show=favourites` or `show=following`). Deleting or merging a document moves or removes its marks.
- **Duplicates:** `duplicates` lists other documents the reader may see that share a file hash with any revision, the same latest link, or the same name. A document the reader has no grant on is never named or counted. After an upload the New document dialog warns with `duplicates_of_file`.
- **Copy:** The sync ID and document/revision lineage are cleared on a copy. `core.document.copy` stores a private duplicate of the latest clean file before the write (bytes cannot go through a contract, like `store_file`), then creates a new document named "Copy of …" with the same publish date, category, sub-category and type, the list's default status, and one revision whose change log is "Document created". The caller does not name a file. A link is copied without a file. The page's Copy action calls that operation. Links, grants and marks are not copied: only the person who copies can see the copy until they share it. It needs `core.document.manage`, the download grant on the source, a clean latest file and the actor's company, the same checks as storing a file.
- **Merge:** A source with an integration sync ID must have it cleared before merging. Incoming document relations to a source point to the survivor and keep the related revision ID because moved revisions keep their IDs. A relation from the survivor to a source clears to prevent the survivor from pointing to itself. Revision replacement IDs remain stable when revisions move. `merge` folds one or more duplicates into a survivor. Each source's revisions are renumbered after the survivor's latest with the change log saying where they came from, so no file is lost; links, marks and the explicit grants of active accounts are combined (permissions OR together); each source is removed along with its expiry reminder task (the survivor keeps its own date and reminder) and `base/records` redirects references to it. It needs `core.document.merge`, `core.document.manage` and the explicit manage and share grants on every document, because merging unites who may read them. The actor's own live grant on each document must also include download and have no end date: the survivor's creator holds a full grant with no end, so a merge of a document they hold less on would widen their own access past what #584's bounds allow. `may_merge` applies the same test. The documents must all keep files or all keep links, and be filed under one company. A source revision that is retained or under legal hold keeps its document, number, change log and file (ADR 23), so the merge is refused. A revision protected for a related record cannot be moved or renumbered as a merge source; it keeps its document and revision number when its document is the survivor. Core Document checks the protection while participant document rows are locked in preview and commit. A pending scan on any merge participant also refuses preview and commit until it settles; the worker still targets the stable revision ID.

## Add document

- **Add document** (`quick_create`, with `core.document.manage`) files a document in one step, from the list header and from a record's Documents panel. One form takes a file or an https link, a name, an expiry date, a related record, a category and a type. **Add document** keeps the file and creates the document through `core.document.create`. On the list, the success message links to the document. **More details** opens the full New document form with the file and all the values entered so far.
- The name is the file's name when left blank (a link needs one). The category and type start at the pick-lists' defaults (`other` out of the box; an operator changes or clears them on the pick-lists page) and can be changed in the form. Status, publish date and the rest take the same defaults as any create.
- From the panel, or from the list filtered to one record (`related=<kind>:<id>`), the new document is related to that record in the same write. The New document dialog on a filtered list does the same.
- If creating the document is refused after the file is kept, correct the form and press **Add document** again. If the file itself is refused, check the file error and choose a file that meets the requirements. A file another document you may see already holds is filed anyway. The message says how many hold it.
- The New document dialog (**More details**, or the list address with `new=1`) is the place for a publish date, status and sub-category.

## Preview

- A row's **Preview** icon (with `core.document.download`) opens the document's latest file in place, in a dialog with a Download link beside it, for a revision whose type is a PNG, JPEG, GIF or WebP picture, a PDF or plain text. Other types (Office files, CSV, a link) show no icon: the browser cannot show them in place.
- The icon shows only for a document the reader holds an unended download grant on. The dialog frames `/documents/{id}/revisions/{revision}/preview`, a download route like the file download that calls `Documents::read_file`: the same read, the same `core.document.download` and grant checks and the same audit as the file download, never a second path to the bytes. It answers through `FileBody::preview` (`base/ui`), which shows only those types (anything else is not found), with the download's response policy: no scripts, framing by this origin only, `nosniff` and `no-store`.
- The page reads nothing itself, so a grant ended or a file quarantined after the list drew shows the frame the same refusal a download gets.

## Files and scanning

`store_file` validates the configured size and file types and stages the upload through `base/media`. A quick clean verdict copies bytes into private `base/artifacts`; a pending verdict may become an internal revision while its bytes remain in Media and unreadable. Infected, failed and unscanned verdicts also become held revisions. The owner-issued `artifact_id` input is opaque: for a held file it is an `upload:` token, and no placeholder Artifact is stored. The ledger retains Media's public attachment ID for a held revision, never its bytes or disk path.

To add a file revision, upload the file under the company that filed the document.

**From an agent**, `core.document.create` and `core.document.add_revision` take the file as base64 `content` (at most 8 MiB decoded) with `file_name`, on MCP and `/api/v1` alike, through plan and commit (not a review card). It is stored by this same `store_file` when planned and again when committed; the unattached copy is removed by its discard job. For a larger file, an MCP client that holds its bearer token sends the bytes to `POST /mcp/uploads?file_name=<name>` on the same origin as its MCP connection, with `Content-Type: application/octet-stream` and its bearer token. The body is streamed to disk, never held whole, up to the smallest of `core.document.max_upload_bytes`, `artifacts.max_bytes` and `media.stream_max_bytes`; the answer's `max_bytes` names that figure. The answer's `artifact_id` is what `core.document.create` and `core.document.add_revision` take, and the endpoint calls this same `store_file`, so the page's size, type, malware-scan and permission checks apply unchanged. The app never gets more than the person it acts for: `store_file` checks `core.document.manage` and the working company, and the document write is still reviewed.

An AI app whose hosted client cannot send raw HTTP can call `core.document.upload_link` instead. Its commit returns a short-lived, single-use `POST /mcp/uploads?ticket=<token>` URL once, valid for `core.document.upload_link_minutes` (15 by default); only the token's SHA-256 is stored. Posting to it needs no bearer token: it consumes the ticket, re-proves the link owner and workplace live, and stores the file under the same rules. It also rechecks the AI connection that issued it: the link stops working once that connection is revoked, loses the effective permission it had, expires, moves to another tenant or company, or the tenant turns AI Connect off. Anyone holding the URL can use it once until then, so it is returned as a one-time secret and never shown again.

**Reading a stored file from an agent** uses `core.document.read_file` (up to `INLINE_READ_BYTES`, 4 MiB, returned as UTF-8 text for textual MIME types or standard base64 otherwise). It calls `Documents::read_file_within` under the same `core.document.download` capability, explicit unended document download grant, clean-scan check, tenant/company scope and `artifacts.read` / `core.document.download_refused` audit rules as the browser download. Authorization and scan checks run before the size cap, so unauthorized callers never learn a file's size and oversized files are refused before bytes are read from disk; browser download routes continue to require the browser session cookie alone and never accept a bearer token. Proof: `apps/core/document/examples/ai-read-file-proof.rs`.

A declared `document-scanner` Queue job rechecks a pending attachment under the owner-scoped Media inspection grant. Only a clean verdict copies bytes to an Artifact and makes the revision downloadable; an infected, failed or unscanned verdict settles its status without publishing bytes. Queue's ending hook marks any still-pending revision failed if the job is cancelled or discarded. Scan notices (`core.document.scan`) go to the uploader and current document managers when a file is held and when its verdict settles, with a link to the document. A failed or unscanned verdict also tells the tenant's quarantine managers: live staff accounts holding `admin.media.quarantine.manage` (at most 500), the capability that governs Media's Malware scan page, where the held file can be reviewed, rescanned or purged. Someone already told as uploader or manager is told once. Their notice links to the Malware scan page, not to the document, because a quarantine manager may hold no grant on the document. A quarantined (infected) file is not repeated here: Media already sends its own `media.quarantined` notice to every quarantine manager, so no one is told twice. No scan notice names the file or the document: a notification is never erased (#659, #702). List, record, agent and CSV views show the status; file links, preview and download work only for clean internal revisions. A direct download rechecks this state. Copying a file document requires a clean latest revision. Merge preserves each moved revision's file/status and its queued job continues to target the revision ID. Deletion waits for pending scans to settle, then removes held ledger rows after Base checks every published Artifact; Media's draft cleanup owns remaining staged bytes.

While a revision's scan is pending, its Media draft is retained (`Media::retain_drafts`, in the transaction that attaches the file), so Media's cleanup of drafts older than a day keeps the bytes through a long scanner outage and the scan can still settle. Settling the scan, or its job ending, releases the draft (`Media::release_drafts`) to that cleanup; a document is neither deleted nor merged while a scan is pending. `store_file` holds no pooled connection while it waits up to 30 seconds for a quick verdict: it takes one only for each look. Proof: `apps/core/document/examples/scan-wait-proof.rs` (`document-scan-wait`).

### Upload progress and resume

The New document, New revision and Add document dialogs take the file through one resumable input (`UploadSpec::resumable`), so a large upload shows its progress and survives a dropped connection; the contract is `docs/live-pages.md` (Resumable uploads) and `apps/base/media/README.md` (Resumable uploads).

- **Progress:** the file row shows how much has arrived. **Add document** and **More details** wait for the file to finish arriving. In New document and New revision, **Upload file** opens the picker and the dialog keeps the file automatically when the upload finishes. If **Upload** is still available at 100%, press it to retry. Once the dialog shows **Uploaded**, press **Save document** or **Save revision**.
- **Resume:** the bytes wait on Media's staging disk (`media.upload.staging_disk`). While the New document dialog is open the list's address carries `new=1`, so the remount after a dropped connection opens it again and the file carries on from the bytes already there. After a reload, or in a dialog the remount does not reopen (New revision, Add document), choosing the same file again continues it, until `media.upload.staging_hours` passes.
- **Limit:** the input is declared with the tenant's effective limit (the smaller of `core.document.max_upload_bytes` and `artifacts.max_bytes`), read when the page opens, so a larger file is refused before its bytes arrive; the host lowers it further to Media's staging limit (`media.max_bytes`, never below 64 MiB, at most 512 MiB). `store_file` checks the limit again. Without a staging disk the input holds the bytes in memory, at most 64 MiB, and a drop starts again.
- **Scan:** a resumed file is stored like any other: `store_file` stages it through Media, and it stays held, unreadable, until the scan calls it clean.
- **Interrupted-upload proof:** On 16 November 2026, Chromium used the fixture server over local HTTPS with a 104,857,600-byte PDF in both mouse and touch modes. Stopping the server left 11,468,800 and 11,337,728 bytes staged respectively; each dialog showed 10%. After restart the first acknowledged chunks reached 11,534,336 and 11,403,264 bytes, and each display reached 100%. Each resulting document had one clean revision; its downloaded size and SHA-256 matched the selected file.
- **Proof:** `apps/core/document/examples/upload-resume-proof.rs` serves the real host with a fixture scanner that holds files pending until released, for a browser run of progress, resume and the hold. Before holding uploads it creates four clean files for `viewer@example.test`: no grant, view only, ended grant and allowed. It prints their record and download paths. No grant and ended grant hide metadata; view only keeps metadata visible. All three refuse bytes and write `core.document.download_refused`, found by the audit query below. The allowed file is the control for successful bytes and Artifact audit.

Internal revisions store the ledger file ID and either a clean Artifact ID or a held Media attachment ID; external revisions store one HTTPS link. The file ledger records reservations, stored files and attached files without recording content or storage paths. A revision protection preserves the Core Document row and revision number, but not bytes behind an external URL; remote content may change or disappear.

### Files never attached

A file stored but never attached is removed at once when the dialog lets go of it, and otherwise a day after it was stored.

- In New document, Add document and New revision, **Change file** clears the current file and shows the picker again. If the dialog has already stored the file, it discards that file before you pick a replacement. Closing the dialog also discards a stored file (`Documents::discard_files`).

- Every other case (a tab closed, a dropped connection, a refused copy, a discard that failed) waits for the job: storing a file queues a `core/document-file-discard` job, available 24 hours later, in the transaction that reserves its ledger row, so every stored file has its way out.
- The job runs as the system principal `document-file-cleaner`, which holds only `core.document.discard.settle`. A file attached by then is left alone.
- Otherwise the job moves the ledger row to `discarding`, which no write can attach ("is not a file you stored"), deletes its Artifact, then removes the row. Each step is audited as `System · document-file-cleaner`; a failed step retries with Queue's backoff.
- A job that ends without finishing (cancelled, or out of attempts) is told to its owner by Queue's ending hook, as `document-file-cleaner`: while the row still waits (`stored` or `discarding`) it queues the next discard an hour later, so no file is left in `discarding` without its job.
- A held upload's staged bytes stay Media's: its draft cleanup removes them.

## Tenant retention and due documents

Settings › Documents offers **Keep new document files for (days)** (`core.document.retention_days`, `0` by default) and **Count file retention from expiry date** (`core.document.retention_from_expiry`, `false` by default). With `0` days, each private file revision is kept without an expiry (`Artifacts::keep_in`) when a clean Artifact is attached or a pending revision is promoted: it stays readable until its document is deleted, whatever the installation's `artifacts.retention_days` (which bounds exports, and a file stored but never attached).

When a tenant chooses a positive retention period (1–36500 days), Bilibi applies it to each private file revision when the file is attached or a pending scan clears it.

- With **Count file retention from expiry date** off, retention starts when a clean file is attached or when a pending file clears its scan.
- With the setting on and an expiry date set, retention runs until midnight after the configured number of full calendar days following expiry. For example, with an expiry of 31 March and 30 days of retention, the lock ends on 1 May at 00:00. Bilibi uses the time zone of the filing company, then the tenant time zone, then UTC. With no expiry date, the period runs from the time the revision was attached, even if the scan finishes later. If the window has already passed, Bilibi keeps the file readable without a retention lock or temporary expiry.
- With expiry-based retention on, adding an expiry date or moving it later extends the lock on each clean revision when the new deadline is in the future and later than any existing lock. The same rule applies to clean revisions moved into a surviving document with an expiry date during a merge. Moving the expiry earlier, clearing it or lowering the retention period leaves any existing lock in place. External HTTPS links have no private file to retain.

A staff member without a desk at a writable filing company cannot attach a file that is awaiting a scan, edit an expiry date or merge documents when that would set or extend a retention lock.

An attachment, expiry edit that extends retention, or merge that would exceed the [Base retention limit](../../base/artifacts/README.md#records-grade-retention-and-legal-hold-a2) is refused. This check covers pending uploads too. When a scan clears, Bilibi uses the expiry date and settings in effect at that time. If the recalculated deadline exceeds the limit, Bilibi applies the longest lock Base accepts and publishes the file. The retention change is applied in the same transaction as the attachment, expiry edit, merge or scan settlement.

The Documents list's **Show › Retention due** view requires `core.document.manage` and an explicit manage grant on each document. It shows private documents when every revision is clean, every file's retention has passed, and no revision is pinned or under legal hold. For a file kept without a stored deadline, Bilibi checks the window under the current positive retention policy. The list, CSV and agent results show the latest deadline across the document's files. On the record page, managers see the lock and hold state for each published file. **No retention lock** means Base has no stored deadline for that file.

**Purge policy (manual review only).** Core Documents runs no scheduled retention purge. The [scheduled expiry sweep](#expiry-and-its-reminder) only updates document status. An authorized manager can review and confirm an audited delete from **Show › Retention due**. Bilibi runs the deletion job after confirmation. Delete and merge check protection again under lock because a file can become protected after the list was read. Approved [privacy erasure](#privacy-requests) follows its own rules.

Base checks [retention status in batches](../../base/artifacts/README.md#records-grade-retention-and-legal-hold-a2). Documents checks the manager's grants with one authorization query per batch. When the due view needs to calculate a missing expiry-based deadline, it resolves the time zone once per filing company. The `document-retention-due` walkthrough checks batching. The [`document-expiry-retention` walkthrough](examples/expiry-retention-walkthrough.rs) checks expiry-based deadlines, readability after the scheduler runs, and audit and removal after a manager confirms deletion.

## Privacy requests

Documents related to a person (a `person` link) are a `base/personal_data` store, `core/document.documents` (ADR 05, `src/privacy.rs`).

- **Merged contacts:** a document filed under any contact merged into the person is the person's: it is counted, exported and erased the same way, with its files ([Merged contacts](../../base/personal_data/README.md#merged-contacts-are-one-person)).
- **Locate and export:** locate counts every such document, one being deleted too. An access request exports each one not being deleted, with its revisions, and every clean file, read through `Artifacts::for_disclosure` (the owner's `disclosure_subject` vouches that the file belongs to a revision of a document related to the request's person).
- **AI chat:** colleagues' AI chat about a document related only to the person is counted, exported (`ai_chat_messages`) and erased with it (`AgentAccess::count_chat_about`, `export_chat_about`, `erase_chat_about`). Chat about a document also related to another record is left alone, and so is chat about a kept document. A legal hold on one of the messages, or on a conversation title that copies one, keeps the document until it is released, and the held message or title with it; the rest of the chat about it, and its held uploads, are still erased.
- **Erase, kept:** a document under a privacy hold (on the person, the document, one of its revisions or file ledger rows, or a held upload's Media file), or whose file Base still retains or holds, is kept with that reason. A document also related to another record is that record's too: only its link to the person is removed, and it is reported as shared. A document with any protected revision is kept as evidence before unlinking, anonymising, or removing bytes, whether the protection belongs to the person or another record. The certificate reports it as kept for evidence. The handler rechecks protection after the erasure transaction and before both byte removal and row finalization.
- **Erase, deleted:** every other document is anonymised in the erasing transaction, the Media files of its held uploads (pending, quarantined, failed or unscanned: bytes that never became an Artifact) become tombstones through `Media::erase_attachments`, and it is marked as erased (`erased_at`, with `deleting_at`). The document's name, link and custom fields, its revisions' names, file names, links, change logs and labels, and its ledger rows' file names read `[erased]`.
- **After the erasure:** the store's `after_erase` removes those Media files' bytes, then deletes each erased document's Artifacts under the erasure grant and its rows, and the certificate counts it deleted. The person link stays until then, because Media (`person_subject`) and Artifacts (`erasure_subject`) ask it whose the files are. A hold or retention placed after the erasure keeps the document, anonymised, shown again, and the certificate says kept with that reason. The delete job leaves an erased document to the erasure, including one whose delete was confirmed before.
- **Notifications:** the followers' notice of a new revision names neither the document nor the change log, because no erasure reaches a notification.
- **Audit:** `core.document.document`, `.revision` and `.file` declare their personal fields, so the erasure clears them from earlier audit evidence too.

## Retention-safe deletion

Deleting a document first checks exact revision protections and every revision's file. A protected revision makes `preview_delete` and `delete` refuse with `Protected` before anything changes. A retained or legally held file makes them refuse with `Retained` or `LegalHold` (the Artifacts rows are locked for the commit, so a hold placed meanwhile waits). The document stays readable with its complete revision history.

Otherwise `delete` marks the document as deleting while preserving the document, every revision, every file-ledger row, every link, every mark and every access grant, and in the same transaction queues a durable `core/document-delete` job, so a deleting document always has its job and a restart loses nothing.

- The job runs as the system principal `document-deleter`, which holds only `core.document.deletion.settle` and may delete only the attached files of a document already being deleted.
- `Artifacts::delete_batch` locks and checks the complete revision set again before it tombstones any file. After every Artifact accepts deletion, finalization clears `related_document_id`, `related_revision_id` and `relation` on each document that points to the deleted document and audits those changes. It then removes the revisions, ledger rows, links, marks, grants and customer shares.
- A failed attempt retries with Queue's backoff (30 attempts, about a day). A job that ends without finishing queues the next one an hour later while the document is still deleting.
- A hold or retention placed after the delete committed makes the batch refuse: the job then clears the deleting mark (an audited `core.document.document` change), so the document is readable again with its complete history.
- Repeating `delete` on a deleting document queues another job; a job finding the document gone or no longer deleting does nothing.

### Delete from the list

- Every row has a **Delete** icon, and a tick at the start of the row opens the selection bar's **Delete…**, both only for a reader with `core.document.manage`. A row shows its icon only for a document the reader holds an unended manage grant on. Ticks follow the list's selection: by id, across pages, or "every row the filters match" less those unticked, and they clear when the filters or sort change.
- A confirmation says how many documents go and that each leaves every record it relates to. Confirm runs `core.document.delete` once per document at the version it reads then, each its own reviewed write, so one refusal never undoes the others. At most 100 documents go at once, counting rows unticked since "select all" (the dialog refuses more, and says to narrow the filters or tick fewer; a filter matching over 300 rows cannot be listed in one read and is refused the same way). A database error on one document is that document's result in the report, and the rest still go.
- One row's Delete reports with a flash ("Document deleted.", or the refusal's reason). Several documents, or any refusal, open a **Delete result**: how many were deleted and, for each document kept, its name and why (retained, under legal hold, no manage grant, changed since, gone). The same refusals come back from `core.document.delete` to an agent.

## Audit trail

Every action that changes or reads a document leaves audited evidence, so there is no unrecorded way in. A change is a `base/audit` mutation written in the action's own transaction; a file read is an Artifacts action. Refused and failed actions write nothing to the document; a refused download or preview also leaves one audit action.

| Action | Evidence |
| --- | --- |
| Create, Add document, Copy | `core.document.document` created, `core.document.revision` created, the creator's `core.document.access`, a `core.document.link` per related record |
| Protect revision | `core.document.revision.protection` created for the exact revision and owner record |
| Update, in-place edit, expiry date, custom field | `core.document.document` updated (a reminder task is Core Activity's own change) |
| Expiry sweep (`core/document.expiry`) | `core.document.document` updated (`status`: `active` → `expired`), attributed to `System · scheduler` (or the tenant administrator for manual Run now) |
| New revision | `core.document.revision` created, `core.document.document` updated |
| Link, Unlink | `core.document.link` created or deleted |
| Share, Unshare, Access until | `core.document.access` created, updated or deleted |
| Share with a customer, Stop sharing | `core.document.customer_share` created, updated or deleted (ids and the end, never a name) |
| Email them a link | `core.document.email` created, then updated when it is sent, failed, suppressed or rate limited |
| Favourite, Follow | `core.document.mark` created or updated (the reader's own flags) |
| Merge | the survivor's revisions, links, access and marks created or updated, documents with changed relations updated, and every source's rows deleted |
| Delete, one or from the list | `core.document.document` updated (marked as deleting) with its queued job, then every row of the document deleted once the files are gone (`System · document-deleter`), or the mark cleared when a hold keeps a file |
| Upload, discard a stored file | `core.document.file` ledger changes |
| Download, Preview | an `artifacts.read` action on the file, `owner_id` `core.document`, with the actor |
| Export CSV | a `core.document.exported` action with the actor, the `filter` the list used, and how many `rows` of how many matches (`total`) the file holds |
| Refused download or preview | a `core.document.download_refused` action with the actor, `document_id`, `revision` and `reason`: `no_grant`, `grant_ended`, `no_download_permission`, `no_download_capability` or `no_file_access` |
| Portal download | an `artifacts.read` action as above, its actor the customer (`actor_role` `customer`) |
| Refused portal download | a `core.document.download_refused` action as the customer with `"portal": true` and `reason` `not_shared` (no share to them, another tenant's or no such document), `share_ended`, `document_expired`, `no_file`, `scan_pending`, `not_clean` or `no_portal_capability` |

Every row of a document's parts carries its `document_id`, so one query finds the whole trail. Run it on **Administration › System › Database Queries** with the tenant and document IDs; **Security › Audit log › Data Mutations** lists the same mutations tenant-wide (search `core.document`).

```sql
SELECT id, occurred_at, auditable_type, event, actor_type, actor_id
FROM base_audit_mutations
WHERE tenant_id = 1 AND auditable_type LIKE 'core.document.%'
  AND ((auditable_type = 'core.document.document' AND auditable_id = '42')
    OR new_values ->> 'document_id' = '42' OR old_values ->> 'document_id' = '42')
ORDER BY id;

SELECT id, occurred_at, event, actor_type, actor_id
FROM base_audit_actions
WHERE tenant_id = 1 AND event LIKE 'artifacts.%' AND payload ->> 'owner_id' = 'core.document'
  AND payload ->> 'artifact_id' IN (SELECT artifact_id FROM core_document_revisions WHERE tenant_id = 1 AND document_id = 42)
ORDER BY id;

SELECT id, occurred_at, actor_type, actor_id, payload ->> 'revision' AS revision, payload ->> 'reason' AS reason
FROM base_audit_actions
WHERE tenant_id = 1 AND event = 'core.document.download_refused' AND payload ->> 'document_id' = '42'
ORDER BY id;
```

One person's document trail, newest first, is a page of each table by actor (here user 7):

```sql
SELECT id, occurred_at, auditable_type, auditable_id, event
FROM base_audit_mutations
WHERE tenant_id = 1 AND actor_type = 'user' AND actor_id = 7 AND auditable_type LIKE 'core.document.%'
ORDER BY occurred_at DESC, id DESC
LIMIT 100;

SELECT id, occurred_at, event, payload
FROM base_audit_actions
WHERE tenant_id = 1 AND actor_type = 'user' AND actor_id = 7
  AND (event LIKE 'core.document.%' OR (event LIKE 'artifacts.%' AND payload ->> 'owner_id' = 'core.document'))
ORDER BY occurred_at DESC, id DESC
LIMIT 100;
```

The coverage check is `apps/core/document/examples/audit-coverage.rs`. On a disposable database that is migrated, holds the walkthrough fixture and is seeded (`bilibi-web migrate`, `bilibi-walkthrough-fixture`, then `bilibi-web seed-production`, which gives the fixture's tenants their pick-lists) it performs each action above through the facade, then fails unless the action wrote at least one audited row and the first query above finds every document row it wrote:

```sh
BILIBI_DOCUMENT_AUDIT=disposable BILIBI_DOCUMENT_AUDIT_ROOT=/an/empty/folder cargo run -p bilibi-document --example audit-coverage --locked
```

A new document action belongs in that example in the same change. It also fails if a delegated sharer can change their own grant, give download, manage or a later end than their own grant holds, or change or remove the creator's grant, in the preview or the commit.

## List and audit latency

`apps/core/document/examples/list-latency.rs` seeds a large library through the facade and times the list, its filters, Base Search suggestions and result pages across all mounted kinds, and the audit queries above.

- **Fixture.** 50,000 link documents filed by the administrator, each related to one walkthrough company. The viewer holds view and download on 40%, view without download on 10% and an ended grant on 10%, and favourites 1,000 of them. The contractor sees 1% and the manager and staff a third and a fifth. Every twentieth document has expired.
- **Run.** On a migrated database that holds the walkthrough fixture and is seeded (as for the coverage check). Seeding takes about ten minutes once; a rerun only measures. `BILIBI_DOCUMENT_LATENCY_DOCUMENTS` and `BILIBI_DOCUMENT_LATENCY_RUNS` (50) change the size and repetitions.

```sh
BILIBI_DOCUMENT_LATENCY=disposable cargo run -p bilibi-document --example list-latency --release --locked
```

- **Output.** One Markdown row per case and reader: rows on the page and in total, median, p95 and maximum in milliseconds, timed around `Documents::list` (authorization and both statements), `Search::suggest` / `Search::find` (the same facade as `base.search.records`), or the audit statement. Search cases fail if the query exceeds the search bounds.
- **Shape of the reads.** A record or mark filter is a top-level `EXISTS`, so the planner starts from the record's links or the reader's marks; the default order has an index (`core_documents_last_revision_idx`) so a page walks documents newest first and checks each grant. `duplicates` finds the documents with the same file, link or name through an index each and then checks the grant on those few. The total still counts every document the reader may see, and name search scans names. The per-document audit queries filter on JSON values and scan the audit tables; the per-actor queries use Base Audit's actor index.

## Public facade

`Documents` is the only public service. Its main calls are:

| Call | Result |
| --- | --- |
| `store_file`, `store_file_for_company` | A private file token and scan status ready for a revision; `*_for_company` targets an allowed named company for a system principal |
| `preview_create`, `create` | A checked draft, then a document with revision 1 |
| `preview_create_for_company`, `create_for_company` | Same as `create`, for a system principal filing under an allowed named company |
| `preview_update`, `update` | A checked field patch, then the updated document |
| `preview_revision`, `add_revision` | A checked revision, then the stored revision |
| `link`, `unlink` | Add or remove a record reference |
| `access`, `preview_share`, `share`, `preview_unshare`, `unshare` | Read and change explicit access |
| `protect_revision` | Preserve one exact revision for a related record; deletion or source merge then refuses |
| `preview_delete`, `delete` | Review (refusing a protected, retained or held revision) and start retention-safe deletion |
| `mark`, `preview_mark`, `marks` | The reader's own favourite and follow marks |
| `duplicates`, `duplicates_of_file` | Look-alikes the reader may see |
| `copy_file`, `preview_copy`, `copy` | A copy with its latest revision only |
| `preview_merge`, `merge`, `may_merge` | Fold duplicates into a survivor |
| `get`, `get_on`, `list`, `revisions`, `revisions_on`, `links`, `file`, `may_download`, `may_download_on` | Permission-checked reads and download capability check (`*_on` enforce the same checks on a caller's held connection or transaction without checking out a pooled connection, under ADR 38) |
| `customer_shares`, `preview_share_customer`, `share_customer`, `preview_unshare_customer`, `unshare_customer` | Read and change shares with portal customers |
| `shared_with_me`, `read_shared_file` | A portal customer's own read, with their `PortalScope` |

All writes use the caller's `MutationTransaction`, return audited changes and recheck authority inside the transaction. Inputs take a sealed `Scope` (a `PortalScope` for the customer's reads); callers never supply tenant, actor, Person or Company IDs for a read.

## Events

`core/document.linked`, version 1 (`bilibi_document::LINKED`), is recorded through `base/events` in the same `MutationTransaction` whenever a document is attached or linked to a record (`attach`, `create` with related records, `link`, and `merge` for links added to the survivor). Idempotent calls that create no new `core_document_links` row record no duplicate event.

| Payload | Meaning |
| --- | --- |
| `tenant_id` | Tenant id |
| `document_id` | Document id |
| `link_id` | Inserted `core_document_links` row id |
| `related` | `{kind, id}` of the linked record (such as `person`, `company`, or any registered record kind) |
| `person_id` | Person id when `related.kind` is `person`; absent for other kinds |
| `actor_id` | User id of the actor whose write inserted the link (`0` for a system principal) |
| `actor_principal` | System principal name when a system principal inserted the link; absent for a user |
| `reason` | `attached`, `created`, `linked`, or `merged` |
| `occurred_at` | When the link row was recorded (RFC 3339 UTC) |

Person erasure replaces `person_id` and `related.id` with `[erased]` after delivery; links to other kinds are not matched by person id. The subject is `core.document.document:<document_id>` and the idempotency key is `link:<link_id>`. The payload never carries document names, file names, URLs, or free text (privacy erasure rules, #659). Proof of durable delivery to a subscriber: `apps/core/document/examples/linked-event-walkthrough.rs` (`BILIBI_DOCUMENT_EVENTS=disposable BILIBI_DOCUMENT_EVENTS_ROOT=/an/empty/folder cargo run -p bilibi-document --example linked-event-walkthrough --locked`).

## Contributions

- Events: `core/document.linked` (version 1).
- Capabilities: `core.document.view`, `core.document.download`, `core.document.manage` and `core.document.merge`, all four held by Tenant Owner and Document steward. Staff holds the first three. Each document still needs a personal grant. Portal access uses `portal.document.view`, added to Core Portal's `portal_customer` role.
- Pick-lists: `core.document.category`, `core.document.sub_category`, `core.document.type`, and `core.document.status`; category, type and status each start with a default (`other`, `other`, `active`), the category starts with legal, sales, marketing, support, quotation, invoice, purchase order and contract, and `active` and `expired` on `core.document.status` are locked codes.
- Schedules: `core/document.expiry` (worker `core/document-expiry`, `Reach::EachTenant`).
- Settings: `core.document.max_upload_bytes`, `core.document.upload_link_minutes`, `core.document.allowed_types`, `core.document.expiry_reminder_days`, and the [retention settings](#tenant-retention-and-due-documents).
- Custom field record type `document`.
- Record kind: `core.document.document`; holder table `document_links`.
- Routes: `/documents`, `/documents/{id}`, revision downloads and previews, and `/documents/export.csv`. Downloads and previews open on `core.document.view`, so the facade decides and audits a refusal; it requires `core.document.download` itself.
- Portal routes: `/portal/documents` (`portal.document.view`) and `/portal/documents/{id}/file` (opens on `portal.account.view`; the facade requires `portal.document.view` and audits a refusal). Portal embed `document.portal-documents` (slot `portal.documents`, `EmbedContext::Portal`).
- Menu items: `Documents`, under Core, and `Documents` in the portal menu.
- Media subject: `core.document.upload`.
- Record panels (embeds), the one Documents panel of each record kind:

| Embed id | Slot | Context | Access |
| --- | --- | --- | --- |
| `company.documents` | `company.documents` | `Record { kind: "core/company" }` | `core.document.view` |
| `person.documents` | `person.documents` | `Record { kind: "core/person" }` | `core.document.view` |
| `document.record-documents` | `record.documents` | `Record { kind: "*" }` | `core.document.view` |

Core company and Core person discover their panel by kind and pass `company_id` or `person_id`. Web [places the shared panel](../../../docs/live-pages.md#server-declared-panels-and-background-updates) on registered Domain records with `kind` and `id` in the panel path. The panel shows at most 10 documents linked to the record, newest first (name, category, revision, publish date), and **View all** opens `/documents?related=<kind>:<id>`. **Add document** (with `core.document.manage`) opens the one-step form related to the record without leaving the page, and its **More details** button opens the full New document form there too; the panel writes nothing else. The panel reads through `Documents::list`: a document with no explicit grant for the reader is absent, with no hidden count.

Run `core.document.list`, `.get`, `.access`, `.duplicates`, `.create`, `.update`, `.add_revision`, `.link`, `.unlink`, `.share` (with `until` and `email`), `.unshare`, `.customer_shares`, `.customer_share`, `.customer_unshare`, `.mark`, `.copy`, `.merge`, `.delete` and `.upload_link` through the agent API. Customers have no agents (ADR 16): their read is the portal only. Pages call the same reviewed write operations. Uploading bytes is the declared page-write exception because operation input is bounded. `core.document.copy` duplicates a clean latest file itself, with the same permission, company and scan checks as the page, so an agent does not name a file the page stored.

## Database records

A sync ID is exact-match unique within the tenant when set. The Documents search matches it exactly as well as matching name text. A revision may replace only an earlier revision of its own document. You can see a document's own revisions on its record page and in `core.document.get`.

The CSV export (`/documents/export.csv`) writes metadata only — never file contents — for every document that matches the list's search, filters and explicit user grants, by name, up to 5,000 rows. Column headers use the list's readable labels (honouring tenant field renames from `base/labels`): `ID`, `Name`, `Published`, `Source`, `Link`, `Category`, `Sub-category`, `Type`, `Status`, `Integration sync ID`, `Related document ID`, `Related revision ID`, `Relation`, `Revision`, `Latest scan status`, `Last revision`, `Retention ended`, `Filing company`, `Created`. Pick-list fields (`Category`, `Sub-category`, `Type`, `Status`) export their labels in the reader's language (retired labels included), `Source` exports `File` or `Link`, `Relation` exports `Supersedes` or `Replaces`, `Latest scan status` exports readable status text, `Filing company` exports the company's name (batch-loaded within the tenant), and dates and timestamps use the shared `base/datetime` display format in the reader's active time zone (`Company`, `Local` via `BrowserTimeZone`, or `UTC`). Every cell is formula-escaped so spreadsheets cannot execute leading `=`, `+`, `-`, `@`, tab or carriage return characters. When no document matches, the file holds the header line alone (0 data rows). When more than 5,000 match, the file is saved as `documents-not-complete.csv` and its last line says how many were written and how many match, so a partial file is never mistaken for the whole list. Narrow the filters and export again for the rest. `examples/export-rows-proof.rs` checks this with more documents than one list page holds.

The module owns `core_documents`, `core_document_revisions`, `core_document_revision_protections`, `core_document_links`, `core_document_access`, `core_document_customer_shares`, `core_document_marks`, `core_document_files` and `core_document_emails`; documents also hold `expires_on`, the reminder task id and `custom_fields`, and a grant its `expires_at`. Every query binds `tenant_id`. Applied migrations are immutable.

### Document relations

A document can supersede or replace another document and optionally point to a specific revision of that document in the same tenant. Creating the relation, changing the related document, or changing or clearing the revision while keeping the related document requires view access to that document. Changing the related document without giving a new revision clears the old revision. On a saved document, clearing **Related document** or **Relation** clears the whole link.

In **New document**, enter the related document ID and choose a relation. Use **Related revision** if the link should point to a particular revision. On the record page, edit **Related revision** in place or use **Open** to view the related document. Both pickers and the **Open** link require view access to the related document. The pickers show revision numbers and any labels. The record page shows **Unavailable** in a read-only field if a revision is set and the related document is hidden from you.

The metadata CSV includes the related document ID (`Related document ID`), the related revision ID (`Related revision ID`) and the relation label (`Relation`: `Supersedes` or `Replaces`). The machine-readable revision ID and relation codes remain unchanged in the `documents` Grid and the records returned by `core.document.create`, `.update`, `.get` and `.list`.

The [revision foreign key](migrations/017-related-revision.sql) is checked at commit so a [merge](#library-actions) can move a revision and repoint incoming links in one transaction. The [audit coverage example](examples/audit-coverage.rs) checks that merge and deletion audit the relation changes on referring documents.
