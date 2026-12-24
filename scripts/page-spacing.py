#!/usr/bin/env python3
"""Fail when a page template sets its own vertical gap.

The shared layout owns the scale (DESIGN.md, Spacing): 4 px within a group,
8 px between controls, 12 px within a surface, 16 px between groups. Templates
outside ``apps/base/ui`` (the shared macros) may keep only the 4 px and 8 px
steps. A larger step, or padding of 12 px or more, belongs to the page rhythm,
``stack``, ``card`` or ``form``.

Usage: page-spacing.py [--fix]
"""

import re
import subprocess
import sys

EXEMPT = ("apps/base/ui/", "scripts/page-spacing.py")
SUFFIXES = (".html", ".rs")
# 0, 1, 2 and the half steps under them are 0–8 px: within a group, or between
# controls. px is 1 px. Anything else is a gap the shared layout owns.
SMALL = {"px", "0", "0.5", "1", "1.5", "2"}
# A 12 px grid (gap-3) is the within-surface step, used between fields.
GAP_OK = SMALL | {"3"}
TOKEN = re.compile(
    r"(?<![\w-])"
    r"(?P<prefix>(?:[\w\[\]().%-]+:)*)"
    r"(?P<bang>!)?"
    r"(?P<neg>-)?"
    r"(?P<kind>space-y|gap-y|gap-x|mt|mb|my|pt|pb|py|px|p|gap)"
    r"-"
    r"(?P<step>\[[^\]]+\]|px|\d+(?:\.\d+)?)"
    r"(?![\w-])"
)
# A class list, in a template or in a Rust string. `inner_class` is first so
# the shorter name does not take the longer one.
CLASS_ATTR = re.compile(
    r"""(?P<pre>\s*,\s*|\s*)"""
    r"""(?P<lead>\b(?:inner_class|class)\s*[:=]\s*)"""
    r"""(?P<q>["'])(?P<body>[^"']*)(?P=q)"""
)
# These macros discard the caller's gap and apply the scale themselves.
OWNS_SPACING = (
    "ui::page(",
    "::page(",
    "ui::card(",
    "ui::section_heading(",
    "ui::stack(",
    "ui::form(",
    "form::form(",
    "forms::form(",
)


def forbidden(kind, step):
    if kind in {"px", "gap-x"}:
        return False
    allowed = GAP_OK if kind in {"gap", "gap-y"} else SMALL
    return step not in allowed


def hits(text):
    return [
        match
        for match in TOKEN.finditer(text)
        if forbidden(match.group("kind"), match.group("step"))
    ]


def tracked_files():
    raw = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout.decode()
    for path in raw.split("\0"):
        if not path.endswith(SUFFIXES) or path.startswith(EXEMPT) or path.startswith("target/"):
            continue
        yield path


def step_value(step):
    if step.startswith("["):
        return 99
    try:
        return float(step)
    except ValueError:
        return 99


def line_at(text, index):
    start = text.rfind("\n", 0, index) + 1
    end = text.find("\n", index)
    if end < 0:
        end = len(text)
    return text[start:end], text.count("\n", 0, index) + 1


def macro_owns(text, index):
    """True when this class attribute is an argument of a spacing macro.

    A raw element after the call (`{% call ui::stack(...) %}<form class=`) owns
    its own class. Looking at the whole line treated that form as the macro.
    """
    window = text[max(0, index - 500) : index]
    last_call = max(window.rfind(name) for name in OWNS_SPACING)
    last_tag = window.rfind("<")
    if last_tag > last_call:
        return False
    return last_call >= 0


def on_form(text, index):
    """True when this class sits on a `<form>`, not on a later element of the same line."""
    window = text[max(0, index - 300) : index]
    last_form = window.rfind("<form")
    return last_form >= 0 and last_form == window.rfind("<")


def rewrite_body(body, lead, line, text, index):
    """Replace forbidden utilities in one class list."""
    if not hits(body):
        return body
    owner = macro_owns(text, index)
    form = on_form(text, index)
    inner = lead.strip().startswith("inner_class")
    kept = []
    margins = []
    spaces = []
    gaps = []
    pads = []
    for token in body.split():
        match = next(TOKEN.finditer(token), None)
        whole = match is not None and match.span() == (0, len(token))
        if not whole or not forbidden(match.group("kind"), match.group("step")):
            kept.append(token)
            continue
        kind, step = match.group("kind"), match.group("step")
        if kind in {"mt", "mb", "my"}:
            margins.append((kind, step))
        elif kind == "space-y":
            spaces.append(step_value(step))
        elif kind in {"gap", "gap-y"}:
            gaps.append(kind)
        else:
            pads.append(kind)
    text = " ".join(kept)
    # The card, page and form macros discard padding and the outer margin.
    # A card's inner `space-y-*` is real layout, so it still becomes a stack.
    if owner and not inner:
        return text
    names = []
    for kind, step in margins:
        if step_value(step) <= 3:
            names.append({"mt": "mt-2", "mb": "mb-2", "my": "my-2"}[kind])
        else:
            if kind in {"mt", "my"}:
                names.append("ui-before")
            if kind in {"mb", "my"}:
                names.append("ui-after")
    # A form laid out as a row (a select beside its button) keeps that row.
    # `ui-form` is a column, and it would stack the controls.
    row = "flex" in text.split() and "flex-col" not in text.split()
    if spaces:
        if form and not row:
            names.append("ui-form")
        elif max(spaces) <= 3:
            names.append("ui-surface")
        else:
            names.append("ui-stack")
    if gaps:
        control_row = "flex" in text and "flex-col" not in text and "grid" not in text
        names.append("gap-2" if control_row else "ui-group-gap")
    # Inner card padding is the card's own 12 px. Anywhere else, a removed
    # padding was the inset and becomes the 12 px surface padding.
    if pads and not inner:
        names.append("ui-inset")
    if form and not inner and not row and (spaces or pads) and "ui-form" not in names:
        names.append("ui-form")
    present = set(text.split())
    extra = [name for name in names if name not in present]
    return " ".join(extra + ([text] if text else [])).strip()


def rewrite_text(text):
    def sub(match):
        line, _number = line_at(text, match.start())
        body = rewrite_body(match.group("body"), match.group("lead"), line, text, match.start())
        if body == match.group("body"):
            return match.group(0)
        if not body:
            return ""
        return match.group("pre") + match.group("lead") + match.group("q") + body + match.group("q")

    return CLASS_ATTR.sub(sub, text)


MESSAGE = (
    "Page templates do not set vertical gaps. "
    "Use the page rhythm, stack(wide=true), card or form (DESIGN.md, Spacing). "
    "4 px and 8 px steps may stay; 12 px and 16 px belong to the shared layout."
)


def problems(path, text):
    """(line, message) for each class list in one file that sets its own gap."""
    if not path.endswith(SUFFIXES) or path.startswith(EXEMPT) or "class" not in text:
        return []
    return [
        (line_at(text, match.start())[1], MESSAGE)
        for match in CLASS_ATTR.finditer(text)
        if hits(match.group("body"))
    ]


def main():
    fix = "--fix" in sys.argv
    failures = 0
    for path in tracked_files():
        try:
            text = open(path, encoding="utf-8").read()
        except (OSError, UnicodeDecodeError):
            continue
        if fix:
            rewritten = rewrite_text(text)
            if rewritten != text:
                open(path, "w", encoding="utf-8").write(rewritten)
                text = rewritten
        for number, message in problems(path, text):
            print(f"::error file={path},line={number}::{message}")
            failures += 1
    if fix:
        print(f"page-spacing: rewritten, {failures} line(s) still failing.")
    else:
        print(f"page-spacing: {failures} hand-written gap(s).")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
