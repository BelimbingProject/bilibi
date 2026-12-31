# Domain CI

Every Domain or Extension repository runs the Platform's gates with itself mounted; the Platform runs the same gates with every official Domain and Extension in `catalogue.json` mounted separately when a pull request declares `Breaking: yes`, and on `main`.

| Where | Workflow | Platform | Domain or Extension |
| --- | --- | --- | --- |
| Domain or Extension repository | `ci.yml` here, copied to `.github/workflows/ci.yml`; it calls the shared [`domain.yml`](../../.github/workflows/domain.yml) on `main` | pinned in `.github/bilibi-revision` | the change |
| Domain or Extension repository | `platform-reuse.yml` here, copied unchanged to `.github/workflows/platform-reuse.yml` | `main` (the reuse rules only) | the change |
| Domain or Extension repository | `interface-copy.yml` here, copied unchanged to `.github/workflows/interface-copy.yml` | `main` (the copy check only) | the change |
| Bilibi | `.github/workflows/domains.yml` (stable check `Official compatibility`) | the change | selected `main`, companion branch, or release commit |

- **The copied `ci.yml` only says what to mount.** The steps are in the shared `domain.yml`, so a fix to them reaches every repository without a copy. Gates belong in `scripts/domain-ci.sh`, which each repository runs at its pinned Platform revision.

| `with:` input | Use it to |
| --- | --- |
| `container_id` | Name the folder this repository mounts as (required) |
| `container_role` | Say `extensions` for an Extension |
| `beside` | Mount official containers next to yours, as `domains/people` |
| `build_args` | Build your own proof binaries with the app |
| `after` | Run them after the gates; binaries are in `$BILIBI_BUILD_DIR` |

- Both workflows call `scripts/domain-ci.sh`. Each phase checks module discovery and CSS compilation and coverage (the stylesheet it builds is compiled in through `BILIBI_DEV_CSS`, as `./bilibi` does), then resolves and pins `Cargo.lock`. `DOMAIN_CI_PHASE=lint` runs the [source rules](#what-the-check-refuses), fmt and Clippy (`-D warnings`) without PostgreSQL; when a mounted container provides `fixtures/walkthrough/Cargo.toml`, the lint phase also format-checks and Clippy-checks that walkthrough workspace (`--locked` when it carries its own `Cargo.lock`, otherwise seeded from the composed `Cargo.lock` against the Platform pin) without running the walkthroughs against PostgreSQL. `DOMAIN_CI_PHASE=build` builds the binary, runs the [small tests](#small-tests), migrates a fresh database, applies production seeds, boots the app, loads `GET /` and runs the [page budget](#page-budget). The default `all` phase combines lint and build. Set `DATABASE_URL` to an empty PostgreSQL 18 database for `all` or `build`.
- `DOMAIN_CI_BUILD=release` is the script default and builds the composed release `bilibi-web` (`cargo build --release --locked -p bilibi-web`), skipping disposable walkthrough fixtures that Clippy (`--all-targets`) already checked. `DOMAIN_CI_BUILD=check` builds the composed debug `bilibi-web` for the boot check.
- To build mounted proof binaries together with the app, pass Cargo package and binary selectors as arguments, for example `./scripts/domain-ci.sh -p my-fixture --bin my-proof`. The script always selects `bilibi-web`; the proof binaries use the same profile and target directory. With no arguments the build is unchanged.
- For Platform compatibility, each affected pull request uses a debug build. A push to `main` uses a locked release build and also runs a debug build to warm the cache for pull requests; on `main`, each non-Finance mount pins its commit once in catalogue selection so the debug row runs the combined lint and debug boot gates (`all`) and the release row runs only the release build and boot gates (`build`) without repeating fmt and Clippy. The release rows that share one saved build start after the row that saves it and compile only their own mount; they still run when that row fails. Manual runs and calls from the Release workflow use the locked release build. A newer push to `main` cancels the older push run, so waiting runs do not hold the runners pull requests need; pull request, scheduled, manual and release runs finish.
- For a Bilibi pull request, each mounted job brings the GitHub merge ref up to the Platform base to pick up changes since the pull request was last updated (`scripts/merge-live-base.sh`). Combined jobs fetch the live base tip. Finance jobs use the [base commit selected for the run](#finance-compatibility). A conflict asks the author to update the branch. Catalogue selection and every required mounted job must pass for **Official compatibility** to pass.
- A Bilibi pull request declares `Breaking: no` or `Breaking: yes` in its body. `Breaking: no` passes **Official compatibility** without mounting, whatever it changes: a non-breaking Platform change is never checked against a Domain or Extension. `Breaking: yes` needs a `Bilibi-Companion:` branch for every official entry and mounts each one; a change whose files cannot affect a mount is still skipped. The paths are in [`docs/versions.md`](../versions.md#tested-sets), and companion branches in [Platform changes and companion PRs](../versions.md#platform-changes-and-companion-prs). The nightly run on `main` runs at 18:47 UTC in `Asia/Kuala_Lumpur` (where it is already tomorrow) and reports drift without blocking a pull request.
- If a Platform change breaks an official Domain or Extension, follow the [companion-PR convention](../versions.md#platform-changes-and-companion-prs). Keep every entry required. The Connector pull request can also use `Bilibi-Companion: domains/people=<branch>` for its check with People mounted. Pushes and release tags use People `main`.
- See [tested-set recording](../versions.md#tested-sets) for manual and Release workflow runs.
- A Domain or Extension tag `vX.Y.Z` runs these gates. Bilibi's daily Catalogue workflow then lists the release when the `Mounted in Bilibi` check passed on the tagged commit; the repository needs no secret and opens no pull request. Write `.github/bilibi-platform` (one line, for example `>=0.1.0, <0.2.0`) only when the Platform requirement changes. A repository that is not in the catalogue is never listed. Keep the calling job named `Mounted in Bilibi`: GitHub reports it as `Mounted in Bilibi / Gates`, and the Catalogue workflow looks for that check.
- **Platform reuse** flags added code that looks like what a Base module already does (an approvals table, an HTTP client crate, local time, a timer loop; rules in `scripts/platform-reuse.toml`). It fails until the pull request body says, under `## Platform reuse`, one line per flagged rule: `<id>: uses <base module> (how)` or `<id>: no fit: <reason>`. It reads the script and rules from Bilibi `main`, so a new rule reaches every repository without a copy; the Platform runs the same check in `.github/workflows/platform-reuse.yml`. Map of Base: [`apps/base/CAPABILITIES.md`](../../apps/base/CAPABILITIES.md).
- **Interface copy** warns on added lines whose user-facing text looks like AI-speak, jargon, glossary synonyms, US spelling, Title Case, dotted internal keys or hand-typed permission refusals (`scripts/interface-copy.py --warn-only`). It reads the script from Bilibi `main` and exits 0 while rolling out across Domains and Extensions; answer warnings under `## Interface copy` in the pull request body. The Platform runs the same script in `.github/workflows/guard-rails.yml` (failing on newly added hand-typed `"You do not have permission"` strings).

## What the check refuses

**`./bilibi check` in the Platform clone where your Domain or Extension is mounted runs the same checks as CI, except the build and boot.** It runs only the [small tests](#small-tests) of the crates you changed. `./bilibi check rules` is the quick part. If you also changed the Platform in that clone, its own source rules run too.

A source rule fails only on a problem your change adds. Old problems are counted in the output and the job summary, and `./bilibi check rules --all` lists them.

| Rule | What to do instead |
| --- | --- |
| A module crate without the Platform's lints | Add `[lints]` with `workspace = true` to its `Cargo.toml` |
| `#[allow]` or unsafe code in a crate without the lints | `#[expect(<lint>, reason = "<why>")]`, and no unsafe code |
| A test that waits, or reaches a database, the network, files or the UI | A walkthrough; see [Small tests](#small-tests) |
| `window.confirm`, a rendered `TODO(copy)` or a skipped form read | `ConfirmDialog`, the real sentence, `.map_err(Error::refused)?` |
| A list that does not name its table | `// columns: NAME`, or `// no table: <reason>` ([table columns](../../apps/base/table_columns/README.md#checks)) |
| A page template with its own vertical gap | `page`, `stack`, `card` or `form` ([Spacing](../../DESIGN.md#spacing)) |
| Money rounded outside the shared rule | `bilibi_locale::round_money` or `bilibi_currency::Places`, or `// money-rounding: <reason>` ([ADR 48](../architecture/decisions/48-one-money-rounding-rule.md)) |
| A business date read from the UTC day or the database's | `bilibi_datetime::company_today`, or `// company-day: <reason>` ([company days](../../apps/base/datetime/README.md#company-days)) |
| `Html::raw(` or `\|safe` | A shared component, `Html::text`, or an `Html` value |
| `Pending::Temporary` | A write declared in `PageWrites` |

The check compares your change with the commit it starts from; for a push to `main`, the commit before the push. A Platform run that mounts your repository only reports these problems. The shared workflow checks out full history for this; a workflow of your own needs `fetch-depth: 0` on its checkout step, or the check fails in CI.

## Small tests

**A pure money or permission rule may have small tests; walkthroughs prove everything else.** Write `#[test]` functions in `#[cfg(test)] mod tests` at the end of the rule's own library file. There is nothing to set up: CI runs every small test, the Platform's too, right after it builds the app. `./bilibi check` runs those of the crates you changed, and `./bilibi check test` runs all.

## Page budget

**Every menu page of your repository is opened after the boot, and its statements and size are printed.** [`scripts/page-budget.py`](../../scripts/page-budget.py) loads the development sample, signs in as its administrator and counts what each page sends to PostgreSQL. The app is started with `bilibi-web serve-pages`, which answers requests without its job, schedule and reader loops, so only the page's own statements are counted.

| To | Do this |
| --- | --- |
| Make a slow or heavy page fail the check | Add `page-budget.toml` at your repository root; an empty file is enough |
| Find pages that slow down as rows grow | Add `fixtures/page-rows.sql`, which `psql` runs before the second open |

- A page fails when it does not open, takes more than 400 statements, sends more than 1.2 MB of HTML, or takes more statements with the added rows.
- Fix the page by reading and checking once for all its rows, not once for each.
- A page already over keeps its own limit, which may only fall:

```toml
["/commerce/quotations"]
statements = 520    # the most one open may take
bytes = 1500000     # the largest page
grows = true        # its count already grows with rows
reason = "Reads each customer's name on its own"
```

- Only pages the menu links to are opened: record pages, tabs and the live reload are not measured.
- A Platform run that mounts your repository reports its pages and never fails on them.

## Finance compatibility

Platform compatibility runs one Finance lint job in parallel with its build and boot jobs. Each job has a 75-minute limit. Other mounts use the combined gates. **Official compatibility** requires all Finance jobs to pass with the same Platform commit, Finance commit and `Cargo.lock` hash.

Catalogue selection resolves the Finance commit and, on pull requests, the Platform base commit before the jobs start. If a merge is necessary, every Finance job uses the selected base commit's timestamp to reproduce the same Platform SHA. Other entries resolve their refs in their own jobs.

Choose **Re-run all jobs** after creating or updating a Finance ref or after a Finance composition mismatch. This refreshes catalogue selection and resolves `Cargo.lock` again in every Finance job. **Re-run failed jobs** can reuse an earlier selection, resolution error or lockfile hash. Starting a fresh Platform run also refreshes these inputs. [GitHub rerun behavior](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs)
