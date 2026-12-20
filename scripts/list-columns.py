#!/usr/bin/env python3
"""Check that every list says which database table its rows come from.

A list offers every column of its table in the table tab ("Customize table").
It can do so only when the page names the table, so each place that mounts a
list's columns (ListColumns::mount, ListColumns::projection, PageColumns::mount)
carries one of these comments just above it:

    // columns: FEEDBACK            the table_columns! declaration it reads
    // no table: <reason>           the rows are not records of one table

A page reads the columns it draws after it loads them: `load` decides what this
reader may see now, so `flex_columns()` on the same list before it would draw
what the reader could see a moment ago. The check refuses that order too.

This is a source lint: it reads the comments and the order of calls as text and
runs no list. Behaviour is checked by two examples in apps/web/examples, each
run against a migrated database: `list-columns` (which columns a declared table
shows, offers and leaves out) and `list-columns-access-walkthrough` (what a
reader is offered and reads).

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
LOAD = re.compile(r"\.load(?:_keyed)?\(\s*(?:\w+\.)?db\b[^;]*?&mut ((?:\w+\.)*\w+)\b|\.load(?:_keyed)?\(\s*(?:\w+\.)?db,\s*(?:\w+\.)?scope,\s*((?:\w+\.)*\w+),")
FUNCTION = re.compile(r"^ *(?:pub(?:\([a-z ]+\))? )?(?:async )?fn \w+", re.M)
# The comment stands above the statement the mount is part of.
REACH = 14


def said(lines: list[str], mount: int) -> str | None:
    """The comment above a mount, skipping the statement's own first lines."""
    for line in reversed(lines[max(0, mount - REACH) : mount]):
        if COLUMNS.match(line) or NO_TABLE.match(line):
            return line
    return None


def early(text: str) -> list[int]:
    """Offsets of `flex_columns()` standing before the load of the same list."""
    starts = [match.start() for match in FUNCTION.finditer(text)] + [len(text)]
    found = []
    for start, end in zip(starts, starts[1:]):
        body = text[start:end]
        loads: dict[str, int] = {}
        for load in LOAD.finditer(body):
            loads.setdefault(load.group(1) or load.group(2), load.start())
        for name, at in loads.items():
            drawn = re.search(rf"(?<![\w.]){re.escape(name)}\s*\.flex_columns\(\)", body)
            if drawn and drawn.start() < at:
                found.append(start + drawn.start())
    return found


def check(folder: Path) -> list[str]:
    found = []
    for path in sorted(folder.rglob("*.rs")):
        shown = path.relative_to(ROOT) if path.is_relative_to(ROOT) else path
        if "examples" in path.parts or "target" in path.parts:
            continue
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        for at in early(text):
            found.append(
                f"{shown}:{text.count(chr(10), 0, at) + 1}: `flex_columns()` stands before this "
                "list's load; read the columns after it"
            )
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
