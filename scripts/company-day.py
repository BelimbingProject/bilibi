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
  `unwrap_or("Etc/UTC")`, `unwrap_or("UTC")`;
- the reader's day on their display clock: `clock.today`,
  `.clock(zone, now).today`. A period filter over instants may read it: an
  argument of `Period::parse…` or `financial_years` passes.

A place that is right as it is (a daily budget, a bound over every zone) says so
in a comment on the line or just above it: `// company-day: <reason>`.
Walkthroughs (`examples/`, `fixtures/`) and applied migrations are not read.

Without arguments it checks the repository in the current directory (0 allowed;
with `--base REF`, it ratchets so the count at HEAD cannot exceed the merge base
of REF). With `--mounted` it checks each Domain and Extension mounted in this
Platform: where its main branch is mounted, those in ENFORCED allow 0 and those
in CEILINGS allow at most their recorded baseline (which may only fall). A
release tag, another branch or a copy without git history only warns. Any other
mounted checkout with git history ratchets against its merge base.
Usage: company-day.py [--mounted | --base REF]
"""
import argparse
from pathlib import Path
import re
import subprocess
import sys

ENFORCED = {
    "domains/commerce",
    "domains/finance",
    "domains/people",
    "domains/supply_chain",
}
CEILINGS = {
    "domains/factory": 1,
    "domains/people_connector": 1,
}
SUFFIXES = (".rs", ".sql")
SKIPPED = {"examples", "fixtures", "migrations", "target", "node_modules"}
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


def git_in(cwd, *args):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True)


def resolve_base(cwd, requested=None):
    for ref in [requested] if requested else ["origin/main", "main"]:
        try:
            return git_in(cwd, "merge-base", ref, "HEAD").stdout.decode().strip()
        except subprocess.CalledProcessError:
            continue
    return None


def count_at_ref(cwd, ref):
    paths = git_in(cwd, "ls-tree", "-r", "--name-only", "-z", ref).stdout.decode().split("\0")
    total = 0
    for raw in paths:
        if not raw or not raw.endswith(SUFFIXES):
            continue
        path = Path(raw)
        if SKIPPED & set(path.parts):
            continue
        try:
            text = git_in(cwd, "show", f"{ref}:{raw}").stdout.decode("utf-8")
        except (subprocess.CalledProcessError, UnicodeDecodeError):
            continue
        total += sum(1 for _ in problems(text))
    return total


def on_main(container):
    """True for a commit of the container's main branch that is not a release."""
    try:
        git_in(container, "merge-base", "--is-ancestor", "HEAD", "origin/main")
    except subprocess.CalledProcessError:
        return False
    return not git_in(container, "tag", "--points-at", "HEAD", "--list", "v*").stdout.strip()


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
                if path.suffix in SUFFIXES and not SKIPPED & set(path.parts)
            )
            ceiling = 0 if name in ENFORCED else CEILINGS.get(name)
            if not (container / ".git").exists():
                ceiling = None
            elif ceiling is None:
                base = resolve_base(container)
                if base is not None:
                    ceiling = count_at_ref(container, base)
            elif not on_main(container):
                ceiling = None
            level = "error" if (ceiling == 0) else "warning"
            count = check(container, paths, level)
            if ceiling is None:
                print(f"company-day: {name}: {count} date(s) outside the company's day (report only).")
                continue
            if count > ceiling:
                print(
                    f"::error::company-day: {name} grew from ceiling {ceiling} to {count} date(s) outside the "
                    f"company's day; it may only fall. {MESSAGE}"
                )
                failures += count - ceiling
            else:
                note = f" (ratchet ceiling {ceiling}; lower it!)" if count < ceiling else (
                    f" (ratchet ceiling {ceiling})" if ceiling else ""
                )
                print(f"company-day: {name}: {count} date(s) outside the company's day{note}.")
    return failures


def main():
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--mounted", action="store_true")
    parser.add_argument("--base")
    parser.add_argument("-h", "--help", action="store_true")
    args, extra = parser.parse_known_args()
    if args.help or extra or (args.mounted and args.base):
        sys.exit(__doc__)
    if args.mounted:
        sys.exit(1 if mounted() else 0)
    cwd = Path(".")
    files = git_in(cwd, "ls-files", "-z").stdout.decode().split("\0")
    tracked = [Path(p) for p in files if p and p.endswith(SUFFIXES)]
    if args.base is not None:
        base = resolve_base(cwd, args.base)
        if not base:
            sys.exit("company-day: no base ref found; fetch full history or pass --base")
        before = count_at_ref(cwd, base)
        after = check(cwd, tracked, "error" if before == 0 else "warning")
        print(f"company-day: {before} -> {after} date(s) outside the company's day.")
        if after > before:
            print(
                f"::error::company-day grew from {before} to {after} date(s) outside the company's day; "
                f"it may only fall. {MESSAGE}"
            )
            sys.exit(1)
        sys.exit(0)
    failures = check(cwd, tracked, "error")
    print(f"company-day: {failures} date(s) outside the company's day.")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
