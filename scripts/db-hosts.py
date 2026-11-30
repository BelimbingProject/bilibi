#!/usr/bin/env python3
"""Fail when a crate that is not a host can reach the process pool (ADR 37).

Module and Domain code receives the unit of work (`bilibi_database::Db`) its
host opened and never reaches the pool, so a missing connection is a compile
error at the call site instead of a run-time refusal on a path nobody ran.
That holds only while the pool stays out of reach:

- `bilibi-database-pool` (where `Pool` and `Pool::open` live) is a dependency
  of the host crates below alone.
- `deadpool-postgres` is a dependency of `bilibi-database` and
  `bilibi-database-pool` alone: `bilibi_database` re-exports the connection
  types a module sees, so no module can build a pool of its own.
- No crate depends on another connection pool.

A dev-dependency is allowed anywhere, and so is any package under a
`fixtures/` folder (a Domain's walkthrough binary): a walkthrough's `main` is
a host.
Clippy (`clippy.toml`, `disallowed-methods`) refuses a raw
`tokio_postgres::connect` beside the pool.

Reads `cargo metadata` of the workspace in the current directory, so a
Domain or Extension checkout mounted in the Platform is checked with it.
Usage: db-hosts.py
"""
import json
import subprocess
import sys

# The crates that open units of work: the web host and its commands, the Base
# runtimes that drive jobs, ticks, resident readers and the performance
# writer, and the walkthrough fixture's own binary.
HOSTS = {
    "bilibi-database-pool",
    "bilibi-web",
    "bilibi-queue",
    "bilibi-schedule",
    "bilibi-residents",
    "bilibi-perf",
    "bilibi-walkthrough-fixture",
}
ALLOWED = {
    "bilibi-database-pool": HOSTS,
    "deadpool-postgres": {"bilibi-database", "bilibi-database-pool"},
    "deadpool": set(),
    "bb8": set(),
    "bb8-postgres": set(),
    "r2d2": set(),
    "r2d2_postgres": set(),
    "sqlx": set(),
    "sqlx-core": set(),
    "sqlx-postgres": set(),
    "postgres": set(),
}
WHY = {
    "bilibi-database-pool": "take the `Db` your caller passed; only a host opens units of work (ADR 37)",
}


def main():
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    failures = 0
    for package in json.loads(out)["packages"]:
        for dependency in package["dependencies"]:
            allowed = ALLOWED.get(dependency["name"])
            if (
                allowed is None
                or dependency.get("kind") == "dev"
                or package["name"] in allowed
                or "/fixtures/" in package["manifest_path"]
            ):
                continue
            why = WHY.get(
                dependency["name"],
                "reach PostgreSQL through the `Db` your caller passed; `bilibi_database` re-exports its connection types (ADR 37)",
            )
            print(
                f"::error file={package['manifest_path']}::{package['name']} depends on {dependency['name']}: {why}."
            )
            failures += 1
    print(f"db-hosts: {failures} crate(s) can reach the pool without being a host.")
    sys.exit(1 if failures else 0)


main()
