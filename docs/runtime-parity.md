# Runtime smoke and evidence

Bilibi has no unit tests of behaviour, only small ones of pure money and permission rules. Use this checklist to record real app evidence. The walkthrough fixture (`fixtures/walkthrough`) installs into the disposable database. Future fixtures should be versioned when their records or expected behavior change; do not turn these cases into unit tests.

## Isolated setup

1. Create a fresh disposable database for Bilibi. Never point the app at a developer, shared, or production database. Record how the disposable database is isolated and removed.
2. Record the Bilibi commit, fixture version, database identifiers (not credentials), runtime versions, and exact origins. Do not record passwords, cookies, session IDs, or tokens in evidence.
3. Run `python3 scripts/discover-modules.py`, `./bilibi cargo run -p bilibi-web -- migrate`, and `./bilibi cargo run -p bilibi-walkthrough-fixture`. Launch with the isolated database URL and a free local origin and port.
4. Confirm the app is reachable and log in using only the walkthrough fixture accounts.

The walkthrough fixture (`fixtures/walkthrough`) creates tenants 1 and 2, five permission roles plus the operator's Core Administrator (`core_admin`), seven accounts (three linked to Persons; two of those Persons have business affiliations, and the same two accounts hold the explicit desks), 62 tenant 1 companies and one tenant 2 company. Sign-in is by email and the fixture password, with no tenant to choose; re-installing the fixture is idempotent. It is not product data: a real install creates its first operator with `create-owner`. The fixture's password is a fixture credential and must only be used against disposable local databases.

## Browser proof

With a running disposable app at its exact `APP_ORIGIN`, capture each page in desktop and phone mode. Sign in as the fixture account for the role being reviewed; the password is read from the environment, never a command argument. Screenshots and the temporary browser profile stay outside the repository.

```sh
BILIBI_PROOF_PASSWORD=… node scripts/browser-proof.mjs --origin https://task.localhost --email manager@example.test --out "$HOME/browser-proof" /companies /companies/1
```

Use a fresh output directory for each run. Set `WALKTHROUGH_CHROMIUM` if Chromium is not on PATH. Review the summary for sensitive information before sharing. Copy the Markdown summary into the pull request, attach the screenshots, and use each page in both modes against the Page review checklist in `DESIGN.md`. The capture reports console and page errors; it does not perform the checklist. Guard rails requires a filled `## Browser proof` section for page or template changes, or `no visible change: <reason>` in the body.

## Rendered page checks

With a disposable app running at the exact `APP_ORIGIN`, measure each page at desktop width (1280×900) and at phone width (390×844, coarse pointer). Layout warnings are printed and the command still exits 0; a bad invocation or a page that fails to load exits non-zero because nothing was measured. It does not fail a build, and CI does not run it.

```sh
BILIBI_PROOF_PASSWORD=… node scripts/rendered-page-checks.mjs --origin https://task.localhost --email manager@example.test /companies /companies/1
```

Leave out `--email` for a page that needs no sign-in, such as `/login`. The password is read from `BILIBI_PROOF_PASSWORD`, never from an argument. Set `WALKTHROUGH_CHROMIUM` when Chromium is not on PATH.

| Warning | Meaning |
| --- | --- |
| facts | A group shows more than ten facts or at least six dashes above the fold. |
| echo | The header, subtitle or status fact repeats a status, or the first heading repeats the active tab. |
| empty-card | An open secondary card shows an empty state without an action. |
| sideways | The page, main panel or open dialog scrolls sideways. A wide table may still scroll inside the table frame. |
| covered | The middle of a control is covered, so a click or a tap lands on something else. A sticky or fixed bar that clears when the control scrolls into view is left alone. |
| card-tap | Below 640px, a phone card with a related-record pill opens the wrong record: a card with its own record link must open it from its padding, that link and its other cells, and only the pill and its cell open the related record; a card whose one link is the pill opens the pill. |
| card-gap | A card in a page grid adds a top margin to the row gap. Cards that reserve room for a table notch are exempt. |
| cut-off | A stat value overflows its tile. For other text, the check warns when clipping hides words without a tooltip or accessible name. It skips deliberate ellipses in the sidebar, chips, tables, comboboxes and elements with `truncate`. |
| touch | A fine-pointer shared control or phone text button is under 24px; on a coarse pointer, a button, icon button, sort heading, tab, field, choice label, menu row or pager is under 40px; on a coarse pointer or below 640px, a row link or named header icon is under 44px. |
| unnamed | An icon-only button or link has no accessible name and no tooltip. |

## Walkthroughs in CI

Every example under `apps/**/examples` that checks and exits runs, each on its own fresh database: a pull request runs what it can affect plus the smoke set, and every push to `main` and every scheduled run runs them all. The **Walkthroughs** workflow (`.github/workflows/walkthroughs.yml`, stable check `Run the walkthroughs`) does it in three steps.

| Step | Job | What it does |
| --- | --- | --- |
| Select | `Select the walkthroughs` | `scripts/select-walkthroughs.py` picks what the pull request runs, then spreads it over at most six jobs by the build and run times the last `main` run recorded, plus one job for the reports timing proof and one for the mounted group. |
| Build once | `Build the walkthroughs` | Restores `main`'s saved Rust build and builds the app and fixture. The runner uses Cargo's package graph to select warm-up examples that add package coverage beyond those binaries and earlier selections. The job shares compiled crates as an artifact and discards the linked warm-up examples (each is about 170 MB). |
| Run | `Walkthroughs (N of M)`, `Walkthroughs (reports)`, `Walkthroughs (mounted)` | Restores the compiled crates, builds and links the examples it runs, and runs them with `scripts/run-walkthroughs.sh`, six at once. The reports timing proof is the only walkthrough in its job. The mounted group runs one at a time. |

- **Three tiers:** a pull request runs a fraction of the walkthroughs, `main` runs everything every few hours, and the nightly run repeats the full set from a clean database.

| Tier | Trigger | What runs |
| --- | --- | --- |
| Pull request | `pull_request` | The walkthroughs of what it changes plus the smoke set; cosmetic files (CSS, static assets, README.md) run the smoke set alone; any other unmapped or sensitive path keeps the full set |
| Main | Every push to `main` (a newer push cancels the older run), and the scheduled full run every 4 hours | Every walkthrough |
| Nightly | The 19:41 UTC schedule | Every walkthrough, slow ones and benchmarks included, with every database prepared from scratch instead of cloned from a template, on servers and tenants in Kuala Lumpur, where it is already tomorrow |

- **What a pull request runs:** the walkthroughs of the examples and runner lines it changes, plus the smoke set. A walkthrough in the runner's `NIGHTLY` list runs only when the change is under its module folder (see "The nightly schedule" below). See what a change selects with `python3 scripts/select-walkthroughs.py --files <path>…`; it has no base commit to compare, so it counts any change to the runner as running everything.

| The pull request changes only | It runs |
| --- | --- |
| Docs and other files that cannot affect a build (`scripts/compatibility.py`) | Nothing |
| `.github/` other than `walkthroughs.yml` and `actions/`, and the gate scripts the selector names | Nothing |
| Example programs (`examples/<name>.rs` or `examples/<name>/`) | The walkthroughs built from them, plus the smoke set |
| Lines of the runner's `WALKTHROUGHS`, `NOT_RUN` or `KNOWN_FAILURES` lists | The walkthroughs on those lines, plus the smoke set |
| Cosmetic files: CSS, static assets (images, fonts, icons), `README.md`, outside the sensitive areas | The smoke set |
| Any other path the selector cannot map, the sensitive areas (`SENSITIVE`: permissions, tenant isolation, privacy, audit, data, migrations, AI Connect, any `Cargo.toml` or `Cargo.lock`), or `walkthroughs.yml` itself | Every walkthrough, except the `NIGHTLY` ones unless their module changed |
| The signed-in shell's browser code (`apps/base/ui/assets/shell.js`), beside nothing but files the first two rows name | `shell-browser`, plus the smoke set |
| The shell's template (`apps/base/ui/templates/shell.html`), with or without its browser code, beside nothing but files the first two rows name | `shell-browser`, `no-desk` and every walkthrough whose example names an id or `data-role` the template draws, plus the smoke set |

- **The smoke set:** sign-in, a record and permissions, so a cosmetic pull request, or one that changes only examples, still proves the common paths. It is `invitation-sign-in`, `person`, `authz` and `records` (100 s serial on the 2026-12-10 main run), `SMOKE` in `scripts/select-walkthroughs.py`, capped at ten minutes (`SMOKE_SECONDS_CAP`): the selector fails when the recorded times exceed the cap. A known affected set is never cut to fit the cap, because that would drop a proof the change selected; the cap bounds what a cosmetic change runs.

- **The shell's browser smoke:** `bilibi-ui` compiles `shell.js` in, but no server code or mounted page reads it: it changes only what the staff shell does in the browser, and the anonymous public router never loads it. `shell-browser` signs in to the walkthrough fixture in headless Chromium, pins My settings pages, a menu page and a record page, and checks each pinned link's icon, also after a reload. `shell.html` is server-drawn markup other walkthroughs read, so a change to it also runs `no-desk` and the walkthroughs whose example names its ids or `data-role` values as markup (quoted, after `#`, or as an attribute value); the selector reads them from the template. A pure-CSS shell asset would take the `shell.js` path; none exists yet. `scripts/compatibility.py` holds the list (`SHELL_BROWSER_ONLY`), which the Domains selector also reads: a change to nothing but those files skips the Domain jobs and Official compatibility passes. Class strings in `shell.js` also feed the shared stylesheet, so removing a utility's only Platform use there could first fail a Domain CSS check on `main`; this gap is accepted, because Domains use shared components. Shell files changed together with an example, a runner line or anything else a walkthrough can see run everything.
- **Why a sensitive module change runs everything:** modules contribute to each other at runtime (privacy sweepers, Grid sources, setup packs), so neither Cargo's graph nor an example's source says which walkthroughs a change can break. The same holds for the host, the fixture, `Cargo.lock`, the rest of the runner, a helper several examples share and any file the selector does not know. The selector keeps the full set for the areas the walkthrough audit marks must-keep (`SENSITIVE`: permissions, tenant isolation, data, migrations, AI Connect) and runs every other unmapped path in full; only cosmetic files run the smoke set, which `main` covers after merge. Only a run of the full set closes the main alert issue; a hand run of named walkthroughs does not. A new sensitive module is added to `SENSITIVE`; the selector refuses a prefix that no longer exists.
- **Several at once:** `WALKTHROUGH_PARALLEL` sets how many walkthroughs one run of the script runs together (default 1 locally; CI uses 6, and a hand run's `parallel` input changes it). Each has its own database, port and log, and its output is printed in one block when it ends. A walkthrough must not depend on a fixed port or on being alone on the database server. `reports` is the exception, and it has its own job for the reason in the next bullet.
- **Prepared databases:** a walkthrough whose prepare is `migrate`, `seed`, `fixture-seed` or `operator` does not prepare its own database. The run prepares one template per style it uses, with exactly the commands it ran before, and each walkthrough clones it (`CREATE DATABASE … TEMPLATE`). Isolation is unchanged: every walkthrough still has its own database, port, process and scratch folder, dropped when it ends. `NO_TEMPLATE` in the script names the walkthroughs that must prepare their own because they prove migrations, upgrades or restores from an older state.
- **Setup overlaps:** in CI, a walkthrough job starts installing the Rust toolchain, the helper programs and its disposable PostgreSQL before it downloads and restores the shared build, and the run prepares the template databases while it builds and links the examples. The runner waits for each before it uses it.
- **The reports timing proof runs alone:** `reports` proves eight oversight children overlap. Each child's audit insert sleeps 0.3s, the default concurrency is 4, and the eight must finish in under 2.1s, which is two waves plus the queries. Eight in a row is 2.4s before those queries. The bound fails when the job's Postgres is busy with a long neighbour: the AI bot chat change packed `reports` beside `bulk-import`, that import held the server for the whole job, and the proof took 2.66s, then 2.73s, then 3.05s, with every child still ok. A new walkthrough changes the greedy packing, so which neighbour lands there is not stable. `reports` is its own job, `Walkthroughs (reports)`, outside the six, the same way the mounted group is. The bound stays 2.1s. Locally the script still runs it beside whatever else you name.
- **The nightly schedule:** the runner's `NIGHTLY` list holds the slowest, highest-blast-radius walkthroughs (`bulk-update`, `bulk-import`, `privacy-failures`, `two-doors`, `legacy-recovery`, `document-expiry-retention`) and the `document-latency` benchmark, which has no pass/fail bound. A pull request runs one only when it changes a file under that walkthrough's module folder, so `apps/base/bulk_data/src` still runs both bulk ones while a change elsewhere does not. Every push to `main`, every scheduled run, a tag, and a hand run run them all. The nightly `Walkthroughs` run at 19:41 UTC also sets `WALKTHROUGH_NO_TEMPLATES`, so every walkthrough prepares its own database and the migrations run from a clean one instead of cloning a template. It sets `WALKTHROUGH_ZONE=Asia/Kuala_Lumpur` too: the process, its databases and the fixture's tenants are in that zone, and at 19:41 UTC the date there is one ahead, so a date read from the UTC day fails ([Company days](../apps/base/datetime/README.md#company-days)). Every other run is in UTC. The list is in `scripts/run-walkthroughs.sh`, and `scripts/select-walkthroughs.py` reads it and knows the nightly cron.
- **A failed run on main:** the `Alert on main` job lists the pull requests merged since the last green `main` run in the run summary and in the issue `Walkthroughs failed on main` (opened, or commented on when it is already open), and closes that issue after the next green run. It runs after every `main` run, push or scheduled, and never on a pull request, so a failure names the changes that could have caused it.
- **Fixture-only examples:** an example that only inserts a fixed ledger for a page to show is `NOT_RUN`, with the reason: the two audit ledger fixtures (`actions-fixture`, `mutations-fixture`) are run by hand and then read on `/audit/actions` and `/audit/mutations`, as `apps/base/audit_views/README.md` says. They prove nothing by themselves, so a pull request does not run them.

- **Small tests:** the job that builds the app also runs every small test of a money or permission rule (`scripts/check.py test`), which takes seconds there.
- **Run them yourself:** `DATABASE_URL=postgres://…/postgres scripts/run-walkthroughs.sh [name…]`, with a role that may create databases. The script's header lists the programs some walkthroughs call (Chromium, qpdf, pdftotext, node, the language model).
- **Add an example:** add its line to `WALKTHROUGHS` in that script (the database it starts from, its environment, its steps). One that cannot run unattended (it only serves a page for a browser, or needs something a person supplies) goes in `NOT_RUN` with the reason. The check fails while an example is in neither list.
- **Mounted compositions:** the `mounted` group (events, ports, watchers, session-ended) mounts a reference container from `fixtures/containers` under `apps/domains`, rebuilds without `--locked`, runs and unmounts. Its steps `@mount:`, `@unmount:`, `@expect:` and `@absent:` are described in the script's header. It runs in the `Walkthroughs (mounted)` job on a GitHub-hosted runner like the other jobs, for fork pull requests too: the runner is disposable and the repository is public. Locally, run `WALKTHROUGH_GROUP=mounted scripts/run-walkthroughs.sh` in a checkout with nothing mounted and no tracked change: it refuses otherwise, and `scripts/run-walkthroughs.sh --unmount` removes any fixture container a killed run left.
- **A failure is real:** a walkthrough that fails on `main` gets an issue and a line in the script's `KNOWN_FAILURES` (`name|issue`). It still runs: while it fails it is reported with a warning and does not fail the check; once it passes the check fails with "remove it from the known list", so the change that fixes it deletes its line. An unlisted failure fails the check. Never add a line to get a pull request through.
- **Another revision:** start the workflow by hand with `ref` to run the current script against the chosen checkout. The script uses `cargo build` from PATH if that checkout predates `./bilibi cargo`. Use `extra` to register any new examples in the chosen checkout, `only` to run some walkthroughs, and `parallel` to change how many run at once.

## CI build cache

Each Rust job restores the newest Rust build `main` saved for its kind (`check`, `walkthroughs`, `domains-check-<mount>`, `domains-release`, `domains-release-finance`, `domains-lint`) and recompiles only the crates the change reaches.

- **Restore and save:** `.github/actions/rust-cache-restore` and `rust-cache-save`. Pull requests restore `main`'s build and never save one, so the repository's 10 GB of caches hold one build per kind.
- **Older builds:** on a push to `main`, each saving workflow's `Drop older Rust builds` job runs after the build jobs and keeps only the newest saved build of each kind. Only that job holds `actions: write`; it checks out `scripts/rust-cache.py` alone and builds nothing. Jobs that compile code never hold write permissions. `release.yml` allows `actions: write` to the Domains workflow it calls only so that this job can be declared there; it does not run for a tag.
- **Fresh crates:** Cargo compares source and output modification times, and a checkout dates every file now. `scripts/rust-cache.py settle` dates each tracked file in the Platform and in any mounted Domain or Extension long ago and each file changed since the saved build's commit now (for a deleted file, the nearest folder still there), so unchanged crates stay compiled. When the build was compiled from the checked-out commit, as in the walkthrough jobs, it also dates the Git ref files `apps/web/build.rs` watches, so the host stays compiled.
- **No missed release builds:** each release cache (`domains-release`, `domains-release-finance`) is saved only by its saver row and only after the gates pass, its key ends in the commit so concurrent `main` runs never reserve the same one, and the cleanup (which also runs when another Domain row failed) keeps one build per kind to stay under the 10 GB cap.
- **Weekly fresh start:** a saved build only grows (output for old dependency versions stays in it), so its key holds the ISO week. A push to `main` restores only this week's build, so the first one of a week builds from empty. Every other run falls back to the newest build of any week for its kind. The cleanup deletes that kind's older builds, whatever their week.
- **The stylesheet:** every job builds it once and passes it as `BILIBI_DEV_CSS`. Without that, `bilibi-ui` rebuilds it and recompiles, with every crate that uses it, whenever any file under `apps` changes. `./bilibi start` is the exception: it serves the stylesheet and scripts from `.local/dev/assets` on disk, so a style edit needs no Rust rebuild.
- **Domains:** a pull request's check build restores the build `main` saved for its own mount. Pull requests run no release build; Finance has its own saved release build (`domains-release-finance`) because its crate graph otherwise recompiles ~128 crates on every push, while the remaining mounts share `domains-release` to stay under the 10 GB cap. On a push to `main` the rows that share it start after the row that saves it and wait for no other row (`domain-shared` and `domain-after` in `domains.yml`), restore the build of the same commit and compile their own mount, not the Platform crates again. Only Finance has a lint job, which runs on pull requests too and has its own saved build.

## Smoke checks

Use `chrome-devtools-axi` with `CHROME_DEVTOOLS_AXI_SESSION` set to a session name of your own on every invocation, so you do not share the default browser session. Record the viewport size, device scale factor, browser zoom, locale, timezone, color scheme, account/tenant, and browser version. Wait for fonts and loading indicators before capture. Run the cases where the behavior exists; mark behavior that is not built yet as a gap instead of skipping it silently.

For every case, capture the initial state and the listed interactions, including browser Back and reload when applicable. Keep masks limited to documented volatile timestamps or cursors. Also check focus, scroll position, draft preservation, URL state, browser console, network responses, and relevant server output. Screenshots alone do not establish authorization, persistence, or audit behavior.

## Run evidence record

Copy this section into a dated evidence file outside the source tree for each run. Keep screenshots and bounded database evidence beside that record.

```text
Fixture: walkthrough
Run date/time (UTC):
Bilibi commit:
Browser and versions:
Viewport / scale / zoom / locale / timezone / theme:
Bilibi origin:
Isolated database setup and cleanup:
Accounts and permission states exercised:

Case and interaction step:
  Result (pass / fail / gap / not run):
  Screenshot paths:
  URL and browser Back/reload result:
  Focus/draft/scroll/frame observations:
  Console/network/server evidence:
  Authorization/persistence/audit evidence:
  Follow-up slice:
```

## Common misses

- Validation rules run in a fixed order and report only the first failing rule.
- Refusal and error texts are the exact words shown to the user (for example "The file's type could not be recognised."), not an error's `Display` text.
- A refused confirm keeps the dialog open next to the flash.
- A save uses the record the page showed, so a stale record gets the owner's refusal.
- After a recorded change the page reads its data again.

## Required checks for each implementation slice

Run the [Platform checks](../README.md#checks).

Then run the affected route or interaction in the app and attach the relevant evidence record. `cargo check`/Clippy and screenshots complement each other; neither replaces the live behavior check. Do not add Rust, browser-hook, or Python unit tests of behaviour.

For two-session or stateful behavior, record both actors and sequence: conflicting saves, permission/session revocation, archived writes, cross-tenant reads, audit rollback, job retry/restart, duplicate schedule claim, workflow replay, and token replay. Capture only bounded, redacted database evidence that demonstrates the claimed result.

Page routing, access, framing and download cases are in the [module registry's runtime checks](../apps/base/module_registry/README.md#runtime-checks).
