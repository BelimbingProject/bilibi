#!/usr/bin/env python3
"""Fail on code the project forbids outright, with a message that says what to do instead.

A rule of `scripts/check.py`: `./bilibi check rules` fails on what a change adds. It refuses:

- `#[test]`, `#[cfg(test)]` and `#[tokio::test]` in Rust: Bilibi has no unit tests.
- `window.confirm` in Rust, templates and scripts: use `ConfirmDialog`.
- `TODO(copy)` in Rust, templates and scripts, outside a comment: a marker left for
  missing wording must not be rendered.
- a refused form read that is skipped (`if let Ok(…) = params::form_values_checked(…)`,
  `let Ok(…) = … else`, `.ok()`, `.unwrap_or…`): the save then runs on the values the
  form was opened with, not on what the person typed.

Comment lines are skipped.
"""
import re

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
REFUSAL = re.compile(r"\byou (?:do not|no longer) have permission\b", re.I)
DESK = re.compile(
    r'\b(?:you have no desk\b|(?:select|choose) a company (?:first|to work in|in the desk switcher)\b|no (?:active )?company is available\b'
    r'|select a company[.!]|EmptyState::missing\(\s*"(?:Select|Choose) a company")', re.I
)
COMMENT = ("//", "/*", "*")


def problems(path, text):
    """(line, message) for each forbidden use in one file."""
    found = []
    wanted = [rule for rule in RULES if path.endswith(rule[1])]
    # The scripts that name the forbidden code are not using it.
    if not wanted or path.startswith(("target/", "scripts/forbidden-code.py")):
        return found
    copy = path.endswith((".rs", ".html", ".js", ".ts")) and "examples" not in path.split("/")
    for number, line in enumerate(text.splitlines(), 1):
        if line.strip().startswith(COMMENT):
            continue
        if copy:
            if REFUSAL.search(line) and path not in ("apps/base/ui/src/feedback.rs", "apps/base/ui/src/lists.rs"):
                found.append((number, "Use bilibi_ui::forbidden for a permission refusal."))
            if DESK.search(line):
                found.append((number, "Show accessible records without a desk. Offer a company picker on creation."))
        found += [(number, message) for pattern, _, message in wanted if pattern.search(line)]
    if path.endswith(".rs"):
        found += [(text.count("\n", 0, match.start()) + 1, SKIPPED_READ_MESSAGE) for match in SKIPPED_READ.finditer(text)]
    return found
