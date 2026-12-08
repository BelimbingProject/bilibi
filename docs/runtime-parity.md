# Runtime smoke and evidence

Bilibi has no unit tests. Use this checklist to record real app evidence. The walkthrough fixture (`fixtures/walkthrough`) installs into the disposable database. Future fixtures should be versioned when their records or expected behavior change; do not turn these cases into unit tests.

## Isolated setup

1. Create a fresh disposable database for Bilibi. Never point the app at a developer, shared, or production database. Record how the disposable database is isolated and removed.
2. Record the Bilibi commit, fixture version, database identifiers (not credentials), runtime versions, and exact origins. Do not record passwords, cookies, session IDs, or tokens in evidence.
3. Run `python3 scripts/discover-modules.py`, `./bilibi cargo run -p bilibi-web -- migrate`, and `./bilibi cargo run -p bilibi-walkthrough-fixture`. Launch with the isolated database URL and a free local origin and port.
4. Confirm the app is reachable and log in using only the walkthrough fixture accounts.

The walkthrough fixture (`fixtures/walkthrough`) creates tenants 1 and 2, five permission roles plus the operator's Core Administrator (`core_admin`), seven accounts (three linked to Persons; two of those Persons have business affiliations and explicit desks), 62 tenant 1 companies and one tenant 2 company. Sign-in is by email and the fixture password, with no tenant to choose; re-installing the fixture is idempotent. It is not product data: a real install creates its first operator with `create-owner`. The fixture's password is a fixture credential and must only be used against disposable local databases.

## Walkthroughs in CI

Every example under `apps/**/examples` that checks and exits runs, each on its own fresh database: on each pull request that can affect it, and on every push to `main`. The **Walkthroughs** workflow (`.github/workflows/walkthroughs.yml`, stable check `Run the walkthroughs`) does it in three steps.

| Step | Job | What it does |
| --- | --- | --- |
| Select | `Select the walkthroughs` | `scripts/select-walkthroughs.py` picks what the change can affect, then spreads it over at most nine jobs by the build and run times the last `main` run recorded, plus one for the mounted group. |
| Build once | `Build the walkthroughs` | Compiles the app, the fixture and each module's dependencies once, from `main`'s saved Rust build, and shares every compiled crate with the walkthrough jobs as an artifact. Linked examples are not shared (each is about 170 MB). |
| Run | `Walkthroughs (N of M)`, `Walkthroughs (mounted)` | Restores the compiled crates, compiles and links only its own examples, and runs them with `scripts/run-walkthroughs.sh`. |

- **What a pull request runs:** a walkthrough runs when its module, or a crate its example source names (`bilibi_<crate>`, `bilibi_base::<module>`, `bilibi_core::<module>`, or the owner of a file it includes), changed or depends on a changed crate; when a changed crate, or one depending on it, depends on its business module (Core, Domain or Extension, not Base) and so can extend it at runtime (Affiliation adds the Grid path Person's search reads); when its example changed; or when its line in the runner changed. Any module change (a package under `apps/base`, `apps/core`, or a mounted Domain or Extension) also runs the walkthroughs that check every module's contributions, and every walkthrough that drives the composed app, because it reaches modules by URL or operation key without naming their crates: those under `apps/web` (all but the mounted group), and any example that takes the app's router or agent operation registry. Everything runs for a change to the host (`apps/web`), the walkthrough fixture, a shared crate in `Cargo.lock`, the runner itself or a file the selector does not classify. Docs-only changes run nothing. See what a change selects with `python3 scripts/select-walkthroughs.py --files <path>…`; it has no base commit to compare, so it counts any change to `Cargo.lock` or the runner as running everything.
- **Why not Cargo's graph:** every example dev-depends on `bilibi-web`, so Cargo says every walkthrough depends on every crate. The selector reads each example's source instead. A rare effect it cannot see (a contribution into a Base module, or from a module with no dependency path to the walkthrough's) is first caught by the full run on `main`.

- **Run them yourself:** `DATABASE_URL=postgres://…/postgres scripts/run-walkthroughs.sh [name…]`, with a role that may create databases. The script's header lists the programs some walkthroughs call (Chromium, qpdf, pdftotext, node, the language model).
- **Add an example:** add its line to `WALKTHROUGHS` in that script (the database it starts from, its environment, its steps). One that cannot run unattended (it only serves a page for a browser, or needs something a person supplies) goes in `NOT_RUN` with the reason. The check fails while an example is in neither list.
- **Mounted compositions:** the `mounted` group (events, ports, watchers, session-ended) mounts a reference container from `fixtures/containers` under `apps/domains`, rebuilds without `--locked`, runs and unmounts. Its steps `@mount:`, `@unmount:`, `@expect:` and `@absent:` are described in the script's header. It runs in the `Walkthroughs (mounted)` job on a GitHub-hosted runner like the other jobs, for fork pull requests too: the runner is disposable and the repository is public. Locally, run `WALKTHROUGH_GROUP=mounted scripts/run-walkthroughs.sh` in a checkout with nothing mounted and no tracked change: it refuses otherwise, and `scripts/run-walkthroughs.sh --unmount` removes any fixture container a killed run left.
- **A failure is real:** a walkthrough that fails on `main` gets an issue and a line in the script's `KNOWN_FAILURES` (`name|issue`). It still runs: while it fails it is reported with a warning and does not fail the check; once it passes the check fails with "remove it from the known list", so the change that fixes it deletes its line. An unlisted failure fails the check. Never add a line to get a pull request through.
- **Another revision:** start the workflow by hand with `ref` to run the current script against the chosen checkout. The script uses `cargo build` from PATH if that checkout predates `./bilibi cargo`. Use `extra` to register any new examples in the chosen checkout, and `only` to run some walkthroughs.

## CI build cache

Each Rust job restores the newest Rust build `main` saved for its kind (`check`, `walkthroughs`, `domains-check-<mount>`, `domains-release`, `domains-lint`) and recompiles only the crates the change reaches.

- **Restore and save:** `.github/actions/rust-cache-restore` and `rust-cache-save`. Pull requests restore `main`'s build and never save one, so the repository's 10 GB of caches hold one build per kind: after a push to `main` saves a build, the same step deletes that kind's older ones. The jobs that save have `actions: write` for this, and `release.yml` grants it to the Domains workflow it calls.
- **Fresh crates:** Cargo compares source and output modification times, and a checkout dates every file now. `scripts/rust-cache.py settle` dates each tracked file long ago and each file changed since the saved build's commit now (for a deleted file, the nearest folder still there), so unchanged crates stay compiled. When the build was compiled from the checked-out commit, as in the walkthrough jobs, it also dates the Git ref files `apps/web/build.rs` watches, so the host stays compiled.
- **Weekly fresh start:** a saved build only grows (output for old dependency versions stays in it), so its key holds the ISO week. A push to `main` restores only this week's build, so the first one of a week builds from empty. Every other run falls back to the newest build of any week for its kind, and a Domain check row then to another mount's. A save deletes that kind's older builds, whatever their week.
- **The stylesheet:** every job builds it once and passes it as `BILIBI_DEV_CSS`, as `./bilibi` does. Without that, `bilibi-ui` rebuilds it and recompiles, with every crate that uses it, whenever any file under `apps` changes.
- **Domains:** a pull request's check build restores the build `main` saved for its own mount. Pull requests run no release build; release builds share one saved build across mounts, because one per mount would not fit the 10 GB. Only Finance has a lint job, which runs on pull requests too and has its own saved build.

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

Then run the affected route or interaction in the app and attach the relevant evidence record. `cargo check`/Clippy and screenshots complement each other; neither replaces the live behavior check. Do not run `cargo test` or add Rust, browser-hook, or Python unit tests.

For two-session or stateful behavior, record both actors and sequence: conflicting saves, permission/session revocation, archived writes, cross-tenant reads, audit rollback, job retry/restart, duplicate schedule claim, workflow replay, and token replay. Capture only bounded, redacted database evidence that demonstrates the claimed result.

Page routing, access, framing and download cases are in the [module registry's runtime checks](../apps/base/module_registry/README.md#runtime-checks).
