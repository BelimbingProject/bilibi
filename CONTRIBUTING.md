# Contributing

Comment `/take` on an issue to assign yourself, even when you contribute from a fork. Other assignees stay assigned. Comment `/untake` to remove yourself; each command must be the whole comment.

## AI agents

AI agents must include an `Agents:` line in the description of every pull request and issue they open. Use the self-reporting format in the [Header rule](docs/architecture/decisions/README.md#header-rule).

## Guard rails

Guard rails turn repeated review corrections into deterministic checks; each error names the alternative and its reason.

- `clippy.toml` configures disallowed calls and the argument threshold for the Platform and mounted Domains and Extensions. `Cargo.toml` sets the workspace lint levels. The removed unchecked form extractors now fail to compile; use the [UI form contract](apps/base/ui/README.md#form-size).
- `clippy::allow_attributes` and `clippy::allow_attributes_without_reason` require reasoned exceptions: prefer `#[expect(lint, reason = "…")]`. An unfulfilled expectation warns locally and fails CI under `-D warnings`.
- `scripts/forbidden-code.py` rejects unit-test attributes, `window.confirm` and a refused form read that is skipped; use running-system walkthroughs, `ConfirmDialog` and `.map_err(Error::refused)?` respectively.
- `scripts/page-spacing.py` rejects vertical spacing utilities on page templates outside `apps/base/ui`. Group gaps come from the page rhythm, `stack`, `card` and `form` ([DESIGN.md](DESIGN.md#spacing)).
- `scripts/db-hosts.py` lets only host crates depend on `bilibi-database-pool` (and only the database crates on `deadpool-postgres`), and `clippy.toml` refuses a raw `tokio_postgres::connect`: module and Domain code reaches PostgreSQL only through the unit of work its host passed ([ADR 38](docs/architecture/decisions/38-one-connection-per-unit-of-work.md)). It reads `cargo metadata`, so it also runs in Domain CI.
- `scripts/money-rounding.py` rejects money rounded outside `bilibi_locale::round_money` and `bilibi_currency::Places`, `{:.2}` and typed decimal places ([ADR 48](docs/architecture/decisions/48-one-money-rounding-rule.md)). A call that is right as it is says why in a comment, `// money-rounding: <reason>`. It also runs in [Domain CI](docs/domain-ci/README.md), which says when a mounted container only gets warnings.
- `scripts/ratchets.py` compares occurrence counts at HEAD against the merge base. In `apps/` and `fixtures/`, `Html::raw(` and `|safe` outside `base/ui`, and `Pending::Temporary` outside `apps/base/module_registry/` and `apps/base/agent_api/src/page.rs`, may only fall; comment lines are excluded. When the `Html::raw` count reaches zero, it moves to Clippy as a hard rule (`disallowed-methods` in `clippy.toml`).
- `scripts/exceptions.py` lists new escape hatches in the job summary and requires explanations in the PR body. The [PR template](.github/pull_request_template.md) owns the section format and hatch names. Without `PR_BODY`, the local command only lists hatches.
- `scripts/interface-copy.py` checks interface text a change adds against [DESIGN.md](DESIGN.md#writing-and-tone) and [docs/GLOSSARY.md](docs/GLOSSARY.md) (more than one sentence, over 25 words, semicolon or dash clauses, `, so `, internal words, jargon, glossary synonyms, dotted keys in prose, Title Case labels, US spelling, unasked reassurance, talking about the system, and hand-typed `"You do not have permission"`). Warnings never fail — answer each under `## Interface copy` in the PR body. Newly added hand-typed permission refusals fail unless `--warn-only` is passed (use `bilibi_ui::forbidden`, `bilibi_ui::forbidden_server_owner` or `EmptyState::forbidden`). Domains and Extensions run the same script warn-only through [`docs/domain-ci/interface-copy.yml`](docs/domain-ci/interface-copy.yml). `python3 scripts/interface-copy.py --whole-tree` checks every user-visible string in the checkout, including a Domain or Extension mounted under `apps/` (those checkouts are gitignored), prints the findings grouped by file and exits 0. It is a local warning, not a CI gate. The pull-request check stays the per-diff mode.
- `scripts/rendered-page-checks.mjs` warns about layout on pages served by a local Bilibi (desktop and phone widths, sized against [DESIGN.md](DESIGN.md#compact-scale)). Layout warnings do not fail the command, and it is not a CI gate. See [Rendered page checks](docs/runtime-parity.md#rendered-page-checks).
- `scripts/cli-door.py` keeps the agent command line (`apps/cli`) a door: its program may link no workspace crate and no database driver, read from Cargo's resolved graph. It runs in `ci.yml`. The other half is behaviour: `apps/cli/examples/two-doors-walkthrough.rs` sends the same requests through the command line and MCP and compares the answers ([`apps/cli/README.md`](apps/cli/README.md#only-a-door)).
- `.github/workflows/guard-rails.yml` runs `forbidden-code.py`, `page-spacing.py`, `db-hosts.py`, `money-rounding.py`, `ratchets.py`, `exceptions.py` and `interface-copy.py` for Platform pull requests, including when the body is edited. For local comparisons, pass `--base <ref>` to the ratchet and exception scripts.

## Rerunning failed PR jobs

The author of an open pull request can comment `/rerun-failed RUN_ID`, replacing `RUN_ID` with the number in the failed workflow run's URL. The run must be a pull-request workflow for the PR's current head; GitHub limits reruns to 30 days. The command reruns the failed jobs and their dependent jobs.
