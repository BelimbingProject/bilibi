#!/usr/bin/env python3
"""Warn about likely AI-speak in interface text.

The default mode reads the lines this change adds under `apps/` on the
Platform — or across the checkout's module crates when vendored into a Domain
or Extension — and flags likely AI-speak in the interface copy: template text,
UI attribute values (`subtitle`, `hint`, `description`, `placeholder`,
`title`, `aria-label`, ...) and Rust string literals. It never fails: each
warning names the file, line, text and tell, and the pull request answers it
under "## Interface copy" with `<path>:<line>: keep: <reason>` or
`<path>:<line>: fix: <what changed>`.

`--whole-tree` checks every user-visible string in the checkout, not only
lines this change adds. On the Platform that is `apps/`, including a Domain
or Extension mounted under `apps/domains` or `apps/extensions` (those
checkouts are gitignored, so the walk reads the filesystem). In a Domain or
Extension repository it is that repository. Findings are grouped by file.
The command prints them and exits 0. It is not a CI gate.

Tells: more than one sentence; over 25 words; a semicolon chain or dash
clause; an internal word (principal, capability, scope, effective, bounded)
in prose; unasked reassurance; a phrase about the system itself.

Usage: interface-copy.py [--base REF]
       interface-copy.py --whole-tree
The default compares HEAD with the merge base of REF (default: origin/main,
main, origin/master, or master). `--whole-tree` ignores `--base`.
The pull request body comes from the PR_BODY environment variable; without
it (a local run) the default mode only warns. The same script is vendored
unchanged into every Bilibi repository, so a Domain or Extension runs the
Platform's copy over its own checkout.
"""
import argparse
import os
import re
import subprocess
import sys

SUFFIXES = (".rs", ".html")
SKIPPED_DIRS = {"fixtures", "examples", "migrations", "generated", "target"}
ROOT = "apps/"

# Attributes whose value is read by a person.
UI_ATTRIBUTES = (
    "subtitle", "hint", "help", "description", "placeholder", "title", "aria-label",
    "message", "empty", "label", "alt", "confirm", "notice", "summary", "working",
)
ATTRIBUTE = re.compile(r'\b(' + "|".join(re.escape(name) for name in UI_ATTRIBUTES) + r')\s*=\s*"([^"]*)"')
# A Rust literal counts as copy when the line before it names one of these.
UI_FIELDS = re.compile(
    r"(?:^|[^A-Za-z0-9])(subtitle|hint|help|description|placeholder|empty|message|title|label|confirm|"
    r"dialog|notice|summary|working|copy)(?:[^A-Za-z0-9]|$)",
    re.I,
)
UI_CONSTANTS = re.compile(
    r"\b[A-Z][A-Z0-9_]*_(?:DESCRIPTION|TEXT|HINT|MESSAGE|EMPTY|TITLE|LABEL|CONFIRM|NOTICE|SUMMARY|COPY|ERROR|WARNING)\b"
)
ABBREVIATIONS = {"e.g", "i.e", "etc", "vs", "cf", "approx", "no", "al", "dr", "mr", "ms", "st"}
INTERNAL = re.compile(r"(?i)\b(principal|capability|capabilities|scope|effective|bounded)\b")
REASSURANCE = [
    re.compile(r"(?i)\bnothing (?:is |has been |was )?(?:changed|changes|lost)\b"),
    re.compile(r"(?i)\bno (?:changes?|data|records?|information) (?:is |are |was |were )?(?:made|changed|lost|affected)\b"),
    re.compile(r"(?i)\b(?:stays?|remains?|is|are) (?:as it is|unchanged|the same|as before)\b"),
    re.compile(r"(?i)\bunchanged\b"),
    re.compile(r"(?i)\b(?:is|are|will be) not affected\b"),
    re.compile(r"(?i)\b(?:does|do|will) not (?:change|affect)\b"),
    re.compile(r"(?i)\b(?:you can )?safely\b"),
    re.compile(r"(?i)\bsafe to\b"),
    re.compile(r"(?i)\brest assured\b"),
    re.compile(r"(?i)\b(?:no need to|don't) worry\b"),
    re.compile(r"(?i)\bwill not be lost\b"),
]
SYSTEM = [
    re.compile(r"(?i)\bthe system\b"),
    re.compile(r"(?i)\bthis (?:page|screen|form|table|filter|dialog|view|section|module|platform|application)\b"),
    re.compile(r"(?i)\bthe (?:platform|module|application|database)\b"),
    re.compile(r"(?i)\bis used to\b"),
    re.compile(r"(?i)\ballows? you to\b"),
    re.compile(r"(?i)\blets? you\b"),
    re.compile(r"(?i)\bin order to\b"),
    re.compile(r"(?i)\bplease note\b"),
    re.compile(r"(?i)\bnote that\b"),
    re.compile(r"(?i)\bhas been (?:created|updated|saved|added|removed|deleted)\b"),
]
WORD = re.compile(r"[A-Za-z0-9][\w'’-]*")
SENTENCE_END = re.compile(r'[.!?]+(?=\s+["“\']?[A-Z])')


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def resolve_base(requested):
    for ref in [requested] if requested else ["origin/main", "main", "origin/master", "master"]:
        try:
            return git("merge-base", ref, "HEAD").strip()
        except subprocess.CalledProcessError:
            continue
    sys.exit("interface-copy: no base ref found; fetch full history or pass --base")


def added_lines(base):
    """(path, line number) for every line this change adds, per file."""
    additions = {}
    path, line = None, 0
    for text in git("diff", "-U0", "-M", "--no-color", base, "HEAD").splitlines():
        if text.startswith("+++ "):
            path = text[6:] if text.startswith("+++ b/") else None
        elif text.startswith("@@"):
            line = int(re.search(r"\+(\d+)", text).group(1))
        elif text.startswith("+") and path:
            additions.setdefault(path, set()).add(line)
            line += 1
    return additions


def skipped(path, require_apps_root=True):
    if require_apps_root and not path.startswith(ROOT):
        return True
    return not path.endswith(SUFFIXES) or bool(SKIPPED_DIRS & set(path.split("/")[:-1]))


def line_of(source, position):
    """1-indexed line number of a position in source."""
    return source.count("\n", 0, position) + 1


def blank_comments(source):
    """Replace Askama comments with spaces, keeping line numbers."""
    return re.sub(r"\{#.*?#\}", lambda m: re.sub(r"[^\n]", " ", m.group(0)), source, flags=re.S)


def template_texts(source):
    """Text nodes and UI attribute values of an Askama template, with lines."""
    clean = blank_comments(source)
    clean = re.sub(r"<(script|style)\b.*?</\1>", lambda m: re.sub(r"[^\n]", " ", m.group(0)), clean, flags=re.S | re.I)
    for match in ATTRIBUTE.finditer(clean):
        value = re.sub(r"\{\{.*?\}\}|\{%.*?%\}", " ", match.group(2))
        value = re.sub(r"\s+", " ", value).strip()
        if value:
            yield line_of(clean, match.start(2)), value
    body = re.sub(r"\{%.*?%\}|\{\{.*?\}\}", lambda m: re.sub(r"[^\n]", " ", m.group(0)), clean, flags=re.S)
    for match in re.finditer(r">([^<>]+)<", body):
        raw = match.group(1)
        offset = len(raw) - len(raw.lstrip())
        value = re.sub(r"\s+", " ", raw[offset:]).strip()
        if value:
            yield line_of(body, match.start(1) + offset), value


WRAPPER_LINE = re.compile(r"^(?:[\s(=,]|Some\(|Ok\(|Err\(|format!\(|String::from\(|Cow::Borrowed\()*$")


def code_prefix(source, pos):
    """Code before a string literal, including up to 2 preceding lines when rustfmt wrapped it."""
    start = source.rfind("\n", 0, pos) + 1
    parts = [source[start:pos]]
    if not WRAPPER_LINE.match(parts[0]):
        return parts[0]
    prev_end = start - 1
    found_lines = 0
    while prev_end > 0 and found_lines < 2:
        prev_start = source.rfind("\n", 0, prev_end) + 1
        prev_line = source[prev_start:prev_end].split("//", 1)[0].strip()
        prev_end = prev_start - 1
        if not prev_line:
            continue
        if prev_line.endswith((";", "{", "}")):
            break
        parts.insert(0, prev_line)
        found_lines += 1
        if not WRAPPER_LINE.match(prev_line):
            break
    return " ".join(parts)


def rust_strings(source):
    """(line, prefix, text) for every Rust string literal, skipping comments.

    `prefix` is the code before the literal (including the preceding code line
    when rustfmt wraps the literal onto its own line), so a caller can tell a
    UI field (`subtitle:`) from a word that only appears inside the text.
    """
    i, line, n = 0, 1, len(source)
    while i < n:
        char = source[i]
        if source.startswith("//", i):
            end = source.find("\n", i)
            i = n if end < 0 else end
        elif source.startswith("/*", i):
            end = source.find("*/", i + 2)
            end = n if end < 0 else end + 2
            line += source.count("\n", i, end)
            i = end
        elif char == "r" and re.match(r'r#*"', source[i:]):
            opener = re.match(r'r(#*)"', source[i:])
            hashes = opener.group(1)
            close = '"' + hashes
            end = source.find(close, i + opener.end())
            end = n if end < 0 else end
            text = source[i + opener.end(): end]
            yield line, code_prefix(source, i), text
            line += source.count("\n", i, end)
            i = end + len(close)
        elif char == "'":
            char_literal = re.match(r"'(?:\\.|[^\\'])'", source[i:])
            i += char_literal.end() if char_literal else 1
        elif char == '"':
            j = i + 1
            while j < n and source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            text = source[i + 1: j]
            yield line, code_prefix(source, i), text
            line += text.count("\n")
            i = j + 1
        else:
            if char == "\n":
                line += 1
            i += 1


def prose(text):
    """Text a person could read, not a code fragment, path, MIME type or JSON key."""
    stripped = text.strip()
    return (
        len(WORD.findall(stripped)) >= 4
        and bool(re.search(r"[a-z]", stripped))
        and " " in stripped
        and "://" not in stripped
        and not stripped.startswith(("{", "\"", "'"))
        and not re.search(r"[{}]\s*;", stripped)
    )


def tells(text):
    found = []
    words = len(WORD.findall(text))
    def sentence_boundary(match):
        previous = (text[: match.start()].rsplit(None, 1) or [""])[-1]
        # An abbreviation ("e.g.") or a list marker ("B.") does not end a sentence.
        return previous.lower().strip(".") not in ABBREVIATIONS and not (len(previous) == 1 and previous.isupper())

    boundaries = [m for m in SENTENCE_END.finditer(text) if sentence_boundary(m)]
    if boundaries:
        found.append("more than one sentence")
    if words > 25:
        found.append(f"over 25 words ({words})")
    if ";" in text or re.search(r"\s[–—-]\s", text):
        found.append("semicolon chain or dash clause")
    if words > 6:
        internal = INTERNAL.search(text)
        if internal:
            found.append(f"internal word ({internal.group(0)})")
    for pattern in REASSURANCE:
        match = pattern.search(text)
        if match:
            found.append(f"unasked reassurance ({match.group(0)})")
            break
    for pattern in SYSTEM:
        match = pattern.search(text)
        if match:
            found.append(f"talks about the system ({match.group(0)})")
            break
    return words, found


def candidates(path, source):
    if path.endswith(".html"):
        for line, text in template_texts(source):
            yield line, text
    elif path.endswith(".rs"):
        for line, prefix, text in rust_strings(source):
            json_key = re.search(r'"\s*(?:description|title|message|label)\s*"\s*:\s*$', prefix)
            if not json_key and (UI_FIELDS.search(prefix) or UI_CONSTANTS.search(prefix)) and prose(text):
                yield line, text


def tree_paths():
    """Source files the copy check reads, including mounted Domains and Extensions.

    A mounted container is a gitignored nested checkout, so the Platform index
    does not list it. Walking the filesystem is what lets one run cover the
    Platform and every Domain and Extension that is actually mounted.
    """
    require_apps_root = os.path.isdir(ROOT)
    roots = ["apps"] if require_apps_root else ["."]
    for root in roots:
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [
                name
                for name in dirnames
                if name not in SKIPPED_DIRS and name != "node_modules" and not name.startswith(".")
            ]
            for name in filenames:
                path = os.path.join(dirpath, name)
                if path.startswith("./"):
                    path = path[2:]
                if not skipped(path, require_apps_root):
                    yield path


def mounted_names(root):
    """Mounted container directory names. A mount has `bilibi.container.toml`."""
    if not os.path.isdir(root):
        return []
    names = []
    for name in os.listdir(root):
        if name.startswith("."):
            continue
        path = os.path.join(root, name)
        if os.path.isdir(path) and os.path.isfile(os.path.join(path, "bilibi.container.toml")):
            names.append(name)
    return sorted(names)


def report_whole_tree():
    """Print every tell in the checkout, grouped by file, then exit 0."""
    warnings, checked = [], 0
    for path in sorted(tree_paths()):
        try:
            with open(path, encoding="utf-8") as handle:
                source = handle.read()
        except (OSError, UnicodeDecodeError):
            continue
        for line, text in candidates(path, source):
            checked += 1
            _, found = tells(text)
            if found:
                warnings.append((path, line, re.sub(r"\s+", " ", text), found))
    warnings.sort(key=lambda item: (item[0], item[1], item[2]))
    current = None
    for path, line, text, found in warnings:
        if path != current:
            if current is not None:
                print()
            print(path)
            current = path
        print(f'  {line}: {"; ".join(found)}: "{text}"')
    if warnings:
        print()
    files = len({item[0] for item in warnings})
    coverage = ""
    if os.path.isdir(ROOT):
        domains = ", ".join(mounted_names("apps/domains")) or "none"
        extensions = ", ".join(mounted_names("apps/extensions")) or "none"
        coverage = f" Mounted domains: {domains}. Mounted extensions: {extensions}."
    print(
        f"interface-copy: whole tree, {checked} string(s) checked, {len(warnings)} warned "
        f"in {files} file(s).{coverage} Warning only; this check never fails."
    )
    sys.exit(0)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base")
    parser.add_argument(
        "--whole-tree",
        action="store_true",
        help="Check every user-visible string in the checkout, including mounted Domains "
        "and Extensions. Prints findings grouped by file and exits 0. Ignores --base.",
    )
    args = parser.parse_args()
    if args.whole_tree:
        report_whole_tree()
    base = resolve_base(args.base)
    require_apps_root = os.path.isdir(ROOT)
    warnings, checked = [], 0
    for path, changed in sorted(added_lines(base).items()):
        if skipped(path, require_apps_root):
            continue
        try:
            source = git("show", f"HEAD:{path}")
        except subprocess.CalledProcessError:
            continue
        for line, text in candidates(path, source):
            span = range(line, line + text.count("\n") + 1)
            if not any(number in changed for number in span):
                continue
            checked += 1
            _, found = tells(text)
            if found:
                warnings.append((path, line, re.sub(r"\s+", " ", text), found))
    body = os.environ.get("PR_BODY")
    section = ""
    if body is not None:
        match = re.search(r"^##\s+Interface copy\s*$(.*?)(?=^##\s|\Z)", body.replace("\r", ""), re.S | re.M)
        section = match.group(1) if match else ""
    summary, unanswered = [], 0
    for path, line, text, found in warnings:
        tell = "; ".join(found)
        print(f"::warning file={path},line={line}::{tell}: {text}")
        answered = body is None or any(
            re.match(rf"\s*(?:-\s+)?`?{re.escape(path)}:{line}`?\s*:\s*(?:keep|fix):\s*\S", entry)
            for entry in section.splitlines()
        )
        if not answered:
            unanswered += 1
        summary.append(f"- `{path}:{line}`: {tell} - \"{text}\"" + ("" if answered else " **(not answered)**"))
    if summary and os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write("### Interface copy warnings\n" + "\n".join(summary) + "\n")
    print(
        f"interface-copy: {checked} string(s) checked, {len(warnings)} warned, {unanswered} not answered. "
        "This check never fails; answer each warning under '## Interface copy' in the pull request body."
    )


if __name__ == "__main__":
    main()
