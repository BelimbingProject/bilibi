# ADR 43: Workflow definitions are tenant configuration, edited in one shared step editor

**Document Type:** Architecture Decision Record
**Status:** Proposed
**Agents:** pi/subq-savant-1.4-high (author)
**Scope:** Tenant-owned Workflow definitions, the shared step editor, the step catalogue, AI authoring, versioning, retention and the first CX journeys slice
**Last Updated:** 2026-12-11

## Context

Workflow owns status flows, status edges and versioned process runs. Process step graphs are contributed in code as `Process { key, version, steps }` and compiled with a fingerprint. A run is pinned to the key, version and fingerprint it started on, and old versions stay installed while runs need them. Status flows and edges are already operator configuration: an insert-only seed supplies defaults and configured rows win. The owner decided on 2026-12-11 that Workflow definitions are configuration for users, not fixed code, and that process step graphs must close the same gap.

The CX journeys module keeps its own step list and step form because no shared visual editor exists. Its steps are tenant data, edited at runtime and published as immutable versions. The same need recurs in approval chains, onboarding and automation.

Definitions must be editable in a visual editor and by AI. AI Connect is a first-class author: a person can ask for a change in plain words, read the proposal in the same editor and publish it there. AI writes are approved in the AI app through the existing HTML review card, with no second approval queue.

## Decision

### Workflow owns the definition, the Domain owns the step meaning

Workflow owns tenant definitions, drafts, published versions, fingerprints, retention, the editor page and the agent operations. A Domain contributes step kinds and their validators to Workflow. The Domain never stores an authored graph of its own.

A step kind declares:

- a key owned by the contributing module, a label and a short summary;
- the executor key that runs the step;
- the capability needed to add or edit it;
- its settings fields, using the shared form vocabulary (text, number, duration, choice, record reference, step target);
- a validator that runs in the caller transaction with the sealed `Scope`, the whole definition and the step, and returns plain-language problems keyed to a step and a field.

Workflow checks the structure: unique step keys, dependencies that exist, no cycle, a start step, every step reachable, required settings present, and a bound on steps. The Domain validator checks business meaning, such as a campaign that can be read or a branch that goes forward.

### The document

A definition document is canonical JSON:

- `key`, `subject`, `schema_version`;
- `steps`: an ordered list. Each step has a stable `key`, a `kind`, `label`, `settings`, `depends_on` entries (step key, acceptable outcomes), a dependency `mode` (`all` or `any`), an optional `required_signal`, `delay_seconds`, `max_attempts` and `priority`;
- `start`: the first step key.

The model reuses the Workflow vocabulary for steps, dependencies, any/all joins, waits and signals. The editor draws the graph as an ordered list of step cards, each with its outgoing paths written in words ("If opened, go to step 5. Otherwise go to step 6"), and a path summary that names unreachable steps. It is not a node canvas.

### Draft, publish, versions and retention

- A definition has one draft and any number of published versions.
- The draft is mutable and fenced by a version. The page and the agent operations read and write the same draft row, so either can continue the work of the other.
- Publish validates the draft, compiles it, computes a SHA-256 fingerprint over the canonical document (sorted keys, no floating-point values) and inserts the next immutable version. A trigger refuses update or delete of a published version.
- A run pins the definition version and fingerprint it started on. Materialized work items keep the compiled step contracts, so a later publish never changes a run in flight.
- Old versions are retained while any run references them. A retention sweep may keep versions with no runs for a bounded period, and the page always keeps the versions named by a rollback window.
- Restore copies a published version into the draft. It never edits history. Publish then creates a new version.

### Code-registered processes as defaults

A contributed `Process` remains a read-only default. The page lists it with "Copy default to draft". The copy creates a tenant definition and a draft from the code version. A tenant with no published definition for a key still starts runs from the code default, so an installation works before customisation. Once a tenant publishes, new starts use the tenant version; old runs stay on the code version.

### Storage and migration

New tables, all tenant-scoped:

- `base_workflow_definitions`: `id`, `tenant_id`, `key`, `kind` (`process`), `subject_type`, `owner`, timestamps. Unique `(tenant_id, key)`.
- `base_workflow_definition_drafts`: `definition_id`, `tenant_id`, `document`, `schema_version`, `version` fence, `updated_at`, `updated_by`.
- `base_workflow_definition_versions`: `id`, `definition_id`, `tenant_id`, `version`, `fingerprint`, `document`, `schema_version`, `published_at`, `published_by`. Unique `(definition_id, version)`, immutable trigger.

`base_workflow_process_runs` gains a nullable `definition_version_id` and a `definition_source` (`code` or `tenant`). The migration is additive: existing runs keep `code` and their saved key, version and fingerprint, so no run is rewritten and no evidence is lost. New tenant runs set `definition_version_id`. The legacy version table stays as evidence for code-pinned runs and retires when none remain. A production seed may copy a default for a tenant, but no seed edits a published version.

### Permissions and tenant isolation

- `workflow.definition.view`, `workflow.definition.manage` and `workflow.definition.publish` are tenant capabilities. `tenant_owner` and the Tenant Admin role hold them; nobody else holds them by default, and a tenant may grant them to a custom role. Platform operators keep `admin.workflow.definition.manage`.
- Every read and write takes the sealed `Scope`. Queries bind `tenant_id`. The editor receives only data the caller may read.
- Publish is a protected write. It asks for 2FA only when a step kind declares a sensitive effect, such as a send to many people or a call out. A draft save and a plain edit do not. The operation declares the step-up keys.
- A step kind may declare a capability. The editor hides a kind the reader cannot add and says why; the operation refuses it again.

### AI parity

The agent operations call the same facade as the page:

- `workflow.definitions.list` and `.versions` (read);
- `workflow.definitions.get` (read: draft, published version, catalogue with labels, fields, hints and validation rules);
- `workflow.definitions.draft.save` (write, reviewed);
- `workflow.definitions.validate` (read);
- `workflow.definitions.diff` (read: the draft against the published version);
- `workflow.definitions.publish` (write, reviewed);
- `workflow.definitions.restore` (write, reviewed: copy a version into the draft).

The catalogue generates the input schema, so an agent cannot invent a step kind or a setting. Validation problems come back as plain sentences with a step key, a field key and a hint. The reviewed publish card shows the rendered diff. Audit records the person, the agent self-report and the AI connection, so the History disclosure marks an AI change.

### The editor

- One page per definition, reached from Administration → Workflow for operators and from the Tenant page for tenant-level definitions. One editor, two doors. Tabs: Steps, Versions. History is a quiet disclosure.
- Read first. The published version is read-only. Edit starts a draft.
- Step cards in an ordered list, with number, kind badge, summary, settings and outgoing paths.
- Actions on each card: Edit, Remove, Move up, Move down, Add after. Add opens a dialog that groups the catalogue by kind.
- Header actions: Save draft, Validate, Preview changes, Publish, Discard draft. Publish uses `ConfirmDialog`.
- Every action is a button. Drag is a shortcut at most, never the only way. Touch uses the move buttons.
- The list is an `<ol>`. Each card is an article with a heading ("Step 3 of 7: Send a message"). Paths are a definition list. A live region announces a move or a removal. Problems appear in `ErrorSummary` and link to the field.
- Compact scale: 12 px card padding, 12/16 body text, 11/14 badges, 24 px icon actions on a fine pointer and 40 px on a coarse pointer.

### First slice and CX journeys

The first slice is the process definition store, the catalogue, the editor page, the agent operations, history and rollback, with the CX journeys step kinds: send, wait, branch, task, split and exit.

CX journeys already runs on Workflow runs (cx PR 862, after Platform #785). The first slice only moves the step kinds onto the catalogue.

CX journeys:

- registers the six step kinds with their settings and validators;
- deletes the step form and its kind match, `split_fields`, the step renumbering code and the `steps` field of `cx.journeys.update`. The Workflow definition operations replace that field;
- keeps the `Step` semantics, the branch and split executors, the enrolment records and the results.

## Rejected alternatives

- **A: the editor edits step data in each Domain and the Domain runs it.** Rejected. Each Domain would build its own drafts, versions, retention, editor and AI operations, and no shared history or rollback would exist. Workflow already owns versioned runs and the vocabulary.
- **Keep process definitions in code.** Rejected by the owner. Users cannot add a wait or a reminder without a release.
- **Edit a published version in place.** Rejected. Runs must stay pinned and history must stay true.
- **A node canvas with free drawing.** Rejected. It is hard with a keyboard, on touch and at the compact scale, and a linear list with named paths carries the same meaning.
- **Store the draft in the browser.** Rejected. The page and AI must share one draft, and a reload must keep it.
- **A second approval queue for AI writes.** Rejected by the owner. The existing AI review card and the editor publish path are enough.
- **Let AI choose any step kind or setting.** Rejected. The schema comes from the catalogue and the validator refuses the rest.

## Consequences

Workflow grows a tenant definition store, a compiler from document to step contracts, a catalogue consumer and a substantial editor. Domains gain one small contract and lose their own authoring. Users gain draft, publish, history and rollback in one place. AI and the page share one draft.

The migration is additive and keeps existing runs. Two definition sources exist while old code-pinned runs live; the legacy table retires when they finish. A tenant that never publishes keeps the code default.

## Revisit when

- Status flows and edges move into the same tenant store.
- A process needs a shape that an ordered list with named paths cannot show.

## Answers proposed, owner to confirm

1. CX journeys already runs on Workflow runs, so the first slice only moves the step kinds onto the catalogue. (proposed, owner to confirm)
2. Status flows and edges join the tenant store in a later record. (proposed, owner to confirm)
3. `workflow.definition.*` holders: `tenant_owner` and the Tenant Admin role; nobody else by default, and a tenant may grant the keys to a custom role. (proposed, owner to confirm)
4. Publish asks for 2FA only when a step kind declares a sensitive effect. (proposed, owner to confirm)
5. Menu home: Administration → Workflow for operators and the Tenant page for tenant-level definitions; one editor, two doors. (proposed, owner to confirm)
