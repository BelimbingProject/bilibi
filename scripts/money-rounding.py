#!/usr/bin/env python3
"""Fail on money rounded outside the shared rule (ADR 48).

One amount rounded two ways differs by a cent between a screen, a printed
document and the books. `bilibi_locale::round_money` is the one rounding, and
`bilibi_currency::Places` is the arithmetic built on it. This refuses, in Rust
and templates:

- another rounding of a `Decimal`: `round_dp`, `round_dp_with_strategy`,
  `rescale`, `trunc_with_scale`, `RoundingStrategy`, `round()` and `trunc()`;
- `{:.2}`, `{:>10.3}`, `{:.*}` and the like, which cut a `Decimal` instead of
  rounding it;
- typed decimal places, as in `money(total, 2)`: they come from the currency
  or the company's book, and yen has none.

A place that is right as it is (a rate, a quantity, a score) says so in a
comment on the line or just above it: `// money-rounding: <reason>`. Walkthroughs
(`examples/`, `fixtures/`) may print and type places as they like, not round.

It does not read SQL `round(`, or a literal format precision other than 2 or 3
(those show sizes, times and percentages); review catches money cut that way.

Checks the repository in the current directory. `./bilibi check` applies the
same rule to a mounted Domain or Extension, where only new calls fail.
Usage: money-rounding.py
"""
from pathlib import Path
import re
import subprocess
import sys

SHARED = {"apps/base/locale/src/money.rs"}
SUFFIXES = (".rs", ".html")
WALKTHROUGH = {"examples", "fixtures"}

ROUNDING = re.compile(
    r"\b(round_dp(?:_with_strategy)?|rescale|trunc_with_scale)\s*\(|\bRoundingStrategy\b"
    r"|(?:\.|\bDecimal::)(?:round|trunc)\s*\(\s*\)|\bDecimal::(?:round|trunc)\b"
)
CUT = re.compile(r"\{[^{}\"]*:[^{}\"\s]*\.(?:[23]|\*|\w+\$)\??\}")
TYPED = re.compile(r"\b(round_money|money|unit_price|money_in_full|Places::new)\s*\(")
REASON = re.compile(r"money-rounding:\s*(\S.{9,})")
COMMENT = ("//", "/*", "*", "{#", "<!--")

USE = (
    "Round with `bilibi_locale::round_money`, or `bilibi_currency::Places` for a line, a tax, a split, a part or a "
    "conversion: money rounded two ways differs by a cent (ADR 48)."
)
SHOW = "Show it with `bilibi_locale::money` or `unit_price`: a format precision cuts a decimal instead of rounding it (ADR 48)."
PLACES = "Take the decimal places from the currency or the company's book: yen has none and dinar three (ADR 48)."
ESCAPE = " If this is right as it is, say why above it: `// money-rounding: <reason>`."


def last_argument(text, start):
    """The last argument of the call whose `(` is just before `start`."""
    depth, argument = 0, start
    for i in range(start, min(len(text), start + 2000)):
        c = text[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                return text[argument:i].strip() or text[start:argument].rstrip(", \n").rsplit(",", 1)[-1].strip()
            depth -= 1
        elif c == "," and depth == 0:
            argument = i + 1
    return ""


def explained(lines, index):
    if REASON.search(lines[index]):
        return True
    index -= 1
    while index >= 0 and lines[index].strip().startswith(COMMENT):
        if REASON.search(lines[index]):
            return True
        index -= 1
    return False


def problems(path, text):
    """(line, message) for each call in one file outside the shared rule."""
    if not path.endswith(SUFFIXES) or path in SHARED:
        return []
    lines = text.splitlines()
    found = {}
    rules = [(ROUNDING, USE)]
    if not WALKTHROUGH & set(path.split("/")):
        rules += [(CUT, SHOW), (TYPED, PLACES)]
    for pattern, message in rules:
        for match in pattern.finditer(text):
            if pattern is TYPED and not re.fullmatch(r"\d+(?:_?u\d+)?", last_argument(text, match.end())):
                continue
            index = text.count("\n", 0, match.start())
            if lines[index].strip().startswith(COMMENT) or explained(lines, index):
                continue
            found.setdefault(index + 1, message + ESCAPE)
    return sorted(found.items())


def main():
    files = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout.decode().split("\0")
    failures = 0
    for path in filter(None, files):
        try:
            text = Path(path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        for line, message in problems(path, text):
            print(f"::error file={path},line={line}::{message}")
            failures += 1
    print(f"money-rounding: {failures} call(s) outside the shared rule.")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
