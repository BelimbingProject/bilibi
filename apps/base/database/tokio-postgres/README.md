# tokio-postgres, with statements kept

**A copy of [tokio-postgres](https://github.com/rust-postgres/rust-postgres) 0.7.18 in which each connection keeps the statements it prepared, so PostgreSQL parses and plans a query once instead of on every call.** `[patch.crates-io]` in the root `Cargo.toml` puts it in place of the published crate for the whole workspace.

Module code does nothing for it: `client.query("SELECT ...", &[..])` is already the fast way. Do not hold a `Statement` or add a cache of your own.

## Why a copy

- The published driver prepares, runs and closes a statement for every query given as text: three trips to the server, and a new plan each time. Planning was 88% of the time PostgreSQL spent on a page.
- Only the driver knows which connection a query runs on. Keeping statements above it means a type of our own in place of `tokio_postgres::Client` and `Transaction` in every module, Domain and Extension.

## What it does

| Rule | Reason |
| --- | --- |
| A query given as text uses the statement its connection prepared from the same text | One trip instead of three |
| `prepare` and `prepare_typed` always ask the server | A caller that prepares wants to know the columns as they are now |
| A connection keeps 512 texts and closes the one used longest ago | SQL built at run time cannot fill the server's memory |
| When the server refuses a kept statement (`0A000`, `26000`), the connection forgets all of them | A table that changed shape costs one failed read, not a broken connection. Updates stop the service before they migrate |

PostgreSQL plans a kept statement for the values at hand five times, then keeps one plan for all values when that costs no more. An operator who wants a new plan every time adds `options=-c%20plan_cache_mode%3Dforce_custom_plan` to `DATABASE_URL`.

## Write SQL that keeps its plan

**A text that covers two cases with `$3 IS NULL OR ...` can cost more as one plan than as two, and is then planned on every call.** When one case is common, give it a text of its own (`holding_sql` in [`base/authz`](../../authz/src/effective.rs)). To see it, compare `plans` with `calls` in `pg_stat_statements` with `pg_stat_statements.track_planning` on.

## Take a new version

1. Replace `src/` with the new release's and set `version` here in `Cargo.toml` and in the root one, with its dependencies.
2. Put back the change: `src/statement_cache.rs`, and the lines that name `statement_cache`, `check_statements` or `set_statement` in `lib.rs`, `client.rs`, `to_statement.rs`, `query.rs` and `bind.rs`.
3. Leave out the unit tests in `config.rs` and `row.rs`, and the password in the sample address in `config.rs` (secret scanners stop on it).
4. Run the `database-pool` walkthrough.

The licences are the original's: [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).
