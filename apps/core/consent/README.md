# core/consent

Core Consent keeps one company-scoped answer to whether a person may be contacted on a channel for an elective purpose.

## The boundary

**A sender checks Consent immediately before dispatch.** A queue-time answer is never permission to send later. The check reads the current decisions and suppressions, records a new answer, and leaves delivery idempotency with the sender.

An invoice, payslip, security notice or other required business message does not use Consent. The business module proves that the message is required through its own operation. A caller cannot bypass Consent by naming an elective message `transactional`.

Consent owns decisions, withdrawals, evidence, purpose and channel scope, company-scoped suppressions, eligibility checks, and the panel on a person's record. A Domain owns campaigns, journeys, contact-pressure rules, preference-centre presentation and provider integrations.

## Company scope

Every decision, suppression and check names the company sending the message. A grant for one company never authorises another company in the same tenant.

Staff pages use the selected company. Without a current workplace (no desk), the Consent panel on a contact and the Suppressions page read nothing and show the "Choose a desk in the top bar" empty state instead of refusing with `Access denied`. Facade callers pass `company_id`, and the facade proves the caller can work in that company before reading or writing. An archived company's decisions and suppressions still read; recording, suppressing, lifting and checks (which log an answer) are refused with `WriteError::CompanyArchived`.

## Example

Company 12 records that person 41 agreed to marketing email, with the wording shown as evidence. A campaign queues a message. Before the provider call, the campaign calls `Consent::check` for company 12, person 41, email and marketing.

If the person withdrew after the message was queued, the fresh dispatch-time check returns `Refused(Withdrawn)`. Reusing the campaign correlation key does not replay the earlier answer.

## Records

All tables carry `tenant_id` and `company_id`. A subject is either one Core person or one normalised address. Decisions are append-only; a change adds the next version.

| Table | Holds |
| --- | --- |
| `core_consent_decisions` | Every decision version, including source, capture channel and evidence |
| `core_consent_current` | The latest decision per company, subject, purpose and channel |
| `core_consent_suppressions` | Active and lifted suppressions per company, subject and channel; an erased address keeps only its keyed hash |
| `core_consent_log` | Every fresh dispatch-time answer, its caller and correlation key; after the company's retention period, without its address and key |
| `core_consent_keys` | One sealed key per tenant for hashing erased addresses |

## Privacy requests

**Consent answers privacy requests as the `core/consent.consent` store (`src/privacy.rs`): an export has everything about the person and the addresses confirmed as theirs, and an erasure keeps only the bare facts.**

- Found: rows linked to the person, and address-only rows that match an email the requester gave (exactly, as stored) or a phone number's digits. Each matched address is one candidate to confirm; the summary counts its rows and never shows the address.
- Exported: every decision version, current state, suppression (with its lift reason) and dispatch check of the person and of each confirmed address.
- Erased:

| Record | Kept | Cleared |
| --- | --- | --- |
| Decision | Company, purpose, channel, grant or withdrawal, source, capture channel, version, times | Address, evidence |
| Current state | A person's (it holds nothing personal) | An address's row is deleted |
| Suppression | Company, channel, reason, times, lifted or not; an active one keeps a keyed hash of the address | Address, evidence, lift reason |
| Check | Company, channel, purpose, outcome, caller, times | Address, correlation key |

**Why:** proof that a person withdrew or complained may need to outlive the request, and an active suppression is the answer that stops future sends. Deleting it would let the next import of the same address be contacted again. So the suppression keeps an HMAC-SHA-256 of the normalised address under a random key per tenant (`core_consent_keys`, sealed with `Settings::seal_owned`), and `check` hashes the address it is asked about, so the erased address still answers `suppressed`. A plain digest is not enough: anyone who can read the table could hash a list of addresses and learn whose was erased. A lifted suppression stops nothing, so it keeps no hash, including one lifted after its erasure.

- The first erasure that needs the key creates it. Without `BILIBI_SETTINGS_KEY` that erasure refuses; once a tenant has a key, a check that cannot open it refuses rather than miss a suppression. Never replace a key: every hashed suppression would stop matching.
- An erased address's decisions no longer answer for it; only its suppressions do.
- A Domain that keeps a do-not-contact record of its own copies this pattern: keep the reason, replace the address with the keyed hash, and match the hash where it checks.
- Runtime proof: `cargo run -p bilibi-consent --example consent-walkthrough --locked` (`seed` first; same variables as the [`base/privacy`](../../base/privacy/README.md#runtime-checks) walkthroughs) on a disposable database. It also records and checks a grant and suppression for each manual channel. It checks that locate offers one candidate per matched address without showing it; the access export holds every decision version, suppression, lift reason and check of the person and confirmed addresses, nothing of another person's address or tenant 2; erasure leaves no address, evidence or correlation key in the four tables or their audit evidence and keeps both active address suppressions as keyed hashes that still answer `suppressed` on their own channel only; the lifted suppression keeps no hash; tenant 2's rows are untouched and it gets no key.

## Retention

**The dispatch log is the record class `core/consent.dispatch_log` (`src/retention.rs`, action Anonymise): a company that turns it on keeps every check and clears its address and correlation key once its period has passed since the check.**

- Kept: company, person, channel, purpose, outcome, caller and times, as an erasure keeps them. The check stays the proof that a send was allowed or refused.
- Cleared: the address and the key (`[erased]`), also from the check's audit evidence.
- Skipped: a check a legal hold names, by record or by its person. Nothing is swept until a company turns the class on and sets a period in System Settings (`base/privacy`, "Retention").

## Indexes

- The privacy locate's address match (an email exactly, a phone's digits anywhere) and the Suppressions search (part of an address) read indexes, so neither scans a whole table. The digits and search indexes are `pg_trgm` trigram indexes ([ADR 29](../../../docs/architecture/decisions/29-pg-trgm-is-allowed.md)).
- Runtime proof of both sections: `cargo run -p bilibi-consent --example search-retention-proof --locked` (`seed` first, `BILIBI_DISPOSABLE_CONSENT_DEMO=yes`) on a disposable database.

## Customer portal proof

- Runtime proof of the `portal_*` door: `cargo run -p bilibi-consent --example portal-consent-walkthrough --locked` (`BILIBI_CONSENT_PORTAL_DEMO=disposable`) on a disposable database, or `scripts/run-walkthroughs.sh consent-portal`.

## Eligibility order

`check` stops at the first refusal:

1. An active suppression for the company, person or address (or the address's keyed hash, after an erasure) on the channel returns `suppressed`.
2. The latest decision for the purpose on the channel applies. If none exists, the purpose decision for `any` applies.
3. A withdrawal for `any` recorded at the same time as the channel's decision or later wins over it: a later "stop all marketing" ends every earlier channel grant. A later grant for `any` does not undo an earlier channel withdrawal.
4. Between person and address decisions, the most recently recorded decision wins. A tie refuses.
5. A granted decision allows. A withdrawal returns `withdrawn`.
6. With no decision, `core.consent.default_new_address` chooses `allowed` or `no_consent`.

`check` is a write inside the sender's `MutationTransaction`. The `key` correlates the answer with the sender's delivery record; it is not an idempotency key.

**A sender with many recipients calls `check_many`: one company, channel and purpose, up to `BATCH_MAX` (1,000) recipients, each with its own key.** It authorizes, reads the setting and the tenant's key once, reads decisions and suppressions for every recipient in two queries, and logs every answer in one insert. Answers come back in recipient order. One invalid recipient refuses the whole batch and names it by position.

**A check holds the company shared, not exclusive.** `authorize_work_target` takes the company `FOR KEY SHARE`, which archiving's `FOR UPDATE` waits for, so the status the check judged holds until the sender commits. Concurrent checks and other writes into the company do not wait on it. Recording, suppressing and lifting still hold the company `FOR NO KEY UPDATE`.

## Facade

The crate root exports `Consent`, its inputs and its result types. Every method takes a sealed `Scope` (the `portal_*` methods a sealed `PortalScope`) and rechecks access.

| Method | Purpose |
| --- | --- |
| `check` | Read and log a fresh eligibility answer at dispatch time |
| `check_many` | `check` for up to 1,000 recipients of one message, in one pass |
| `preview` | Show the answer now without logging it |
| `preview_on` | `preview` on the caller's connection or transaction, for a caller that holds one (a queue job deciding whether to send); same access rule and answer, nothing logged |
| `record` | Add a grant or withdrawal with evidence |
| `suppress` | Add an active suppression; repeating the same suppression is idempotent |
| `lift` | Lift a suppression with a reason |
| `suppression` | Read the one suppression about to be lifted (`core.consent.manage`) |
| `for_person`, `history` | Read current standing and evidence for one company and person |
| `suppressions` | Read the company suppression list (`core.consent.suppressions.view`) |
| `suppressions_on` | `suppressions` on the caller's connection or transaction, for a sender checking them in its dispatch transaction; same access rule and answer |
| `portal_for_person`, `portal_history`, `portal_purposes` | With `core.consent.portal.manage`, customers can read active purposes, their current decisions and the default, and their decision history for the primary sending company. Each decision shows the purpose, channel, version, choice, time, source, and capture method. |
| `portal_record_in` | Customer-scoped `PortalScope` write in the caller's `MutationTransaction` (`PortalScope::mutation_context`), recording the customer's own per-purpose, per-channel decision against the tenant's primary sending company with `Source::Portal`, `Capture::Web`, the fixed evidence "given through the portal" and `actor_role = customer` (`core.consent.portal.manage`); it locks the customer's account and re-proves it before the insert, so a revoked customer records nothing |

The public capability keys:

| Key | Opens | `tenant_owner` | `staff` |
| --- | --- | --- | --- |
| `core.consent.view` | The Consent panel on a contact: `for_person`, `history`, `preview`, the purposes | Yes | Yes |
| `core.consent.record` | Recording a grant or withdrawal | Yes | Yes |
| `core.consent.check` | `check`, `check_many` and `suppress` | Yes | Yes |
| `core.consent.suppressions.view` | The Suppressions page under Administration: `suppressions`, `suppressions_on` | Yes | No |
| `core.consent.manage` | Lifting a suppression, on the panel or the page, and the Consent setting | Yes | No |
| `core.consent.portal.manage` | Customer portal door (`portal_for_person`, `portal_history`, `portal_purposes`, `portal_record_in`); portal audience, extended onto `portal_customer` | No | No |

## Codes

| Code | Values |
| --- | --- |
| Channel | `email`, `sms`, `messaging`, `voice`, `chat`, `postal`, `in_person`; a decision may use `any` |
| Source | `portal`, `preference_link`, `agent`, `import`, `inbound_keyword`, `api` |
| Capture channel | `email`, `sms`, `messaging`, `voice`, `chat`, `web`, `in_person` |
| Suppression reason | `hard_bounce`, `complaint`, `unsubscribe` |
| Refusal | `no_consent`, `withdrawn`, `suppressed` |

Purposes come from the `core.consent.purposes` pick-list. The starting values are `service` and `marketing`.

For a postal or in-person opt-out, use the corresponding channel when recording the suppression. Suppressions and eligibility checks require a specific channel. The capture channel records how the decision was obtained independently of which channel it governs.

## Address matching

Email addresses are lower-case. Phone numbers use international form: `+60 12-345 6789` and `0060123456789` are both stored as `+60123456789`. Other handles are trimmed.

Every channel refuses a number without `+` or `00`, such as `012-345 6789`, `(212) 555-1234` or `60123456789`. No country is guessed, as in Core Person. A stop stored as typed would be a key that no later check asks about, so the person would be contacted again.

An address-only question does not infer a person. Pass `person_id` when the sender knows the person.

## Pages and agents

The person detail page receives one Consent panel with current decisions, withdrawals, evidence and suppressions for the selected company. The Suppressions list uses `FlexTable` and `ListState`.

Agent operations reach the same facade methods. The operation contract lives in `src/agent_operations.rs`; no module-specific endpoint exists.

## Composition

Consent is an on-demand Core module. An application links it only when a host, Domain or Extension declares `bilibi-consent` and descriptor dependency `core/consent`. A People-only application does not compile the module or install its tables, pages or operations.

The descriptor, migrations and contributions are in this crate. Composition follows [ADR 25](../../../docs/architecture/decisions/25-core-modules-on-demand.md).

## Where to go next

- [ADR 26](../../../docs/architecture/decisions/26-communication-consent-in-core.md) explains why this record is Core.
- [`base/personal_data`](../../base/personal_data/README.md) is the store contract Consent implements; [`base/privacy`](../../base/privacy/README.md) runs the requests.
- [`base/mail`](../../base/mail/README.md) owns email transport, not consent decisions.
