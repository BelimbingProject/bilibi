#!/usr/bin/env python3
"""Fail when a menu row grows past the compact pitch on a fine pointer.

DESIGN.md (Compact scale, Menu rows): the sidebar is one line of 12/14 px
type in a 14 px row with no vertical padding, the owner's compact reference,
and every other menu row is 24 px. A coarse pointer gets the 40 px tap target
instead. #1149 added 6 px padding and a 24 px minimum to the sidebar, and #1222
only brought that to 5 px, so #1347 restores the reference. This check reads
the CSS declarations that decide a row's height (line-height, padding-block and
min-height) and fails above each limit. It also fails when a required menu
selector loses its rule or its coarse-pointer target.

Usage: menu-spacing.py
"""

import re
import sys

CSS = "apps/base/ui/assets/css/app.css"
TOUCH = 40
# The owner's compact sidebar reference (2026-11-27) is 14 px: 12/14 px type
# with no vertical padding. Every other menu row keeps a 24 px rhythm.
LIMITS = {
    ".app-nav-menu .app-nav-item": 14,
    ".app-nav-menu .app-nav-parent-link": 14,
    ".app-nav-menu .app-nav-container": 14,
    ".ui-menu-item": 24,
    "#app-pinned .app-pinned-link": 24,
    ".app-nav-menu .app-nav-toggle": 16,
    ".nav-icon-button": 16,
}
TOGGLE = ".app-nav-menu .app-nav-toggle"


def strip_comments(text):
    return re.sub(r"/\*.*?\*/", "", text, flags=re.S)


def parse(text, coarse=False):
    """Every style rule as (selector list, declarations, in a coarse block)."""
    rules = []
    index = 0
    while index < len(text):
        brace = text.find("{", index)
        if brace < 0:
            break
        selector = text[index:brace].strip()
        depth = 0
        end = brace
        while end < len(text):
            if text[end] == "{":
                depth += 1
            elif text[end] == "}":
                depth -= 1
                if depth == 0:
                    break
            end += 1
        body = text[brace + 1 : end]
        if selector.startswith("@media"):
            rules.extend(parse(body, coarse or "pointer: coarse" in selector))
        elif not selector.startswith("@"):
            rules.append((selector, body, coarse))
        index = end + 1
    return rules


def declarations(selector, rules, coarse=False):
    merged = {}
    for selectors, body, in_coarse in rules:
        if in_coarse != coarse:
            continue
        parts = [part.strip() for part in selectors.split(",")]
        if selector not in parts:
            continue
        for declaration in body.split(";"):
            if ":" not in declaration:
                continue
            name, value = declaration.split(":", 1)
            merged[name.strip()] = value.strip()
    return merged


def px(value):
    if value is None:
        return None
    value = value.strip()
    if value.endswith("rem"):
        return float(value[:-3]) * 16
    if value.endswith("px"):
        return float(value[:-2])
    return None


KNOWN = {"var(--spacing-control)": 40}


def length(value):
    if value is None:
        return None
    return px(value) if px(value) is not None else KNOWN.get(value.strip())


def block_padding(declared):
    """The padding above (and below) one row, from padding-block or padding."""
    if "padding-block" in declared:
        values = declared["padding-block"].split()
        return max(length(value) or 0 for value in values)
    if "padding" in declared:
        values = declared["padding"].split()
        if len(values) == 1:
            top = bottom = values[0]
        elif len(values) == 2:
            top = bottom = values[0]
        else:
            top, bottom = values[0], values[2]
        return max(length(top) or 0, length(bottom) or 0)
    return 0


def box(declared):
    """The tallest fixed part of a row: its line, padding or a set box."""
    line = length(declared.get("line-height")) or 0
    fixed = max(length(declared.get("min-height")) or 0, length(declared.get("height")) or 0)
    return max(fixed, line + 2 * block_padding(declared))


def main():
    text = strip_comments(open(CSS, encoding="utf-8").read())
    rules = parse(text)
    failures = 0
    for selector, limit in LIMITS.items():
        declared = declarations(selector, rules)
        if not declared:
            print(f"::error file={CSS}::Menu selector {selector} has no rule.")
            failures += 1
            continue
        pitch = box(declared)
        if pitch > limit:
            print(
                f"::error file={CSS}::Menu row {selector} is {pitch:g}px tall; "
                f"the compact limit is {limit}px (DESIGN.md, Compact scale, Menu rows)."
            )
            failures += 1
        touch = box(declarations(selector, rules, coarse=True))
        if touch < TOUCH:
            print(
                f"::error file={CSS}::Menu row {selector} has a {touch:g}px coarse-pointer target; "
                f"the touch minimum is {TOUCH}px."
            )
            failures += 1
    print(f"menu-spacing: {failures} menu row(s) over the compact limit.")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
