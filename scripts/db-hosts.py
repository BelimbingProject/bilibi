#!/usr/bin/env python3
"""Fail when a crate that is not a host can reach the process pool (ADR 38).

Module and Domain code receives the unit of work (`bilibi_database::Db`) its
host opened and never reaches the pool, so a missing connection is a compile
error at the call site instead of a run-time refusal on a path nobody ran.
That holds only while the pool stays out of reach:

- `bilibi-database-pool` (where `Pool` and `Pool::open` live) is a dependency
  of the host crates below alone.
- `deadpool-postgres` is a dependency of `bilibi-database` and
  `bilibi-database-pool` alone: `bilibi_database` re-exports the connection
  types a module sees, so no module can build a pool of its own.
- Runtime modules cannot depend on the web host, whose app holds the pool.
- No crate depends on another connection pool.

A dev-dependency is allowed anywhere, and so is any package under a
`fixtures/` folder (a Domain's walkthrough binary): a walkthrough's `main` is
a host. Runtime crates cannot depend on fixtures, which also contain
raw checking connections for walkthrough assertions.
Clippy (`clippy.toml`, `disallowed-methods`) refuses a raw
`tokio_postgres::connect` beside the pool.

Reads `cargo metadata` of the workspace in the current directory, so a
Domain or Extension checkout mounted in the Platform is checked with it.
Usage: db-hosts.py
"""
import json
from pathlib import Path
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
    "bilibi-web": set(),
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
    "bilibi-web": "depend on the module that owns the facade; the web host runs modules (ADR 38)",
    "bilibi-database-pool": "take the `Db` your caller passed; only a host opens units of work (ADR 38)",
}


def metadata():
    """The workspace of the current directory, as Cargo reads it."""
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return json.loads(out)


def main():
    read = metadata()
    workspace = Path(read["workspace_root"])

    def fixture(path):
        if not path:
            return False
        location = Path(path)
        return location.is_relative_to(workspace) and "fixtures" in location.relative_to(workspace).parts

    failures = 0
    for package in read["packages"]:
        is_fixture = fixture(package["manifest_path"])
        for dependency in package["dependencies"]:
            if dependency.get("kind") == "dev":
                continue
            if fixture(dependency.get("path")) and not is_fixture:
                print(
                    f"::error file={package['manifest_path']}::{package['name']} uses {dependency['name']} at runtime. "
                    "Walkthrough fixtures are dev-dependencies (ADR 38)."
                )
                failures += 1
                continue
            allowed = ALLOWED.get(dependency["name"])
            if allowed is None or package["name"] in allowed or is_fixture:
                continue
            why = WHY.get(
                dependency["name"],
                "reach PostgreSQL through the `Db` your caller passed; `bilibi_database` re-exports its connection types (ADR 38)",
            )
            print(
                f"::error file={package['manifest_path']}::{package['name']} depends on {dependency['name']}: {why}."
            )
            failures += 1
    print(f"db-hosts: {failures} crate(s) can reach the pool without being a host.")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
