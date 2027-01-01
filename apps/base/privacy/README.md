# Personal data (privacy)

**Use it for:** data-subject requests, legal holds, retention sweeps and masked-field reveals.

**Not for:** a deletion or retention job of your own (declare your stores in `base/personal_data`).

**Data-subject requests, legal holds, retention sweeps and masked-field reveals, above the `base/personal_data` contract.** The decision is [ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md); the work is tracked in [issue 132](https://github.com/BelimbingProject/bilibi/issues/132).
Stores, record kinds, grants and the hold guard are contracts in [`base/personal_data`](../personal_data/README.md). This module runs them.

## What exists now

| Part | Status |
| --- | --- |
| Registry contract (`base/personal_data`), Grid personal field marks, boot check | Built |
| Legal holds, guarded against running erasures, sweeps and owed cleanup | Built |
| Access and erasure requests, confirmed identifier-only candidates, export ZIP, A4 certificate | Built |
| Audit erasure with legal minimum and deferral, hash chain and "Verify audit log" | Built (`base/audit`, `base/audit_views`) |
| Media and Artifacts erasure and disclosure under a sealed grant | Built |
| Platform stores: Person, User, Affiliation, Address, Events, Integration, Audit | Built |
| Due notices | Built |
| Customer self-service requests through `PortalScope` | Built |
| Record classes, company periods and legal minimums, sweeps with one summary per run | Built |
| Partial masking and audited reveal, export reveal | Built |

## Boot check

**A Grid table that marks a field personal needs a store from the same module, or boot fails naming the table, field and module.** Marks are opt-in.

## Legal holds

**A hold on a person or one record stops erasure and sweeps for what it names.** Artifact holds stay authoritative for documents.

| Call | Needs | Does |
| --- | --- | --- |
| `place_hold(client, scope, target, reason)` | `privacy.hold.manage` | `HoldTarget::Person` or `HoldTarget::Record { kind, id }`. A contact (`person`) record must exist and be visible to the actor, checked after the capability (`NotFound` otherwise; the agent operation names `record_id`); a merged contact is held as its survivor. A hold on a person, or on any of their contact records, keeps the whole person: every contact merged into them, before or after the hold, and what belongs to any of them. A record of any other kind is stored as given, since its Records read rule hides closed or soft-deleted records that the store keeps and retention sweeps. A second active hold on the same target is `Conflict`, also when two arrive at once |
| `release_hold(client, scope, id, reason)` | `privacy.hold.manage` | Once. Another tenant's hold is `NotFound` |
| `holds(client, scope, search, offset, limit)` | `privacy.hold.view` | One page, active first, and the total; `search` matches a hold, person or record ID, a record kind or part of the reason |
| `hold_history(client, scope, id)` | `privacy.hold.view` | Placed and released events |

- A record is named by a kind some module declared (`RECORD_KINDS`); another kind is `Invalid`.
- **Page:** Place a legal hold chooses one record with a picker over the kinds that are both Base Records kinds and declared by a mounted store (on the Platform: contact, user, company and address), found by name; a record of another kind is held through `base.privacy.hold.place`. The list and the Release hold dialog name a held record as the picker did, with its kind's noun ("John Smith (contact)"), and a person as "Mary Lee (everything)"; a record the reader cannot see reads "Contact not available to you". The list search also finds the names it shows and their kind's noun, asked about the 100 most recently held people and records of each kind with the reader's permissions. Empty reasons in Verify identity, Refuse request and Release hold are named under the box by the page, not by the browser.
- A reason is 1–255 characters, no control characters: a case reference.
- **Guard:** erasures and sweeps hold the tenant's hold guard (a shared advisory lock on the working connection) from before their transaction until after it commits; placement takes it exclusively. A hold placed meanwhile waits up to 5 seconds, then is refused with "try again"; the next erasure sees it.
- Erasure and sweep reads ask only about the records in hand (`Holds::records`, `persons`), never every hold in the tenant.
- **A hold on the person also keeps what their requests recorded and their earlier exports.** Completing their erasure under that hold leaves every request's identifiers, verification and refusal reason, and their exports, in place, and owes the cleanup; the daily run forgets them after the hold is released.
- The database refuses a second target, re-release, edits, deletes and truncates (`migrations/001-holds.sql`).

## Requests

**Merged contacts are one person.** A request reaches the surviving contact and all contacts merged into it (`src/people.rs`, from Base Records), and hands that one set to every store, grant and hold ([`People`](../personal_data/README.md#merged-contacts-are-one-person)). Locate, export, erase and holds therefore cover the same records, whichever contact the request was filed under. An account linked to any of them is exported and erased with the person; the request page, the approval and the agent's preview name the linked accounts and the merged contacts. A person hold, or a record hold on any contact, holds the whole person.

**The set is saved on the request** when an erasure is sent for approval, or an access request is approved. The approval, the run, Run again and owed cleanup use exactly that set, so a later merge widens none of them; a rejection or recall forgets it, and sending again takes the set as it is then. Requests sent for approval or approved before the upgrade that added the saved set act only on the named person, so to erase someone with merged contacts whose erasure was approved then, record a new request.

**One Workflow flow: `received → verified → approved → running → completed`, or `refused`; a running request whose job gives up becomes `failed` and runs again from there.**

| Step | Needs | Rule |
| --- | --- | --- |
| Receive | `privacy.request.receive` | Kind, Person, identifiers, filing company. Due after `privacy.request.due_days` |
| Locate | `privacy.request.view` | Counts per store and kind; records found only by an email or phone (phones by their digits) are listed as candidates, the first 200 per store. Each statement stops after 20 seconds. The request page locates once when it opens, then only on Find again or after a write from the page |
| Verify | `privacy.request.receive` | How the identity was checked, and which candidates are the person's. Show more keeps the note and previous selections. The page names stores with partial results. Only current candidates can be confirmed, and only at verification |
| Approve (access, portability) | `privacy.request.approve` | A person or their AI bot (ADR 01), never a system principal or a queued job, who can file under the request's company: their current workplace, or another company through tenant-wide management, and in both cases a desk there (or All desks), because the jobs run as them and the export or certificate is filed there. If an erasure has since cleared the request details, approval is refused; refuse the request instead. Without the desk they are told which company needs one. An archived company takes no new desk, so approving there asks for none; the request waits until the company is active again. The person who started it may then also need a desk there. Checked before any store runs; approved, store rows and running commit together |
| Send an erasure for approval | `privacy.request.receive` | A verified erasure becomes a round of Workflow's shared approval case `privacy.erasure` (ADR 15). The case's rules must be published for the company first (Approval rules, or `bilibi_privacy::erasure_rules()` from an installation step) |
| Decide an erasure | `privacy.request.approve`, Step-up `base.privacy.erasure.approve` (`.always()`: a fresh 2FA check on every decision, on every deployment, either a code typed for it or one unused check from the last five minutes; no tenant, floor or development setting relaxes it) | **Approve:** a person, on the approval page, who types "permanently delete" and the data subject's name; letter case and spacing do not matter. An AI connection cannot type it or approve, at any permission level: it gets the link to the page. **Reject:** a person there, or their agent with `base.privacy.erasure.decide`; no phrase. Never a system principal or job, and never impersonating. The final approval needs a desk in the request's company, as above; an earlier step in longer rules does not. Without one the page says so in place of Approve, before a phrase or code is asked, and they can still reject. Excluded: every account linked to any contact record of the data subject, whoever received or verified the request, and an operator who impersonated them. The approval shows the person, each linked account by name and account number, and beside Approve that approving cannot be undone. The approval page also shows how their identity was checked; agent reads and decision previews do not carry that note. The final approval starts the run in the same transaction; a rejection (with its reason) or a recall returns the request to its receiver with a new version, to send again or refuse |
| Refuse | `privacy.request.receive` | From `received` or `verified`, with a reason, once no approval round is open. The reason stays on the request row, never in Workflow history |
| Fail | `privacy.request.fail`, held only by the `privacy-monitor` principal | `running → failed`, recorded through Queue's ending hook when a store or finish job is cancelled (its approver can no longer run it) or discarded (out of attempts). A job's ending counts only while it is the job the store (or the finish step) currently waits on, so a stale ending from an earlier run changes nothing. The code (`cancelled_actor_refused`, `discarded_store_failed`, …) is on the request and the store; the flow's guard refuses anyone else, whatever an administrator grants |
| Run again | `privacy.request.approve` | `failed → running` (`Privacy::run_again`, page Run again, agent `base.privacy.request.run_again`): a person or their agent, never a principal or job, who can file under the request's company, with a desk there (none asked while it is archived; once it is active again, the person who started the run may also need one). Asks again every store that has not answered (or finished), and every store mounted since the request ran, or finishes; the jobs run as them. An erasure's approval stands |

- **The owner enforces the flow, whoever drives the Workflow engine:** an erasure becomes `approved` only while its approval case applies the final decision (a crate-private task-local, never a transition input); `running` needs a store row for every mounted store; `completed` needs every store row of the request answered and finished, and the export or certificate filed. A row whose store's module is no longer mounted is answered `unmounted` (nothing read or erased; the export and certificate name it), so a deploy that adds or removes a store never strands a request. Workflow comments on a request are refused (history is permanent; personal text must stay erasable).

- One Queue job per store (`base/privacy-request-store`), as the approver, retried 25 times. A failing store keeps the request `running` and late; once its job ends without finishing, the request is `failed` (late) until someone runs it again. A failed access request drops its staged copy of the person's data; Run again reads every store again.
- `locate(scope, id)` owns one connection. Candidate matching uses its transaction, or verification's existing transaction, with a local statement timeout restored at a read savepoint. It takes no additional pooled connection.
- Before a store acts it counts the records it matched only by an email or phone given that were not confirmed (they are left alone): the store's answer, `export.json` and the certificate show that count.
- Each store gets a sealed grant for this request: `Disclosure` to export, `Erasure` to erase.
- Erasure: the store's `erase` runs in its own transaction under the hold guard; every record it returns has its kind's declared audit fields cleared (`bilibi_audit::erase_record`). Evidence names no company, so every row keeps the strictest `privacy.audit.legal_minimum_days` any company of the tenant set, whatever company filed the request. Evidence kept is listed with its end date. `after_erase` saves each step as it goes, so a retry still counts earlier steps.
- Stores decide by current values: a person or account changed after an earlier erasure is erased again.
- **Erasure and access take turns per person** (a per-person advisory lock): an access store does not read while an erasure of the person runs (it retries), and an export is published only if every store's staged read is from the person's current erasure generation (how many times their erasures started running, a run again included, plus each store erasure of their owed cleanups, counted in that erasure's transaction); otherwise the artifact is discarded and every store reads again. A `failed` erasure is not running, so it holds back no export.
- **Owed cleanup:** an erasure that completes while records were kept for a legal hold or a retention date, or a store deferred, writes a `base_privacy_resumptions` row. The daily retention run erases the person again under that request's grant (whatever the class settings), in the stores that kept or deferred only, keeping what is still held or retained, until nothing is kept for those reasons; then the row is done. It is not retried before `not_before`, the earliest date a kept record or deferral ends; a hold has no end, so while one keeps a record the cleanup is retried at every run. A completed request authorises erasure only while its cleanup is owed.
- Erasing an account deletes its sign-in, reset, external identity and credential rows, each recorded as its own change (keys only, never a token or external subject).
- Finish (`base/privacy-request-finish`): serializes request checks and completion per request with a finish guard, releasing it while building an access export so the pooled connection is not held across storage work. A failure is recorded on the request (`finish_attempts`, `finish_error`) and shown on its page. The page names the finish job's user when Queue still has it, links to their user page for a desk manager who can open it, and otherwise asks an administrator; it distinguishes automatic retry from Run again. While work waits or has stopped it shows each recorded store outcome, the identity and recorded reason for each kept record, and what is not known. It names personal details still recorded on this request and explains that finishing clears request details and earlier exports unless a person hold keeps them for the daily cleanup after release. An export whose filing rolls back is discarded off-guard, and any earlier unfiled export is deleted once a finish attempt completes and files its export; a certificate an earlier attempt rendered is filed instead of rendering another.
- On erasure completion every request about the person forgets its personal text (identifiers, identity note, refusal reason), staged exports are dropped and every export of the person's requests deleted, filed or not (found by each request's Artifacts subject), whichever company it was filed under (request documents answer `erasure_subject` for their request's person).
- Lists page, count and search in SQL. The request list search matches the person's name (asked of the principal directory about the 10,000 most recent requesters), a request or person ID, a kind or a status. Agents: `base.privacy.request.*` and `base.privacy.erasure.submit`; the erasure decision is the case's contract `base.privacy.erasure.decide`.

## Portal self-service requests

**A signed-in portal customer with `privacy.request.portal.manage` (held by `portal_customer`, never by a staff role) may read the status of and submit their own data-subject requests through `PortalScope`.**

| Call | Needs | Does |
| --- | --- | --- |
| `portal_requests(client, portal, limit)` | `privacy.request.portal.manage` | Lists the customer's own open requests first, then requests closed in the last 90 days, whichever of their merged contacts each was filed on. Each group is newest first (`PortalRequestSummary`, `limit` 1–100). Omits staff actors, notes, refusal reasons, store progress, and internal errors |
| `portal_submit(client, portal, kind)` / `portal_submit_in(tx, portal, kind)` | `privacy.request.portal.manage` | Re-seals `PortalScope`, requires a customer `MutationTransaction` (`actor_role = customer`), derives `person` solely from `PortalScope::person()`, and files under the tenant's primary company |

- **Duplicate and rate limits:** serialized per `(tenant, surviving contact)` with an advisory transaction lock. Refuses (`Error::Refused`) a second open request of the same `RequestKind` on any of the person's [merged contacts](#requests), and refuses once the person has submitted `privacy.portal.max_requests_per_day` (default 3, tenant/global setting, 1–50) self-service requests in the last 24 hours, counting all of those contacts together.
- **Workflow and approval unchanged:** portal submissions start in `received` (`source = 'portal'`) and follow the normal `received → verified → approved → running → completed` flow with staff verification and independent erasure approval, typed by a person with 2FA. Due-date notices go to [staff handlers only](#due-notices), never to the customer.

## Documents

| Document | Kept | Read |
| --- | --- | --- |
| Export: one ZIP, `export.json` with every store's records, how many email or phone matches it left unconfirmed (`unconfirmed_matches`) and the stores no longer installed (`stores_not_installed`), plus each listed file, read through its store; a file its store withholds (not past its malware check, or its bytes gone) is listed with `withheld` and its reason instead of a `path`. The ZIP is built on disk and stored from that file | `privacy.export_days`, then removed by the export purge schedule | `GET /privacy/requests/{id}/document`, through `Artifacts::read` |
| Certificate: A4 PDF (`render_inline`): each store the request ran in, action and counts, matches left unconfirmed, every record kept with reason and end date, the holds that kept them, receiver, verifier and approver; never the identity note | Retained for `privacy.certificate_years` | Same route |

- An export larger than `artifacts.max_bytes` fails as `export_too_large`, never shorter.
- A reader who sees any field restricted needs `privacy.field.reveal` and a reason (`?reason=`) to download an export; it is recorded as `privacy.export.revealed`.
- Export purge: definition `base/privacy.export-purge` (03:30 UTC), runs in every company an access request was filed under.

## Due notices

**A daily task tells a request's handlers its due date is near, once.**

- Definition `base/privacy.due-notices` (07:00 UTC), runs as installed, as the `scheduler` principal.
- Each tenant, as the `scheduler` principal: open requests due within `privacy.request.notice_days`, in due order, page after page, so ones nobody can be told about never hold back the rest.
- Rechecked under the request's row lock: a request closed meanwhile is not notified.
- Recipients: receiver, verifier, approver still active (`NotificationBoundary::eligible`), never a scope built for them.
- A portal request (`source = 'portal'`) never notifies its customer receiver: its verifier and approver who are live staff are told, and while it is unclaimed the live staff holding `privacy.request.receive` are (paged, up to `MAX_RECIPIENTS`). With nobody to tell, the scan changes nothing and the request is tried again on the next run.
- The due time is shown in the request's company zone, named, and in UTC.

## Retention

**Modules contribute record classes; each company turns a class on and sets its period and legal minimum in System Settings; one daily sweep acts.** Nothing is swept by default; no upper limit; no country rules.

```rust,ignore
bilibi_privacy::record_class! {
    module: "core/user", key: "core/user.notifications", label: "Notifications",
    clock_start: "when the notification was sent", action: Purge,
    business_value: false, floor_days: None, sweeper: &NOTIFICATIONS,
}
```

- The macro contributes the class and its company settings: `privacy.retention.<key>.enabled` (off), `.period_days` (empty), `.legal_minimum_days` (empty), and a constraint refusing a period below the legal minimum or the class floor.
- `Purge` is refused at boot for a class with business value.
- `Sweeper::sweep(tx, scope, grant, companies, cutoff, holds, after, limit)` examines the records `companies` covers above `after` in ID order, skips held ones (counted as kept once), and returns `next` until done. A sweeper filters with `Companies::predicate(column, n)` and `Companies::parameters()`.
- `Sweeper::after_sweep(client, scope, grant)` (optional, default nothing) runs after each batch commits and its hold guard is released, with the same grant, for work that cannot share the sweep's transaction: removing the bytes of files the batch erased (`Media::remove_swept_bytes`, below). It runs after every batch, so what an earlier run left is retried by the next; an error holds back neither the next batch nor the summary, then fails the run, which retries.
- Each company's records follow that company's settings, swept in a run of their own. The primary company's run also covers records of no company, or of a company that no longer exists.
- The settings exist at company scope only and are off by default, so a run reads, per class, only the companies that turned it on (`Settings::company_values`), never every company of the tenant.
- Definition `base/privacy.retention-sweep` (02:00 UTC), as the `scheduler` principal per tenant. Each company's class run writes one `base_privacy_sweeps` summary: company, period, cutoff, acted, kept, batches. The same run resumes owed erasure cleanup, then erases audit evidence whose legal minimum has passed (class `base/privacy.audit_evidence`), skipping deferrals whose record or person is held (counted as kept). Each part runs even if another failed; the run then retries. A failing batch still closes its summary with the counts so far, and a failing read of one class's settings skips only that class.
- `/privacy/retention` reads one company's settings and that company's last sweeps, and links to System Settings.
- **Audit actions** (`base/privacy.audit_actions`, `src/audit_actions.rs`) is this module's own class: the action ledger's retention. Action rows name no company, so only the primary company's settings apply. Past the period an action row loses its address, URL, browser and payload values and keeps who, when and the event; a retained action is kept; holds do not apply, since an action row is neither a person nor a record (`apps/base/audit/README.md`, Action retention).

## Masking and reveal

**A field restricted in mask mode shows a partial value; revealing the full value needs `privacy.field.reveal`, a reason, and is recorded.**

- Mode per restricted field on `/authz/field-restrictions`; only Grid-marked personal fields can be masked.
- Reveal: `Privacy::reveal_field`, the contact page's Reveal (through the page contract `base.privacy.field.reveal`), or the agent operation. Capability, reason and Step-up `base.privacy.field.reveal` (off until the tenant turns it on) come first; Grid reads only with the sealed `Reveal` grant; the value is read next, then `privacy.field.revealed` is recorded without the value, in a transaction that rechecks the capability and commits before the value is returned; a recheck that refuses commits its denial to the decision log and returns nothing. An export download is checked before its bytes are read and recorded (`privacy.export.revealed`) the same way after. `reveal_field_in` reads on the caller’s transaction and commits disclosure evidence separately, so it survives an outer rollback; it refuses immediately if the separate connection is unavailable.
- A revealed value stays only in that page view, only while the reader may still reveal and the record is unchanged. Embedded contact panels show no Reveal.

## Failure handling

**Security, authorisation, tenant, hold and integrity failures fail closed: nothing is written and nothing is reported as done.** Every job step is idempotent, so a retry repeats no effect.

| Case | Outcome | Recovery |
| --- | --- | --- |
| Missing capability, wrong tenant, unknown key, failed Step-up, or an excluded person deciding an erasure | Refused before any write | Manual: the right person acts |
| An erasure approved without the phrase or with a different one | Refused before the 2FA check, so no code is spent; the dialog keeps the reason and shows the phrase | Manual: type the phrase shown |
| An AI connection approves an erasure, by plan, commit or review card | Refused with the link to its approval page | Manual: the person approves there |
| An erasure sent before its approval rules are published | Refused; nothing is sent | Manual: publish the rules on Approval rules, then send again |
| A store fails (database error, failing owner) | Its transaction rolls back; the request stays `running` and late, `last_error` shows a code | Retry: the job retries 25 times; then the request is `failed`: fix the store, then Run again |
| A store's module is mounted or removed while a request runs or has failed | A removed store's row is answered `unmounted`; Run again adds a row for a store mounted since | Retry: automatic, or Run again |
| A hold is placed while an erasure or sweep holds the guard for more than 5 seconds | Refused with "try again"; nothing written | Manual: place it again |
| The approver loses the right to run it before a job runs (role, deny, deactivation) | Queue cancels the job; the request is `failed` (`cancelled_actor_refused`) | Manual: a person who may approve runs it again |
| Whoever approved or ran the request loses their desk in its company before it finishes, while working from another desk | Stores answer; filing the document is refused (`finish_error` `forbidden`), and the request page names the company and the missing desk as the likely cause. Losing the desk they approved from cancels the job instead, as above | Retry 25 times, about 14 hours: check their desk; once it is given back the next try can finish it. Then `failed`: someone with a desk there runs it again |
| Erasure of the person running while an access store reads | `Conflict`, nothing staged | Retry, automatically, after the erasure |
| Export staged before an erasure, or a staged store missing | Built artifact discarded, staged rows dropped, every store reads again | Retry, automatically |
| Finish fails (artifact, PDF, size, a file no longer found) | Request stays `running` and late; `finish_attempts`, `finish_error` on its page. A certificate the PDF engine cannot print names why, with what to change in Settings: `pdf_engine_unavailable` (no Chromium at PDF Chromium executable) or `pdf_render_timed_out` (#715). Only a request that no longer exists cancels its jobs | Retry 25 times, then `failed`: fix the cause, then Run again |
| Workflow engine moves a request without the owner's work | `running` or `completed` refused | None needed |
| Legal hold on a record or person | Record kept and listed with its hold; owed cleanup persisted | Retry: the daily run after release |
| Document kept for its retention date | Kept and listed with its date; owed cleanup persisted, due at that date | Retry: the first daily run after the date erases it; until then the cleanup is not run |
| Evidence inside the strictest company's legal minimum | Kept with a deferral naming the person | Retry: the daily run once due, unless held |
| Audit erasure with an undeclared kind or field, another person, a record the transaction did not change, or a cause that is not running, owing cleanup or an open sweep in the tenant | Refused by the database | Stop: a code or data defect, fix it |
| A declaration or cause checker changed outside a migration | Refused at commit (a guard against mistakes; code running as the application's database role can also write the ledger) | Stop: ship a migration |
| A reveal's value cannot be read, or its record cannot commit | Nothing returned: the reveal is recorded only after the value or export is read, and returned only once that record commits | Manual: retry the reveal |
| Code and `base_personal_data_kinds` disagree on a kind | `Internal`, the erasure step rolls back | Stop: ship the migration that matches the code |
| A refused setting in a save | The whole save rolls back (the transaction is poisoned) | Manual: correct the values |
| A committed evidence row without a chain link, or a removed or changed row | Verify audit log reports `unsealed`, `missing`, `changed` or `tail` | Manual: investigate; evidence is never repaired in place |
| One tenant's or one owed cleanup's failure | Recorded; the others still run; the run reports failure | Retry |

Diagnostics hold codes, counts, IDs and kinds only: never a personal value, secret or token.

## Settings

| Key | Scope | Default | Meaning |
| --- | --- | --- | --- |
| `privacy.request.due_days` | Global, Tenant | 21 | Days to answer |
| `privacy.request.notice_days` | Global, Tenant | 3 | Days before due that handlers are told |
| `privacy.portal.max_requests_per_day` | Global, Tenant | 3 | Self-service requests one person may submit in the customer portal in a rolling 24 hours, all their merged contacts together (1–50) |
| `privacy.export_days` | Global, Tenant | 30 | Days an export stays downloadable |
| `privacy.certificate_years` | Global, Tenant | 7 | Years a certificate is retained |
| `privacy.audit.legal_minimum_days` | Company | empty | Days audit evidence keeps values after an erasure; the strictest company's applies to all the tenant's evidence |
| `privacy.retention.<class>.*` | Company | off, empty, empty | Per class: sweep on, period, legal minimum |

## Runtime checks

No unit tests. Each walkthrough runs on a fresh disposable database ([runtime parity](../../../docs/runtime-parity.md)) with `BILIBI_DISPOSABLE_PRIVACY_DEMO=yes` and `DATABASE_URL`.

The `privacy-job-read` CI walkthrough runs `seed` and `job-read` on its own disposable database. It checks that a person-backed Privacy locate job returns the directly linked Person while holding the pool's only connection.

The requests walkthrough also covers detached private/shared/held addresses, saved Contacts CSV copies and a publishing export racing erasure, a fresh post-erasure export, ID-only real 2FA reset attribution, and an inactive SCIM document in access disclosure. Invitation checks exercise access and portability with no identifier, registration links versus unconfirmed email candidates, erasure of copied values and earlier audit evidence, link revocation, record holds and Person/tenant isolation. The retention walkthrough checks invitation lifecycle clocks, opt-in company settings, multiple batches, both legal holds and cleanup after release. These checks fail the executable when the observed export or persisted state violates the contract. File handlers have explicit company desks, as required by ADR 19; no oversight classification is widened.

| Walkthrough | Shows |
| --- | --- |
| `job-ends-walkthrough` (`seed` first; same variables as `requests-walkthrough`) | An access request whose approver is denied before its jobs run, and an erasure whose store fails until its retries run out, each become `failed` as `System · privacy-monitor` (before this, both stayed `running`); an access export of the erasure's person is no longer held back; another person runs each again and it completes; a person cannot mark a request failed; an earlier run's held-back ending, told while the new run still waits, changes nothing |
| `finish-reasons-walkthrough` (`seed` first; same variables as `requests-walkthrough`) | A finish that cannot print the certificate names why and completes once the browser works. Approving and running again need a desk in the request's company: without one the person is told so, nothing starts, no 2FA code is spent and rejecting still works; a request whose approver loses the desk later finishes once it is given back, or once someone with a desk runs it again. An archived company asks for no desk: the request is approved, the page says it waits for the company, and once the company is active again it finishes when the approver also has a desk there. In a two-step approval the first approver needs no desk and the final one does |
| `repairs-walkthrough` (`seed` first; same variables as `requests-walkthrough`) | A walkthrough store with 250 email matches: the request page locates once per mounted page and again on Find again; matches past the 200 listed are counted on the store's answer and in `export.json`; a finish attempt that fails to file its export leaves no second copy, a failed access request drops its staged copy, the person's erasure deletes an export no request references and files the certificate a failed attempt rendered; a store mounted and a store removed while a request is failed, then Run again completes it; a hold placed while the guard is held is refused after 5 seconds. The checks fail the executable when stored state breaks the contract |
| `holds-walkthrough` (then `report`) | Place, release, history, isolation, database guards; two simultaneous placements give one hold and one `Conflict`; a hold placed while an erasure holds the tenant's guard waits for it (an erasure's or sweep's hold session itself opens only from Privacy's own grant, so the failures walkthrough shows holds through real erasures and sweeps); a person that does not exist, or that the hold manager may not see, is `NotFound`; a merged person is held as its survivor; a soft-deleted company is still held; paged list with total |
| `merged-contacts-walkthrough` (`seed` first; same variables as `requests-walkthrough`) | A person kept as three contacts: an access request filed on one before the merge exports all three with their file, document and linked account; the erasure approval names that account, which cannot decide it; a hold placed on one contact before the merge keeps the whole person; after release the owed cleanup erases the three contacts, the file, the document and the account; another person, and another tenant that merged the same IDs differently, are untouched. `waiting` stops with the approval open, to view its pages |
| `requests-walkthrough` (`seed` first; needs `BILIBI_PRIVACY_DEMO_ROOT`, the three dev keys, and `BILIBI_PRIVACY_DEMO_CHROMIUM` for the A4 certificate) | A verified access or portability request whose details are later erased cannot be approved through Privacy or Workflow; refusal still works. ZIP export with files; a pending, a purged and a lost attachment are listed as withheld (`not_cleared`, `missing`) while the export completes; a legal hold keeps a draft from discard and cleanup and an asset from deletion until released; masked reader needs a reason; candidates confirmed one by one, unconfirmed untouched; failing store retried; certificate with kept records and their holds only; a hold on an attachment's asset alone keeps the attachment, its asset and its bytes through erasure; a walkthrough Domain's case files (Media subject keyed by case, not person) are exported and erased for the case's person because the subject owner vouches with `person_subject`, while another person's case is refused under the same grant; every request of the person forgets its personal text; the person's account actions (more than one page, impersonation both ways, an administrator's values withheld) are disclosed and kept as `evidence` with no end date; an erasure sent for approval cannot be approved outside its case or decided by whoever received and verified it, and runs on an independent person's approval, who types the phrase and gives a Step-up code (never on their AI bot's, the excluded person's agent's or a queued job's); a rejection or recall returns it to its receiver; another company's employee cannot approve; more than 500 requests searched in SQL; due notices past 500 un-notifiable requests |
| `privacy-retention-walkthrough` (`seed` first) | Constraint refusals; a rule's setting refused at tenant and global scope; concurrent period and minimum saves; nothing swept until turned on; 205 records in one summary; a name already `[erased]` still anonymised; a held accepted user invitation keeps its closed account and a held prepared account its lapsed invitation until release (it fails otherwise); evidence inside the legal minimum kept with a deferral; audit ledger and evidence refuse direct writes; 228 old audit actions lose their address, URL, browser and payload values across two batches while the two retained ones, a recent one and another tenant's keep theirs, and the action chain still verifies |
| `swept-files-walkthrough` (`seed` first; needs `BILIBI_PRIVACY_DEMO_ROOT` and the dev keys) | A record class whose records hold private Media files (#515): a closed case past the period is marked swept and its file erased in the sweep's transaction, then its bytes removed after commit by `Sweeper::after_sweep` through `Media::remove_swept_bytes`; a hold on a file keeps it (counted as kept) until released, when the next run finishes it; an open case is refused to the sweep grant; one audited byte removal per file, none twice. The checks fail the executable when stored state breaks the contract |
| `masking-walkthrough` | Partial values on every read path, reveal rules and records; a reveal whose grant is removed while it reads (the contacts table held after its first check) is refused, records no reveal and keeps the recheck's denial in the decision log (it fails otherwise); over a walkthrough table with a numeric personal value, a masked field's sum and average are refused (one linked row would be the value), its count stays, its maximum shows no value, and column suggestions offer no sum or average |
| `failures-walkthrough` (`seed` first; same variables as `requests-walkthrough`) | The database refuses an erasure with a made-up request, sweep, kind or field, and changes to its cause checkers and kinds; rows linked at commit, a bypassed row reported; a refused setting rolls back its save; no request text in Workflow history; the engine alone cannot run or complete; access waits for a running erasure and a staged export is rebuilt after one; an account's sign-in and reset rows audited one by one; a repeat erasure acts on current values; no ledger names a company and the strictest company's legal minimum binds all evidence (it fails otherwise); the due sweep honours a person hold; held data erased after release; an erasure completed under a person hold keeps the person's request text and exports, and the owed cleanup forgets them after release; Search and Grid summaries neither match nor show a masked email; a request cannot erase another person's or an untouched record, and declarations cannot be widened outside a migration; a document retained for 90 seconds is not retried before its date and is deleted by the run after it; history of an affiliation and person already emptied by an edit is erased; an export filed under another company is deleted by an erasure approved by an employee of the request's company; a declared event is erased only after its pending delivery hands the subscriber the original payload, and a replay creates no delivery for an erased event; no tenant or installation setting turns off the erasure decision's 2FA, which is asked fresh every time |
| `portal-privacy-walkthrough` (`seed` first) | A portal customer without `privacy.request.portal.manage` and every staff role are refused; a submission is filed under the primary company for the customer's own Person, audited as `customer`, and listed by `portal_requests`; a second open request of a kind, another customer's requests and a submission past the rolling 24-hour limit are refused; a person kept as three contacts, two with their own sign-in, sees one list, is refused a second open request of a kind filed on any of them and has one rolling 24-hour limit across them, while another customer, and another tenant that merged the same IDs differently, stay apart; a portal erasure follows staff verification, is not decided by the customer or its verifier, and its due notice reaches staff only |
