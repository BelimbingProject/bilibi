# Affiliation owner (K18)

`AffiliationService` (`core/affiliation.affiliations`) owns `person_affiliations`.
Use its `read`, bounded `search`, `create`, `update`, `end` and `unlink` APIs.
They refresh actor/tenant eligibility and recheck contributed
`admin.affiliation.*` capabilities. HTTP/session and bearer adapters still
revalidate their credential on each call. The transaction functions in
`src/identity.rs` let authorized adapters participate in an existing audited
mutation; their caller must supply a freshly verified Scope and matching
mutation context. No API accepts a client-selected tenant.

The additive migration preserves all existing Company, Person and account IDs.
It uses K0 `AffiliationId`, `AffiliationInput`, `PersonId`, `OrganisationId` and
inclusive `EffectiveDates`. Person and Organisation foreign keys include tenant;
`(tenant_id,id,person_id,organisation_id)` is also unique for future scoped
account/Employment references. There is no uniqueness on Person, Organisation,
position or email. A Person can hold several concurrent affiliations, including
several positions at one organisation. Work contacts never replace personal
contacts, merge identities or create accounts/grants. No HR fields or People
dependency are installed.

Optional title/work contacts are trimmed and blank becomes null. Title permits
160 characters; email and phone use the Person owner's validators (email shape/254 bytes; phone 64 characters of digits, spaces and `+ - ( ) .`), and a stored work phone is not re-checked.
K0's calendar parser rejects impossible/reversed dates; SQL repeats the date
range and ordering constraints. Null date bounds mean unbounded. General search
is paged 1–100 and can filter Person, Organisation and an inclusive calendar day.
Without a day filter, it returns dated history. It excludes unlinked records
unless `include_unlinked` is explicit, and never searches hidden contacts.

Updates require the expected version. The Person/Organisation endpoints are
immutable because account and Employment references retain this identity.
Create another affiliation to move a person to a different organisation.
`end` sets the inclusive end date; `unlink` marks the retained record without
DELETE, cascade or lost foreign keys. Neither erases contacts or history.
Unlinked records remain readable but refuse edits and new binding proofs.
Reads retain ended, retired-Person and archived-company history; writes refuse
archived/deleted/missing companies and retired or protected system Persons.
Owners supply those rules through their public locking APIs.
Every write, and its preview, also authorizes the affiliation's company as a company-record write would (`bilibi_company::authorize_target` with the operation's own capability): the actor's current workplace, or any live company of the tenant with `admin.company.tenant-wide.manage`. A company out of reach is `Forbidden`; a missing or other-tenant company is `NotFound`. Desk access and company-record administration remain separate.

Grid/Authz register work email and phone restrictions under
`person_affiliations`. Read/list results remove those values and name them in
`restricted`; a restricted value must be absent/null/blank on update, and the
stored contact is preserved. Title/date edits therefore work without exposing
or erasing hidden contacts. Audit snapshots flatten work fields so the same
catalog restrictions cover audit evidence. Mutations and actions commit in one
`MutationTransaction`; failure rolls back both and publishes nothing.
`subscribe()` publishes tenant, Affiliation, Person and Organisation IDs only
after commit. Consumers filter by tenant and reauthorize; fan-out is in process.
Tenant Owner and the fixture's manager receive all
commands, Staff all but import (see [Bulk Data](../../base/bulk_data/README.md#administration--bulk-data) for Imports), the fixture's clerk create/update, viewer read/list. Roles never follow from a
business affiliation.

## Contact directory columns

Contacts shows Work email, Role and Company from current affiliations by default. The table tab can show or hide them, and search matches these values plus work phone. Personal contacts stay separate.

The owner contributes Grid's `persons.work` many-link and `person_affiliations.company` one-link. The work link excludes unlinked, upcoming and ended affiliations, using inclusive dates on each affiliation company's [day](../../base/datetime/README.md#company-days), as sign-in, the panel, contact search and the employer check do. Multiple current affiliations roll up distinct values rather than choosing one. Grid checks affiliation and company list access and work-contact restrictions for both columns and search. History remains available in the record's Affiliations panel.

The owner also contributes a `base/search` subline for `persons` (`core/affiliation.person_search_subline`) so contact search results show `Company · Role` (or whichever part is present and visible) from the contact's latest current affiliation without `core/person` depending on `core/affiliation` or `core/company`. Reading affiliations requires `admin.affiliation.list` and `admin.affiliation.view`, erased contacts and soft-deleted companies are excluded, and the company name is resolved per reader through `base/records` (`admin.company.list` and `admin.company.view`). When no visible affiliation part resolves, the hit keeps `persons`'s fallback subtitle.

## Exact current work contact lookup

`AffiliationService::match_contact_in(client, scope, &bilibi_person::ContactAddress, limit)` returns `bilibi_person::ContactMatches<WorkContactMatch>`. Each entry identifies the exact affiliation and its Person. Combine it with Person's personal-contact lookup through the two public facades, without joining their tables outside the owners.

- Scope is reproved on this client. Both Affiliation and Person list/detail permissions are required live. A hidden or masked work criterion refuses before comparing any source value; missing access is an error even when there would be no match.
- The [Person comparison and completeness contract](../person/README.md#exact-contact-lookup-on-a-caller-client) applies unchanged, including the explicit `+`/`00` international phone prefix requirement, preserved spelling, a 1–100 limit, `overflow`, `uncomparable`, and caller-transaction visibility. Entries count affiliations: several current positions can identify the same Person, and callers deduplicate only after preserving completeness.
- Current means linked (`unlinked_at IS NULL`) with inclusive date bounds on the affiliation company's [day](../../base/datetime/README.md#company-days), as in the owner's Contacts Grid link. Null bounds are unbounded. Ended, future and unlinked records do not participate, including in `uncomparable`.
- Current dated affiliations of retired Persons or archived companies remain readable under the owner's existing historical-read policy. The lookup does not issue a writable endpoint proof. Erasure clears work contacts and their derived index entries while retaining links and dates.
- The lookup never reserves an address. The [concurrency boundary](../person/README.md#concurrency-boundary) remains unresolved for intake versus independent owner writers; default Read Committed, a caller advisory lock or a single Serializable participant must not be advertised as a uniqueness guarantee.

### Contact matching walkthrough

Use a fresh disposable `DATABASE_URL`, a configured `APP_ORIGIN`, separate `BILIBI_INSTANCE_DIR`/`BILIBI_MAIL_DIR` folders, and a disposable `BILIBI_SETTINGS_KEY` ([Settings key setup](../../base/settings/README.md)). Run `BILIBI_CONTACT_MATCHING=disposable cargo run -p bilibi-affiliation --example contact-matching-walkthrough --locked -- seed`, then the same command without `-- seed`.

It migrates and installs the native walkthrough fixture and production reference flows, then calls real owner facades for formatted personal/work contacts, complete nonmatches, same-client uncommitted writes and rollback, tenant separation, live permission and field refusals, inclusive dates, unlink/retire policy, unsupported stored phones and bounded overflow. It also runs an independently approved native privacy erasure through actual queue/store handlers and proves the old personal/work addresses no longer match. Optional Step-up is disabled only in its own disposable process; the always-protected erasure uses a real authenticator enrollment/code and an explicit desk for the disposable approver. Actor withdrawal verifies held-Scope eligibility reproof; credential validation remains the caller edge's contract. No unit-test runner or lead workflow is involved.

## Account and People integration

Call `AffiliationService::lock_for_account_binding` inside the consumer's
`MutationTransaction`. Its sealed, non-cloneable, non-deserializable
`LockedAffiliation` exposes tenant, acting user, Affiliation, Person and
Organisation IDs without contacts. Validate every supplied Person/Organisation
against these owner-issued IDs and store scoped foreign keys; do not accept a
DTO or matching integer as a proof. The caller independently authorizes its
account operation and holds this transaction through the account write.

People calls `AffiliationService::lock_for_employment` instead. Its distinct
`OwnCompanyAffiliation` is issued only if the affiliation's Organisation equals
the tenant's explicit `tenant_primary_companies` assignment. It never infers our
company from an ID, the first company, actor labels or an external affiliation.
The tenant row lock fences primary-company transfers; owner locks fence company
archive, Person retirement and affiliation update/unlink until commit. Missing
primary assignment, external affiliation, retired/system Person, archived
company, unlinked affiliation or cross-tenant identity refuses the proof.

Employment at any company of the tenant takes
`AffiliationService::lock_for_employment_at(tx, scope, affiliation, company)`
(PP2). People names the company its employment record will carry; the proof
authorizes it as a company-record write would (`bilibi_company::authorize_target` with
`admin.affiliation.prove`: the actor's current workplace, or any live company of
the tenant with `admin.company.tenant-wide.manage`), locks it writable, and
then issues the same `OwnCompanyAffiliation` only if the affiliation is linked
and belongs to that company and its Person is neither retired nor system.
`identity().organisation()` is the proven company; store that, never the
requested integer. A missing or other-tenant company is `NotFound`; an
archived company, a company outside the actor's reach, an affiliation of
another company, an unlinked affiliation and a retired or system Person are
`Forbidden`. The primary-only `lock_for_employment` stays for callers that
mean the tenant's own company and no other.

Use global lock order tenant (for both Employment proofs) → Company → Person →
Affiliation → User/Employment. When locking multiple identities, sort Company
and Person IDs first. Call the proof service before locking User/Employment.
The proof borrows the outer transaction; consume/check its identity before
mutably borrowing the transaction to record the downstream write. Dropping the
proof releases the Rust borrow, **not** the database locks. Never commit the
proof transaction and write in another one. People still authorizes Employment
and owns its own HR dates/status; affiliation dates do not determine employment
status. Ended affiliation identity remains provable while linked so historical
Employment can refer to it. People must decide its own date eligibility.

K18 adds no page or separate authorization policy; the panels and headless
operations below (K19) reuse these owner APIs. Core contacts and work
affiliations work with People absent.

## Personal data

**Erasure keeps each affiliation, its company link and dates, and clears job title, work email and work phone.** Store `core/affiliation.affiliations` under [`base/personal_data`](../../base/personal_data/README.md), kind `affiliation`, [ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md).

- The company's records stay whole.
- **Masking.** A masked `work_email` or `work_phone` holds its partial value, named in `masked` in the read model and JSON, and is read-only in the panel. Writes refuse it.

## Runtime walkthrough (no unit tests)

Migrate a disposable DB, then run:

```sh
BILIBI_AFFILIATION_DEMO=disposable cargo run -p bilibi-affiliation --example affiliation-walkthrough --locked
```

The command uses real services and prints concurrent external positions,
normalization, independent personal contacts, paged panels, proof refusals,
the sibling-company proof and its reach, company, archive, unlink and retirement refusals,
explicit primary reassignment, tenant isolation, stale saves, field restrictions,
live capability revocation, atomic audit failure, rollback event suppression,
end/unlink retention and archived/retired owner guards. It creates no account,
People table or unit-test infrastructure. Use a fresh disposable database for
repeatable records; do not run the fixture on a shared working database.

## Person and Company panels (K19)

`src/web.rs` contributes two discovered record embeds, `person.affiliations`
(`Record { kind: "core/person" }`) and `company.affiliations`
(`Record { kind: "core/company" }`), gated on `admin.affiliation.list`. Person
detail mounts every `core/person` record embed; Company detail mounts every
`core/company` one through `record_panels` in `apps/core/company/src/web.rs`.
The host passes its own proven record ID (`id`) and a stable anchor (`panel`);
the panel never guesses a company-to-person link and reauthorizes every read
and write through `AffiliationService`.

On a company the panel is titled **Contacts** and sits on the company **Overview**; on a person it stays **Affiliations**. Both panels are one shared FlexTable in a `p-0` card under the section heading:
the other party as a record link, title, work email, work phone, from, to and
status, with `ListColumns` show/hide, drag reorder, row height and Compact/
Normal presets, heading sort on party, title, dates and status, a search over
the listed rows, 25/50/100/300-row pages and a History filter.

"Current" uses each affiliation company's [day](../../base/datetime/README.md#company-days). The company panel passes that day to the owner's `on` filter. The person panel checks each company's day after reading the affiliations and resolves company labels in one [directory batch](../../base/tenancy/README.md#organisation-summaries). "All dated history" includes ended, upcoming and unlinked records. The panel reads at most 300 rows before filtering in memory.

With `admin.affiliation.update`, title, work contacts and ISO dates edit in
place through the shared inline editors with per-fact commit outcomes:
refused shapes, stale versions and hidden contacts keep the stored value, and
a hidden work contact renders the shared restricted marker. **Add affiliation**
on a person (`admin.affiliation.create`, host writable) opens an add box whose
company combobox offers up to 300 live candidates. On a company the action is
**Add contact**: its contact box offers existing people and, when the typed
name matches none, a create choice (only for a viewer with
`admin.person.create`); leaving the box keeps a typed name that no listed person
matches as that choice. Listed people who share a name show their code.
Picking an existing person links them. For a typed new name the server looks up
an exact trimmed, case-insensitive name among every live, non-system Person the
viewer may list before creating: one match is linked, several are put in the box
with their codes to choose from, and only no match creates the Person and the
affiliation in one save through `core.affiliation.contact.create`, with role,
work email and work phone. It needs `admin.affiliation.create`, and
`admin.person.create` for a new name;
`examples/exact-contact-lookup-walkthrough.rs` shows that an exact,
case-insensitive name query finds the 301st person. End opens the shared modal
with an inclusive last day defaulting to today; Unlink
(`admin.affiliation.unlink`) uses the shared confirmation. Unlinked rows are
read-only and keep their history. A viewer sees the list only; staff see add
and inline edits without Unlink. Panels refresh after the owner's committed
changes through `subscribe()`.

`core.affiliation.list`, `.get`, `.create`, `.update`, `.end`, `.unlink` and
the `core.affiliation` guide are contributed to Agent API
(`src/agent_operations.rs`). Writes are E2 safe writes: previews run the
owner's authorization, shape, restriction and owner-eligibility checks without
locking (`identity::preview_create`, `identity::preview_write`) and commits
write inside the plan's audited transaction. Records flatten the work fields
and list hidden contacts as `{"restricted":true}`.

`core.affiliation.contact.create`
(the key carries this module's prefix, as the registry requires): a namecard
creates a new human Person (name only) and their affiliation (organisation,
title, work email/phone, dates) in one reviewed write. Its preview is the
Person owner's `preview` plus `identity::preview_contact`, which runs every
`preview_create` check except proving the Person the write creates; its
commit is the Person owner's `create` followed by `identity::create` on the
same transaction, so an archived company or a refused field rolls both back.
It needs `admin.person.create` and `admin.affiliation.create` and creates no
account, employment or grant. The result carries the person, the affiliation
and the person's `path`.

Migrate a disposable DB (the walkthrough installs its fixture), then run:

```sh
BILIBI_AFFILIATION_DEMO=disposable cargo run -p bilibi-affiliation --example k19-operations-walkthrough --locked
```

It prints discovery/describe/guide, a viewer's read-only reach, reviewed
create/update/end/unlink and contact-creation commits, replay refusal, day-filtered lists and the
reversed-date, stale-version, missing-company and missing-capability refusals
a reviewer sees before anything is written. For the screens, run the app,
open a person from `/contacts` and use the Affiliations card, or a company from
`/companies` and use the Contacts card; both panels show the same record from
either side.

## Postal addresses

Companies and contacts have linked postal addresses, owned by [Core Address](../address/README.md). The `core.address` guide explains saving an office or billing address and attaching it to a company or person. Use `core.address.company.list` or `core.address.person.list` to read those links. Address creation and attachment are reviewed writes; a namecard contact can be created first, then linked to its office address. An affiliation holds a position and work email/phone, not a postal address.

`AffiliationService::create_in` composes the same authorized creation inside a caller-owned `MutationTransaction`, so atomic account provisioning never opens an inner transaction. It retains owner locks, validation and after-commit notifications.

`AffiliationService::provision_in` is the same creation for a system principal (`Context::system`) that has authorized it itself and just created the Person in that transaction. It checks no capability, locks only the company and refuses a user context. `AffiliationService::provision_for_setup_desk_in` is the same for a tenant-setup scope that holds `admin.user.desk.manage`, for the operator's own first desk as a tenant's first owner; it refuses every other scope.

`AffiliationService::update_provisioned_email_in` updates a provisioned work mailbox in its caller-owned system transaction. The caller proves provisioning authority; the owner rechecks both endpoints and live linkage, and preserves audit capture and notifications.

## Linked agent steps

`core.affiliation.create` and `core.affiliation.contact.create` accept a company created earlier in the same plan; the former also accepts an earlier new person. Work facts, dates, restrictions, existing endpoints and company reach are checked during preview; new endpoint proofs run through the ordinary commit. See [same-plan record references](../../base/agent_api/README.md#new-records-and-versions-in-later-steps) for the wire format and owner contract.

## Company by name

**A company can be named instead of numbered.**

- `core.affiliation.create` takes `company_id` (its old name `organisation_id` still works) or `company` (a name or registration number that matches exactly one company), never both.
- This module binds `bilibi_person::Employers`, so `core.person.create` and `core.person.update` take an optional `company` and affiliate the person in the same write, unless already affiliated. Undoing a contacts import removes that unchanged affiliation with the contact.
