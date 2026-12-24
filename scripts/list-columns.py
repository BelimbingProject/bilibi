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
from pathlib import Path, PurePosixPath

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


def check(files: dict[str, str]) -> list[tuple[str, int, str]]:
    """(path, line, problem) for each list in the files of one repository."""
    found = []
    crates = {str(PurePosixPath(path).parent) for path in files if path.endswith("Cargo.toml")}
    sources: dict[str, str] = {}

    def source_of(path: str) -> str:
        crate = next((str(up) for up in PurePosixPath(path).parents if str(up) in crates), ".")
        if crate not in sources:
            inside = f"{crate}/src/" if crate != "." else "src/"
            sources[crate] = "\n".join(
                files[path] for path in files if path.startswith(inside) and path.endswith(".rs")
            )
        return sources[crate]

    for path in sorted(files):
        if not path.endswith(".rs") or {"examples", "target"} & set(path.split("/")):
            continue
        text = files[path]
        lines = text.splitlines()
        for at in early(text):
            found.append((path, text.count("\n", 0, at) + 1,
                          "`flex_columns()` stands before this list's load; read the columns after it"))
        for number, line in enumerate(lines):
            if not MOUNT.search(line) or line.lstrip().startswith("//"):
                continue
            comment = said(lines, number)
            if comment is None:
                found.append((path, number + 1,
                              "say which table the list reads with `// columns: NAME`, "
                              "or why there is none with `// no table: <reason>`"))
                continue
            names = COLUMNS.match(comment)
            if names is None:
                continue
            source = source_of(path)
            for name in NAME.findall(names.group(1)):
                if not re.search(rf"static {name}\s*(?::[^=]+)?=\s*(?:bilibi_table_columns::)?TableColumns::new", source):
                    found.append((path, number + 1, f"{name} is not a table_columns! declaration of this crate"))
                if not re.search(rf"\b{name}\s*\.load(?:_keyed)?\(|with_database\(&{name}\)|&{name}\b", source):
                    found.append((path, number + 1, f"{name} is declared and never loaded"))
    return found


def read(folder: Path) -> dict[str, str]:
    """The folder's files, named from the Platform's root when they are inside it."""
    return {
        (path.relative_to(ROOT) if path.is_relative_to(ROOT) else path).as_posix(): path.read_text(encoding="utf-8")
        for pattern in ("*.rs", "Cargo.toml")
        for path in folder.rglob(pattern)
        if "target" not in path.parts
    }


def main(arguments: list[str]) -> int:
    if not arguments or arguments[0] != "--check":
        print(__doc__)
        return 2
    folders = [Path(name).resolve() for name in arguments[1:]] or [ROOT / "apps/base", ROOT / "apps/core"]
    problems = [problem for folder in folders for problem in check(read(folder))]
    for path, number, message in problems:
        print(f"{path}:{number}: {message}", file=sys.stderr)
    if problems:
        return 1
    print("Every list says which table its rows come from.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
