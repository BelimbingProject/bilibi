#!/usr/bin/env python3
"""Check that every list says which database table its rows come from.

A list offers every column of its table in the table tab ("Customize table").
It can do so only when the page names the table, so each place that mounts a
list's columns (ListColumns::mount, ListColumns::projection, PageColumns::mount)
carries one of these comments just above it:

    // columns: FEEDBACK            the table_columns! declaration it reads
    // no table: <reason>           the rows are not records of one table

Which columns a declared table shows, offers and leaves out is the example
`list-columns` (apps/web/examples), run against a migrated database.

    python3 scripts/list-columns.py --check [folder ...]   default: apps/base apps/core
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MOUNT = re.compile(r"\b(?:ListColumns::(?:mount|projection)|PageColumns::mount)\(")
COLUMNS = re.compile(r"^\s*// columns: (.+?)\s*$")
NO_TABLE = re.compile(r"^\s*// no table: \S.{9,}$")
NAME = re.compile(r"\b[A-Z][A-Z0-9_]+\b")
# The comment stands above the statement the mount is part of.
REACH = 14


def said(lines: list[str], mount: int) -> str | None:
    """The comment above a mount, skipping the statement's own first lines."""
    for line in reversed(lines[max(0, mount - REACH) : mount]):
        if COLUMNS.match(line) or NO_TABLE.match(line):
            return line
    return None


def check(folder: Path) -> list[str]:
    found = []
    for path in sorted(folder.rglob("*.rs")):
        shown = path.relative_to(ROOT) if path.is_relative_to(ROOT) else path
        if "examples" in path.parts or "target" in path.parts:
            continue
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        for number, line in enumerate(lines):
            if not MOUNT.search(line) or line.lstrip().startswith("//"):
                continue
            comment = said(lines, number)
            if comment is None:
                found.append(
                    f"{shown}:{number + 1}: say which table the list reads with "
                    "`// columns: NAME`, or why there is none with `// no table: <reason>`"
                )
                continue
            names = COLUMNS.match(comment)
            if names is None:
                continue
            crate = next(up for up in path.parents if (up / "Cargo.toml").is_file())
            source = "\n".join(
                file.read_text(encoding="utf-8") for file in (crate / "src").rglob("*.rs")
            )
            for name in NAME.findall(names.group(1)):
                if not re.search(rf"static {name}\s*(?::[^=]+)?=\s*(?:bilibi_table_columns::)?TableColumns::new", source):
                    found.append(f"{shown}:{number + 1}: {name} is not a table_columns! declaration of this crate")
                if not re.search(rf"\b{name}\s*\.load(?:_keyed)?\(|with_database\(&{name}\)|&{name}\b", source):
                    found.append(f"{shown}:{number + 1}: {name} is declared and never loaded")
    return found


def main(arguments: list[str]) -> int:
    if not arguments or arguments[0] != "--check":
        print(__doc__)
        return 2
    folders = [Path(name).resolve() for name in arguments[1:]] or [ROOT / "apps/base", ROOT / "apps/core"]
    problems = [problem for folder in folders for problem in check(folder)]
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        return 1
    print("Every list says which table its rows come from.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
