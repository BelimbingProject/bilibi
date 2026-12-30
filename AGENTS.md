# Bilibi agent guidelines

Read this file and `DESIGN.md` (UI design) before changing code, templates, migrations, assets or docs. Architecture is in `docs/architecture/README.md`. Decisions that shape it are records in `docs/architecture/decisions/`; read the index before changing a convention they cover.

- **Belimbing** (<https://github.com/BelimbingProject/belimbing>) is the reference for business meaning, not for Laravel details.
- Bilibi creates a fresh schema. It does not adopt a Belimbing database.

The GitHub organization is **BelimbingProject**, renamed from **BelimbingApp** in November 2026. The old organization name is not ours, so never trust it. Official repositories: [`bilibi`](https://github.com/BelimbingProject/bilibi), [`bilibi-app-maker`](https://github.com/BelimbingProject/bilibi-app-maker), [`bilibi-dom-finance`](https://github.com/BelimbingProject/bilibi-dom-finance), [`bilibi-dom-commerce`](https://github.com/BelimbingProject/bilibi-dom-commerce), [`bilibi-dom-people`](https://github.com/BelimbingProject/bilibi-dom-people), [`bilibi-dom-people-connector`](https://github.com/BelimbingProject/bilibi-dom-people-connector), [`bilibi-dom-factory`](https://github.com/BelimbingProject/bilibi-dom-factory), and [`bilibi-dom-supply-chain`](https://github.com/BelimbingProject/bilibi-dom-supply-chain).

Folder guides hold the mistakes that recur in that folder. Open the one you are about to work in:

- `apps/AGENTS.md`: authorization, actor, clocks and routes in any module
- `apps/base/ui/AGENTS.md`: shared components, forms, lists, shell, live pages
- `apps/base/media/AGENTS.md`: uploads, private files, attachments
- `apps/base/dashboard/AGENTS.md`: dashboard panels
- `apps/domains/AGENTS.md`, `apps/extensions/AGENTS.md`: mounting Domains and Extensions

Before writing a small helper, read `apps/base/HELPERS.md`.

Authoritative contracts (point to them, do not copy them): `apps/base/module_registry/README.md` (descriptors, contributions, boot validation), `apps/web/README.md` (routes, downloads, access, agent edge), `apps/base/database/README.md` and `apps/base/audit/README.md` (writes and audit), `docs/live-pages.md` and `docs/inline-editing.md`, and the README of the module you edit.

## Principles

- **Cessante ratione legis, cessat ipsa lex:** "When the reason for a rule ceases, the rule itself ceases." Every rule states its reason. When the reason no longer holds, propose changing or removing the rule instead of following it, after first checking why it was made.
- **Records are a reference, not law.** Follow a decision record by default, and when the record is wrong or out of date propose the change, then amend the record or supersede the record in the same pull request and say why, so a stale record does not block a better design or a better user experience, and the owner decides ([Records are a reference, not law](docs/architecture/decisions/README.md#records-are-a-reference-not-law)).
- **Production grade, no demo mode.** No demo seeds, fake data paths or feature flags for hypotheticals. Examples and walkthroughs install `fixtures/walkthrough` into a disposable database.
- **Deep modules.** One small facade per module; the crate root exports the facade, its service ID and its public types, everything else is private (`mod`, not `pub mod`). Do not widen a surface to reach a helper. Narrow existing extra `pub mod`s when you touch them.
- **Clean breaks, no shims.** When you rename, move or narrow something, move every caller in the same change (with companion PRs) instead of leaving aliases, re-exports, wrappers or deprecated copies of the old form. Record the old -> new mapping in the PR's upgrade notes for code outside the catalogue. This holds while breaking changes are cheap (Bilibi pre-1.0, few consumers); revisit when they become too costly.
- **Do not break Domains without need.** When you change something an official Domain or Extension uses, prefer a change that does not break it: each break costs every Domain a companion PR. Break it only for a reason, and state that reason in the upgrade notes.
- **Bilibi has production data (the trial site is production).** Every upgrade must keep the data an installed site holds, so a schema change ships a migration that converts existing rows and never drops or resets real data. Code still makes clean breaks, with no old APIs, columns or code paths kept alive for compatibility unless a real outside user depends on them. Development and walkthrough databases stay disposable.
- **Configurable.** A value an operator could reasonably set is a setting, not a constant or an environment-only value; its human interface follows [ADR 33](docs/architecture/decisions/33-pages-for-business-actions-and-customisations.md). Secrets are encrypted, never shown back, never logged.

## Productivity and joy are held as strictly as security

A friction defect is a defect of the same class as a security defect.

- **Blocks a merge:** a change that adds a step, prompt, approval, permission grant, confirmation, off-by-default switch or dead end (a refusal with no next action) without passing the test below. So does a refusal, gate, check or confirmation that stops no real security, money or data-loss risk, even one that names a next action.
- **Test:** ask a person only for a real decision: spending money, sending or writing something outside Bilibi, a loss that cannot be undone, opening another party's data, or raising what a person or an AI connection may do. Everything else works by default and can be switched off. Never ask twice for the same decision: installing a module is the decision for what the module declares. Sign-in and the existing 2FA on protected actions stay.
- **Burden of proof:** whoever adds or keeps a step states what harm it prevents, to whom, and why a default with an off switch or undo is not enough. "More secure" alone is not a reason.
- **Design counts too:** a page that departs from the shared components or `DESIGN.md`, is inconsistent with its neighbours, or is ugly (cluttered, misaligned, noisy, hard to scan) blocks a merge like a friction defect. Whoever changes a page views it rendered on desktop and phone beside the closest existing pages, and the reviewer judges screenshots, not only code.
- **No AI-speak:** interface text that breaks the copy rules in [Writing and tone](DESIGN.md#writing-and-tone) blocks a merge.
- **Watch:** report every friction you see, even outside your task, ranked, as you would a security issue.

## Modules and dependencies

- **Register, do not list.** A module submits one `bilibi_module_registry::Module` descriptor and `Contribution::new` entries (routes, menu, settings, capabilities, agent operations, ports, …) with `inventory`. The host keeps no module, route or migration list.
- Keep `Cargo.toml` edges and descriptor `dependencies` equal. Declare a dependency as `x.workspace = true` after adding it to `[workspace.dependencies]`. Never turn on a shared crate's features from one module: Cargo unifies them across the workspace.
- Run `python3 scripts/discover-modules.py` after adding, removing or moving a module, Domain or Extension. Never edit its generated files, and never commit a mounted composition or its `Cargo.lock` entries to the Platform. Use `./bilibi start` to try a Platform clone and `./bilibi add <component>` for official mounts (README quick start); use `./bilibi new <name>` to keep its published source composition in a sibling application repository (`docs/application-workspaces.md`).
- **No dependencies between Domains.** Cross-domain flows use Base events (`apps/base/events/README.md`). Within one Domain, edges are minimal, declared, acyclic, and only where the design needs the edge. Optional calls into an unmounted module go through `base/ports`.
- Domain and Extension code uses meta-terms (material, resource, operation, role). Industry and product names are configuration data, never identifiers, including agent operation keys. One exception: an Extension that adapts a single vendor's system (a phone system, a messaging provider) may use that vendor's name in its ID, crates and code; the Domain ports it implements stay vendor-neutral.
- A Platform change that breaks an official Domain or Extension (listed in `catalogue.json`) includes a companion PR in that repository, linked from the Platform PR; ones outside the catalogue are not changed from a Platform task. Keep companions green and merge together; see `docs/versions.md#platform-changes-and-companion-prs` for CI branch selection.
- Every pull request fills in `Upgrade notes for agents` (what a Domain or Extension owner must change, or `None`). A Platform release gathers those notes into `docs/upgrade-notes/vX.Y.Z.md` and the GitHub release (`docs/versions.md`).
- Identify yourself on every pull request and issue you open with an `Agents:` line in the self-reporting format; see [CONTRIBUTING.md](CONTRIBUTING.md#ai-agents) for details.

## Data, tenancy, audit, security

- **Tenant scope.** Tenant-owned reads and writes take a sealed `bilibi_tenancy::Scope`, never a raw tenant, actor or party ID. Derive tenant and actor from the session. Every SQL statement binds its data and carries its tenant predicate.
- **Writes go through `MutationBoundary`**, returning every affected record as a `Change`. Never insert audit rows, open an inner transaction or publish notifications by hand.
- **Authorization.** Capabilities are declared in the module's vocabulary contribution; an unknown key fails closed; direct denies win. The owner rechecks inside its mutation transaction.
- **Migrations** are embedded in the owning module, ID `<layer>-<module>-NNN-<slug>` (mounted: `<name>-<module>-NNN-<slug>`, where `<name>` is the Domain or Extension). Never edit an applied migration. Nothing migrates or seeds on boot.
- **Use the platform, do not hand-roll:** before designing any feature, read `apps/base/CAPABILITIES.md` (approvals, history, notifications, files, jobs, schedules, settings, time and the rest of Base) and build on the module it names; store time in UTC.
- **Agents.** Expose an operation with an `agent_api` contribution that calls your facade with the scope it receives. No endpoint per module.
- Askama escapes by default: keep `|safe` inside the shared macros, never `Html::raw` on request data. Never build identifiers or SQL fragments from request input.
- Never commit or log secrets, session IDs or tokens, including in fixtures and evidence.

## UI

`DESIGN.md` is the design source; run its Page review checklist on every page you change. Its Joy bar says when a feature is done: a first-time person or their AI finishes the real task faster than with a spreadsheet. Interface copy follows its Writing and tone section. The words are [`docs/GLOSSARY.md`](docs/GLOSSARY.md). `apps/base/ui/AGENTS.md` holds the recurring mistakes.

- Use the shared Askama macros and typed models of `base/ui` for every page element. No hand-written markup or copied classes.
- Every list uses `FlexTable` on `ListState`, never the plain `Table`.
- Records read first and edit in place; no separate Edit page. Use `ConfirmDialog`, never `window.confirm`.
- A Domain or Extension owns no CSS or JavaScript. Run `./scripts/build-assets.sh --check` after changing templates, classes or assets.

## Checks

Behaviour is proved by running Bilibi: the app and the walkthroughs. The only unit tests are **small tests of pure money and permission rules**, because one slip there costs money or opens a record, and with no database, network or UI they catch it in seconds: `#[test]` functions in `#[cfg(test)] mod tests` at the end of the rule's own file. Change such a rule and its test together. Do not write tests of anything else.

```sh
./bilibi check
```

It checks what is mounted, and the Platform when nothing is or the Platform has its own changes, and fails on what your change adds, not on old problems. `./bilibi check rules` is the quick part.

- Then run the app (`./bilibi start`) and use the change. Capture page evidence with `node scripts/browser-proof.mjs` as described in `docs/runtime-parity.md`.
- Stop only a server you started, by its process ID; never by name (`pkill`, `killall`, `pgrep -x`), which also kills the developer's running app.
- `APP_ORIGIN` must equal the exact address you browse, or sign-in loops.
- A change to a page, template or live behaviour is done only after you have used it in the browser at the exact `APP_ORIGIN`. Proof from rendered HTML alone is not done; if the browser cannot be used, report that you are blocked. A docs-only or non-UI change needs only the check above, with no app run.
- CI also runs `./scripts/build-assets.sh --check`; a push to `main` and a tag add `cargo build --workspace --release --locked --exclude bilibi-walkthrough-fixture`, which a pull request skips because clippy already compiles every target. A pull request that cannot affect the build still runs the CSS check and passes the rest without compiling; see `docs/domain-ci/README.md`.

## Docs

- A module's contract lives in its `README.md`; cross-cutting contracts in `docs/`. Keep README and `DESIGN.md` true.
- Human-facing docs are scan-first: a one-line answer per section, short headings, bullets, tables. This file and the folder guides keep their own style.
- Markdown prose is one paragraph per line; do not hard-wrap.

## Maintaining this file

Keep only knowledge useful to almost every agent session that an agent would otherwise get wrong. Do not repeat what the codebase shows; point to the authoritative file. Prefer pruning over appending.
