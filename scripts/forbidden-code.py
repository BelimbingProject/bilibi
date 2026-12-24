#!/usr/bin/env python3
"""Fail on code the project forbids outright, with a message that says what to do instead.

Scans every tracked file of the repository in the current directory (so a
Domain or Extension runs the Platform's copy over its own checkout):

- `#[test]`, `#[cfg(test)]` and `#[tokio::test]` in Rust: Bilibi has no unit tests.
- `window.confirm` in Rust, templates and scripts: use `ConfirmDialog`.
- `TODO(copy)` in Rust, templates and scripts, outside a comment: a marker left for
  missing wording must not be rendered.
- a refused form read that is skipped (`if let Ok(…) = params::form_values_checked(…)`,
  `let Ok(…) = … else`, `.ok()`, `.unwrap_or…`): the save then runs on the values the
  form was opened with, not on what the person typed.

Comment lines are skipped. Usage: forbidden-code.py
"""
import re
import subprocess
import sys

RULES = [
    (
        re.compile(r"#\[\s*(?:test|cfg\(\s*test\s*\)|tokio::test)\s*\]"),
        (".rs",),
        "Bilibi has no unit tests. Prove the behaviour with a walkthrough under `examples/` and list it in "
        "`scripts/run-walkthroughs.sh`: a unit test checks a copy of the logic, a walkthrough checks the running system.",
    ),
    (
        re.compile(r"\bwindow\.confirm\b"),
        (".rs", ".html", ".js", ".mjs", ".ts"),
        "Render `ConfirmDialog` while the request is pending; `window.confirm` cannot be styled, translated or "
        "driven by an agent (apps/base/ui/AGENTS.md).",
    ),
    (
        re.compile(r"TODO\(copy\)"),
        (".rs", ".html", ".js", ".mjs", ".ts"),
        "Replace TODO(copy) with the sentence the page shows. A marker in a string or template is rendered.",
    ),
]
# Read over the whole file, because the call usually wraps over several lines.
READER = r"(?:form|string)_values_checked"
ARGUMENTS = r"\((?:[^()]|\([^()]*\))*\)"
SKIPPED_READ = re.compile(
    rf"\blet\s+Ok\([^()]*\)\s*=\s*(?:\w+::)*{READER}\b|\b{READER}\s*{ARGUMENTS}\s*\.(?:ok|unwrap_or\w*)\b"
)
SKIPPED_READ_MESSAGE = (
    "Return a refused form with `.map_err(Error::refused)?`. Skipping it saves the values the form was opened with, "
    "not what the person typed (apps/base/ui/README.md, Form size)."
)
COMMENT = ("//", "/*", "*")


def problems(path, text):
    """(line, message) for each forbidden use in one file."""
    found = []
    wanted = [rule for rule in RULES if path.endswith(rule[1])]
    # The scripts that name the forbidden code are not using it.
    if not wanted or path.startswith(("target/", "scripts/forbidden-code.py")):
        return found
    for number, line in enumerate(text.splitlines(), 1):
        if line.strip().startswith(COMMENT):
            continue
        found += [(number, message) for pattern, _, message in wanted if pattern.search(line)]
    if path.endswith(".rs"):
        found += [(text.count("\n", 0, match.start()) + 1, SKIPPED_READ_MESSAGE) for match in SKIPPED_READ.finditer(text)]
    return found


def main():
    files = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout.decode().split("\0")
    failures = 0
    for path in filter(None, files):
        try:
            text = open(path, encoding="utf-8").read()
        except (OSError, UnicodeDecodeError):
            continue
        for number, message in problems(path, text):
            print(f"::error file={path},line={number}::{message}")
            failures += 1
    print(f"forbidden-code: {failures} forbidden use(s).")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
