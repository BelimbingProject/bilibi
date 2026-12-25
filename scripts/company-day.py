#!/usr/bin/env python3
"""Fail on a business date read from the UTC day, the database's or the reader's.

A date a person sees or the books keep is the day where the company works. The
UTC day is yesterday until 08:00 in Kuala Lumpur, and on 1 January it is last
year. `bilibi_datetime::company_today` (in SQL, `base_company_today(tenant,
company)`) is today, and `bilibi_datetime::company_zone` dates an instant that
already happened. This refuses, in Rust and in SQL:

- today in UTC: `to_zoned(TimeZone::UTC).date()`, `in_tz("UTC")` and its date,
  `(now() AT TIME ZONE 'UTC')::date`;
- today in the zone of the server or the database session: `Zoned::now()`,
  `TimeZone::system()`, `CURRENT_DATE`, `now()::date`;
- the first ten characters of an instant (`recorded_at.get(..10)`);
- UTC when no zone was found: `zone.unwrap_or(TimeZone::UTC)`,
  `unwrap_or("Etc/UTC")`;
- the reader's day on their display clock: `clock.today`,
  `.clock(zone, now).today`. A period filter over instants may read it: an
  argument of `Period::parse…` or `financial_years` passes.

A place that is right as it is (a daily budget, a bound over every zone) says so
in a comment on the line or just above it: `// company-day: <reason>`.
Walkthroughs (`examples/`, `fixtures/`) and applied migrations are not read.

Without arguments it checks the repository in the current directory. With
`--mounted` it checks each Domain and Extension mounted in this Platform: those
in ENFORCED fail, any other only warns until its own dates are fixed. The
change that fixes a Domain adds it to ENFORCED.
Usage: company-day.py [--mounted]
"""
from pathlib import Path
import re
import subprocess
import sys

ENFORCED = set()
SUFFIXES = (".rs", ".sql")
SKIPPED = {"examples", "fixtures", "migrations"}
UTC = r"(?:(?:jiff::)?tz::)?TimeZone::UTC"
NOW = r"(?:now\(\)|clock_timestamp\(\)|statement_timestamp\(\)|current_timestamp)"
# A call's arguments, parentheses nested up to two deep.
ARGS = r"(?:[^()]|\((?:[^()]|\([^()]*\))*\))*"
# A period filter over instants reads the reader's clock, rightly.
PERIOD = r"(?P<period>\bPeriod::parse\w*\([^;]*?,\s*|\bfinancial_years\(\s*)"
DAY = re.compile(
    rf"\.to_zoned\(\s*{UTC}\s*\)\s*(?:\.date\(\)|\.strftime\(\s*\"%Y-%m-%d\"\s*\))"
    rf"|\.in_tz\(\s*\"(?:Etc/)?UTC\"\s*\)[^;]{{0,80}}?\.date\(\)"
    rf"|\(\s*{NOW}\s+at\s+time\s+zone\s+'(?:Etc/)?UTC'\s*\)\s*::\s*date"
    rf"|\bcurrent_date\b|\b{NOW}\s*::\s*date|\bZoned::now\(\)|\bTimeZone::system\(\)"
    rf"|_at(?:\.to_string\(\))?(?:\.get\(\.\.10\)|\[\.\.10\])|\bat\.to_string\(\)\[\.\.10\]"
    rf"|(?<!\))\.unwrap_or\(\s*{UTC}\s*\)|\.unwrap_or\(\s*\"(?:Etc/)?UTC\"\s*\)"
    rf"|{PERIOD}?(?:\bclock\.today\b|\.clock\({ARGS}\)\s*\.today\b)",
    re.IGNORECASE,
)
REASON = re.compile(r"company-day:\s*(\S.{9,})")
COMMENT = ("//", "/*", "*", "--")
NEAR = 5
MESSAGE = (
    "A business date is the company's local day. Use `bilibi_datetime::company_today` (in SQL "
    "`base_company_today(tenant, company)`), or `company_zone` to date an instant. If this is right as it is, "
    "say why above it: `// company-day: <reason>`."
)


def explained(lines, first, last):
    """A reason on the lines themselves or just above the statement they are in."""
    return any(REASON.search(line) for line in lines[max(0, first - NEAR) : last + 1])


def problems(text):
    lines = text.splitlines()
    for match in DAY.finditer(text):
        if match["period"]:
            continue
        first = text.count("\n", 0, match.start())
        last = text.count("\n", 0, match.end())
        if lines[first].strip().startswith(COMMENT):
            continue
        if not explained(lines, first, last):
            yield first + 1, " ".join(match.group(0).split())


def check(root, paths, level):
    count = 0
    for path in paths:
        if SKIPPED & set(path.parts):
            continue
        try:
            text = (root / path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        for line, found in problems(text):
            print(f"::{level} file={(root / path).as_posix()},line={line}::`{found}`: {MESSAGE}")
            count += 1
    return count


def mounted():
    failures = 0
    for role in ("domains", "extensions"):
        for container in sorted(Path("apps", role).glob("*/")):
            if container.name == "src":  # the generated composition crate
                continue
            name = f"{role}/{container.name}"
            paths = sorted(
                path.relative_to(container)
                for path in container.rglob("*")
                if path.suffix in SUFFIXES and not {"target", "node_modules"} & set(path.parts)
            )
            enforced = name in ENFORCED
            count = check(container, paths, "error" if enforced else "warning")
            print(f"company-day: {name}: {count} date(s) outside the company's day{'' if enforced else ' (report only)'}.")
            failures += count if enforced else 0
    return failures


def main():
    if sys.argv[1:] == ["--mounted"]:
        sys.exit(1 if mounted() else 0)
    if sys.argv[1:]:
        sys.exit(__doc__)
    files = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout.decode().split("\0")
    failures = check(Path("."), [Path(p) for p in files if p.endswith(SUFFIXES)], "error")
    print(f"company-day: {failures} date(s) outside the company's day.")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
