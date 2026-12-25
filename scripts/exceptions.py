#!/usr/bin/env python3
"""List every new escape hatch a change adds, and require the pull request to say why.

Reads the lines this change adds (comment lines excluded, except `company-day:`) and finds each new
escape hatch: `#[allow(`, `#[expect(`, `Pending::Temporary`, `Pending::HumanOnly`,
`begin_view_state(`, a host connection through `Independent`, `Background` or `Notifications` (its service
lookup, or an `independent….open("…")` / `background….spawn("…", …)`,
ADR 38), `Html::raw(`, `|safe` and `company-day:`. Every one is
printed to the job summary, so a reviewer sees all exceptions in one place.

The check fails only when a hatch has no line in the pull request body, under
"## Exceptions", of the form "<path>: <hatch>: <reason>" (one line per file and
hatch, however many times the file adds it). `<hatch>` is `allow`, `expect`,
`Pending::Temporary`, `Pending::HumanOnly`, `begin_view_state`, `Independent`,
`Background`, `Notifications`, `Html::raw`, `safe` or `company-day`. Without PR_BODY (a local run) it only lists.
`Html::raw` and `|safe` in apps/base/ui are the shared components and are not
listed. Files under target/ are skipped.

Usage: exceptions.py [--base REF]
Compares HEAD with the merge base of REF (default: origin/main, else main) in
the repository of the current directory, so a Domain or Extension runs the
Platform's copy over its own checkout.
"""
import argparse
from collections import Counter
import os
import re
import subprocess
import sys

COMMENT = ("//", "/*", "*")
SUFFIXES = (".rs", ".html", ".sql")
COMMENT_HATCHES = [
    ("company-day", re.compile(r"\bcompany-day:\s*\S")),
]
HATCHES = [
    ("allow", re.compile(r"#!?\[\s*allow\(")),
    ("expect", re.compile(r"#!?\[\s*expect\(")),
    ("Pending::Temporary", re.compile(r"\bPending::Temporary\b")),
    ("Pending::HumanOnly", re.compile(r"\bPending::HumanOnly\b")),
    ("begin_view_state", re.compile(r"(?<!fn )\bbegin_view_state\(")),
    # ADR 38: a connection separate from the unit of work, named with its why.
    ("Html::raw", re.compile(r"\bHtml::raw\(")),
    ("safe", re.compile(r"\|\s*safe\b")),
]
CONNECTION_HATCHES = [
    ("Independent", re.compile(r'(?i)\bindependent\b(?:\s*(?:\.\s*\w+|\(\s*\)))*?\s*\.\s*open(?:_to_read)?\s*\(\s*"|\bbilibi_database\s*::\s*INDEPENDENT\b|"base/database\.independent"')),
    ("Background", re.compile(r'(?i)\bbackground\b(?:\s*(?:\.\s*\w+|\(\s*\)))*?\s*\.\s*spawn\s*\(\s*"|\bbilibi_database\s*::\s*BACKGROUND\b|"base/database\.background"')),
    ("Notifications", re.compile(r"\bbilibi_database\s*::\s*NOTIFICATIONS\b")),
]
SHARED_UI = "apps/base/ui/"
SHARED_UI_HATCHES = {"Html::raw", "safe"}


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def resolve_base(requested):
    for ref in [requested] if requested else ["origin/main", "main"]:
        try:
            return git("merge-base", ref, "HEAD").strip()
        except subprocess.CalledProcessError:
            continue
    sys.exit("exceptions: no base ref found; fetch full history or pass --base")


def added_lines(base):
    """(path, line number, text) for every line this change adds."""
    path, line = None, 0
    for text in git("diff", "-U0", "-M", "--no-color", base, "HEAD").splitlines():
        if text.startswith("+++ "):
            path = text[6:] if text.startswith("+++ b/") else None
        elif text.startswith("@@"):
            line = int(re.search(r"\+(\d+)", text).group(1))
        elif text.startswith("+") and path:
            yield path, line, text[1:]
            line += 1


def connection_occurrences(source):
    lines = source.splitlines(keepends=True)
    source = "".join("".join("\n" if c == "\n" else " " for c in line)
                     if line.strip().startswith(COMMENT) else line for line in lines)
    for hatch, pattern in CONNECTION_HATCHES:
        for match in pattern.finditer(source):
            start = source.count("\n", 0, match.start()) + 1
            end = source.count("\n", 0, match.end()) + 1
            yield hatch, re.sub(r"\s+", "", match.group()), start, end


def connection_hatches(base, additions):
    renamed = {}
    for entry in git("diff", "--name-status", "-M", base, "HEAD").splitlines():
        fields = entry.split("\t")
        if fields[0].startswith("R") and len(fields) == 3:
            renamed[fields[2]] = fields[1]
    for path, changed in additions.items():
        if not path.endswith(".rs"):
            continue
        try:
            before = git("show", f"{base}:{renamed.get(path, path)}")
        except subprocess.CalledProcessError:
            before = ""
        after = git("show", f"HEAD:{path}")
        previous = Counter((hatch, key) for hatch, key, _, _ in connection_occurrences(before))
        current = list(connection_occurrences(after))
        current.sort(key=lambda item: any(n in changed for n in range(item[2], item[3] + 1)))
        for hatch, key, start, end in current:
            if previous[(hatch, key)]:
                previous[(hatch, key)] -= 1
                continue
            number = next((n for n in range(start, end + 1) if n in changed), start)
            yield path, hatch, number


def explained(section, path, hatch):
    for line in section.splitlines():
        if re.fullmatch(
            rf"\s*(?:-\s+)?`?{re.escape(path)}`?\s*:\s*`?{re.escape(hatch)}`?\s*:\s*\S.*",
            line,
        ):
            return True
    return False


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base")
    base = resolve_base(parser.parse_args().base)
    found = {}
    additions = {}
    for path, number, text in added_lines(base):
        if not path.endswith(SUFFIXES) or path.startswith("target/"):
            continue
        additions.setdefault(path, set()).add(number)
        if path.endswith((".rs", ".sql")):
            for hatch, pattern in COMMENT_HATCHES:
                if pattern.search(text):
                    found.setdefault((path, hatch), []).append(number)
        if path.endswith(".sql") or text.strip().startswith(COMMENT):
            continue
        for hatch, pattern in HATCHES:
            if pattern.search(text) and not (path.startswith(SHARED_UI) and hatch in SHARED_UI_HATCHES):
                found.setdefault((path, hatch), []).append(number)
    for path, hatch, number in connection_hatches(base, additions):
        found.setdefault((path, hatch), []).append(number)
    for numbers in found.values():
        numbers.sort()
    body = os.environ.get("PR_BODY")
    section = ""
    if body is not None:
        match = re.search(r"^##\s+Exceptions\s*$(.*?)(?=^##\s|\Z)", body.replace("\r", ""), re.S | re.M)
        section = match.group(1) if match else ""
    missing, summary = [], []
    for (path, hatch), numbers in sorted(found.items()):
        ok = body is None or explained(section, path, hatch)
        where = ", ".join(str(n) for n in numbers[:5]) + (" ..." if len(numbers) > 5 else "")
        print(f"::warning file={path},line={numbers[0]}::New escape hatch `{hatch}` x{len(numbers)} (lines {where}).")
        summary.append(f"- `{path}`: `{hatch}` x{len(numbers)} (lines {where})" + ("" if ok else " **(not explained)**"))
        if not ok:
            missing.append((path, hatch))
    if summary and os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write("### New escape hatches\n" + "\n".join(summary) + "\n")
    for path, hatch in missing:
        print(
            f"::error file={path}::This change adds `{hatch}` here. Prefer the rule it escapes; if it must stay, add a line "
            f"under '## Exceptions' in the pull request body: '{path}: {hatch}: <why no other way works>'."
        )
    print(f"exceptions: {len(found)} new hatch(es) listed, {len(missing)} not explained.")
    sys.exit(1 if missing else 0)


main()
