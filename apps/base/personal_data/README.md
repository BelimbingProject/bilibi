# Personal data contract (`base/personal_data`)

**Use it for:** declaring each store of a person's data, so privacy requests, holds and retention reach it.

Stores can report `KeptReason::Evidence` when immutable evidence is still referenced by its owning record. The privacy certificate reports it as kept; no cleanup is scheduled by the personal-data store.

**Not for:** running those requests (use `base/privacy`) or a personal-data registry of your own.

**The contract every store of a person's data implements, below Grid, Authz and Audit, so any module can answer for its data without a dependency cycle.** `base/privacy` runs it. Decision: [ADR 05](../../../docs/architecture/decisions/05-personal-data-registry.md).
## Contribute a store

**Depend on `base/personal_data`, declare your record kinds, contribute one `PersonalData` per store.**

```rust,ignore
inventory::submit! { Contribution::new(RECORD_KINDS, "core/person.person", provenance,
    &RecordKind { kind: "person", fields: &["name", "email", "phone"], subject_identifier: true, person: true }) }
inventory::submit! { Contribution::new(PERSONAL_DATA, "core/person.people", provenance,
    &PersonalData { label: "People (contacts)", kinds: &["person"], person_subjects: &["core.person"], handler: &PEOPLE }) }
```

| Rule | Why |
| --- | --- |
| IDs are `<module>.<snake_case name>` | Store and kind keys stay stable |
| A store's `kinds` must be declared `RecordKind`s | Holds and audit erasure name only real kinds |
| `RecordKind.fields` are the top-level keys of the kind's `Change` values that are personal | Audit erasure clears exactly these, never a business field |
| A kind is declared once, by its owner | One answer per kind |
| A kind with personal fields also gets a `base_personal_data_kinds` row from its owner's migration (same fields and `subject_identifier`); `*` names every top-level field, for a kind whose values have no fixed keys (a SCIM document) | The database refuses audit erasure of anything else; a mismatch is `Internal`. The table changes only alongside a recorded migration: a guard against mistakes, not against code running as the application's database role, which can also write the ledger |
| `person_subjects` names the file subject kinds (Media attachment subject, Artifacts owner) whose subject ID is a person ID | Direct grants require the ID of one of the grant's contact records; Media also accepts either grant when `SubjectOwner::person_subject` vouches for a record subject, and Artifacts accepts `Owner::erasure_subject` for erasure only |
| Report in `Erased.records` only records changed in that transaction | The database clears evidence only of records the erasing transaction changed |

## Merged contacts are one person

**`base/privacy` works out the person and hands every store the same `People`: the surviving contact and every contact merged into it, saved on a request once it is sent for approval or approved.** A store never reads merges itself.

| Call | Use |
| --- | --- |
| `Subject.people`, `Disclosure::people()`, `Erasure::people()` (none for a sweep) | The person a request, or a grant, is about |
| `People::ids()` | Every contact ID, the survivor first: bind it to `person_id = ANY($n)` |
| `People::keys()` | The same IDs as text, for a store that keys by text |
| `People::survivor()`, `People::merged()` | To tell the current record from the merged ones, as an export does |

- There is no single person ID to read, so a store says which records it means and the compiler finds every store when this contract changes.
- A linked account counts when it is linked to any of the contacts.
- Report an erased contact record under its own ID (`ErasedRecord.person`), merged or not.

## Handler

| Call | Gets | Answers |
| --- | --- | --- |
| `locate` | caller transaction | Counts per kind (by person, by identifier only) and identifier-only `Candidate`s |
| `export` | plain connection, `Disclosure` | Every record (never a first page) and `FileRef`s |
| `file` | unit of work (`&mut Db`), `Disclosure` | One listed file, read through its owner: `File::Stream` for a stored file (a media attachment or an artifact), which the bundle copies in chunks, or `File::Read` for bytes the owner already holds in memory. `File::Withheld` gives a reason (`not_cleared`: not past its malware check; `missing`: bytes no longer stored), which the bundle lists without bytes instead of failing |
| `erase` | the erasure `MutationTransaction`, `Erasure`, `Holds` | Actions, erased records, kept records with reason and hold |
| `after_erase` | unit of work (`&mut Db`), `Erasure`, `Holds`, `Progress` | Work after commit (files, documents), each step recorded through `Progress` |

- Act on records linked to the person and on `Subject.confirmed`; never on another identifier match.
- Changes record `[erased]` (`ERASED`) where a value was, so erasure reads apart from absence.
- `Progress::record(db, step)` borrows the unit of work given to `after_erase`; recording commits each completed step before the handler continues, without a second pool checkout.
- Every call is idempotent, and decides by current values (not an earlier erasure's marker): a record changed after an erasure is erased again.
- `ErasedRecord.person` names the record's person when the grant names none (a sweep), so kept evidence still honours a hold on that person.

## Grants

**`Erasure`, `Disclosure` and `Reveal` are sealed: only the `Issuer`, claimed once at boot by `base/privacy`, makes them.** Media, Artifacts, Audit and Grid accept a grant as the authority for their erasure, disclosure and reveal paths; `grant.check(scope)` refuses another tenant; a handler given a `Subject` calls `grant.check_subject(scope, subject)`, which also refuses a subject other than the person the request was approved for, all their contact records together (a sweep grant answers for no subject). Media and Artifacts call `grant.check_file_subject(scope, kind, id)`: the subject kind must be declared in some store's `person_subjects` and the ID must be one of the grant's contact records. An Artifacts owner whose subjects are not person IDs may answer `Owner::erasure_subject` for the grant's person instead (`base/privacy` does, for a request about that person); a Media subject owner answers `SubjectOwner::person_subject`, for both grants (a case about the person).

## Holds

**`Holds::acquire(db, scope, &grant)` opens the hold guard of the grant's tenant on the caller’s unit of work (returning `(Holds, DbHoldGuard)`), for all contact records of the grant's person (none for a sweep); release it after the guarded work commits.** `person_hold(client, &grant)`, `records(client, &grant, kind, ids)`, `record`, `persons(client, &grant, ids)` ask only about what is in hand (a hold on any of a person's contact records answers for all of them, whenever it was placed), and each refuses (`Forbidden`) a grant other than the one the session was acquired for, so a session of another tenant, person or run never answers for the wrong holds. `RecordHolds::acquire(client, tenant)` is for a module's own retention outside any grant (Integration's payload pruning): it answers only record holds, and as a type of its own it cannot stand in for `Holds`. `RecordHolds::acquire_db(db, tenant)` is the same guard on the caller's unit of work (returning `(RecordHolds, DbHoldGuard)`), for a job that must keep deleting on the connection the guard holds instead of checking out a second. With no hold source bound, nothing is held.
