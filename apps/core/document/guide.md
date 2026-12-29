# Documents

Use Documents to keep one business document with every revision and link it to the work it supports.

## Find a document

Use `core.document.list` to search by name or exact integration sync ID or filter by category, type, status or related record. The results include only documents explicitly shared with you. A record link never gives you document access.

Use `core.document.get` for one document, its revisions and its related records. Use `core.document.read_file` to read a clean revision's file inline (UTF-8 text or base64, up to 4 MiB); omit `revision` for the latest revision. It needs `core.document.download` and download permission on the document. A revision's `download_path` is for browser downloads only (larger files or a person downloading in Bilibi). A held internal revision has `scan_status` pending, quarantined, failed or unscanned and no download path; its file cannot be previewed, downloaded or read. The uploader and current managers receive notices when a scan holds or settles a file.

## Create and revise

Use `core.document.create` for an internal file, or for an external HTTPS link. How to send a file depends on how you are connected. Either way the Documents page's type, size, malware-scan and permission rules apply.

- **On `/api/v1` (including `bilibi-axi`):** give `core.document.create` or `core.document.add_revision` the bytes as base64 `content` (at most 8 MiB decoded) with `file_name`, through plan and commit.
- **On MCP:** send `content` the same way, in both plan and commit. For a larger file (at most `max_bytes`), and only if you hold the connection's bearer token, POST it to `/mcp/uploads?file_name=<name with extension>` on the same origin with `Content-Type: application/octet-stream`, then pass the answered `artifact_id`. `/mcp/uploads` is MCP-only. If your client cannot send raw HTTP, commit `core.document.upload_link` for a short-lived, single-use `/mcp/uploads?ticket=<token>` URL and post the file there once; it needs no bearer token, and stops working when the AI connection that issued it is revoked, loses its permission, expires or switches tenant or company.

Add later versions with `core.document.add_revision` and explain the change in `change_log`.

Use `core.document.update` for the document's name, publication date, category, subcategory, type, status, integration sync ID or document relation. The sync ID is unique within the tenant. `core.document.add_revision` accepts an optional label and an earlier revision ID from the same document in `replaces_revision_id`. The revision IDs are returned by `core.document.get`. Link and unlink work records with `core.document.link` and `core.document.unlink`.

To point to a specific revision on another document, call `core.document.get` on that document and use the `id` from the matching entry in `revisions` as `related_revision_id`. Describe `core.document.create` or `core.document.update` for the relation inputs and clearing rules.

## Favourites, duplicates, copy and merge

Use `core.document.mark` to favourite or follow a document: marks are yours alone, `core.document.list` takes `mark` (`favourites` or `following`), and followers are notified of new revisions. Use `core.document.duplicates` to find documents you may see with the same file, link or name. Use `core.document.copy` for a new document with only the latest revision: a link copies directly; a file copies when its latest revision is clean, and the operation stores that duplicate. Do not send a file. Use `core.document.merge` to fold duplicates into a survivor with each document's stored `version`: it needs merge, manage and share permission on every document, moves each duplicate's revisions after the survivor's latest, combines links, marks and access, and removes the duplicates. Wait for pending file scans on the survivor and every duplicate to settle before previewing or committing a merge.

## Share safely

Use `core.document.access` to read the current explicit grants: each gives `expires_at` and `last_day`, the last day it works where the filing company is (both null when it does not end). Use `core.document.share` to give an active account view access, with optional download, manage or share permission, `until` (the last day it works, a day where the filing company is) and `email` (queue an email with a link that opens the document only for their account; it is audited and limited, and the result says `rate_limited` when a limit stopped it). Use `core.document.unshare` with the grant ID to remove access; you cannot remove your own grant.

## Share with a portal customer

Use `core.document.customer_share` to let a customer see a document that keeps a file on the portal and download its latest file once it is scanned clean. The `recipient` is a `person` record (one customer) or a `company` record (every business customer who signs in for that company), found with `base.records.search`; `until` is the last day it works, a day where the filing company is. Sharing again with the same customer replaces the end. It needs the same share permission as `core.document.share`. Use `core.document.customer_shares` to read who sees it, with the same `expires_at` and `last_day`, and `core.document.customer_unshare` with the share ID to stop: the document leaves the customer's portal at once. Customers never see links, grants, revisions or the filing company.

## Expiry and custom fields

Set `expires_on` in `core.document.create` or `core.document.update`. An empty string clears the date and reminder. Filter the list by `expiry` (`expired`, `soon`, or `needs_reminder`).

Check `expiry_reminder` in the saved result, `core.document.get`, or `core.document.list`. A date alone does not guarantee a task. For `open` or `closed`, check `assignee_user_id`, `due_at`, and `alerts_can_run` (a task can have a due time while alerts are off). Use `activity_id` with `core.activity.get` for details. A task is not proof of notification. If the status is `private` or `unavailable`, another person owns the task. If it is `missing` or `stale`, use `core.document.reminder.set` with the document's `version` (and optional `assignee_user_id` to assign cover to an active colleague who already has access to the document). Share the document first with `core.document.share` if that colleague does not yet have access.

Tenant-defined custom fields travel as `custom` pairs on create and in `patch`: `{key, value}` with text (null clears), or `{key, values}` with the codes of a several-choices field (an empty list clears). A record field's value is the record's ID, found with `base.records.search`. `core.document.get` returns them with labels, types and, for a record field, its `target` kind; it never names the record, so use `base.records.resolve`.

## Delete

Use `core.document.delete` with the document's current version. Documents checks every revision together. Retention or legal hold refuses the deletion, in the preview too, and keeps the document readable with its complete revision history; the refusal says which. To delete several, call it once per document and report which were removed and which were refused.
