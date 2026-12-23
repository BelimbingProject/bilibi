#!/usr/bin/env python3
"""Check interface text for likely AI-speak, glossary drift and hand-typed refusals.

The default mode reads the lines this change adds under `apps/` on the
Platform — or across the checkout's module crates when run over a Domain
or Extension — and flags tells in interface copy: template text, UI attribute
values (`subtitle`, `hint`, `description`, `placeholder`, `title`, `aria-label`,
`consequence`, `detail`, `confirm`, ...), inline Askama templates, Rust UI
fields and `.say(...)` messages.

Most tells only warn: each warning names the file, line, text and tell, and
the pull request answers it under "## Interface copy" with
`<path>:<line>: keep: <reason>` or `<path>:<line>: fix: <what changed>`.
Hand-typed `"You do not have permission"` outside `apps/base/ui/src/feedback.rs`
and `apps/base/ui/src/lists.rs` fails in per-diff mode unless `--warn-only`
is passed, so callers use `bilibi_ui::forbidden`,
`bilibi_ui::forbidden_server_owner` or `EmptyState::forbidden`.

`--whole-tree` checks every user-visible string in the checkout, not only
lines this change adds. On the Platform that is `apps/`, including a Domain
or Extension mounted under `apps/domains` or `apps/extensions` (those
checkouts are gitignored, so the walk reads the filesystem). In a Domain or
Extension repository it is that repository. Findings are grouped by file.
The command prints them and exits 0. It is not a CI gate.

Tells: more than one sentence; over 25 words; a semicolon chain or dash
clause; `, so ` joining two clauses; an internal word (principal, capability,
scope, effective, bounded) in prose; jargon (mounted, provisioned, immutable,
retained, frozen, payload, artifact, idempotent, evidence, adapter); glossary
synonyms from `docs/GLOSSARY.md`; setting or operation keys inside prose;
Title Case in labels; US spelling; unasked reassurance; a phrase about the
system itself; hand-typed permission refusals.

Usage: interface-copy.py [--base REF] [--warn-only]
       interface-copy.py --whole-tree
The default compares HEAD with the merge base of REF (default: origin/main,
main, origin/master, or master). `--whole-tree` ignores `--base`.
`--warn-only` downgrades hard failures to warnings and exits 0 (used while
rolling out Domain CI in `docs/domain-ci/interface-copy.yml`).
The pull request body comes from the PR_BODY environment variable; without
it (a local run) warnings do not require answers.
"""
import argparse
import os
import re
import subprocess
import sys

SUFFIXES = (".rs", ".html")
SKIPPED_DIRS = {"fixtures", "examples", "migrations", "generated", "target"}
ROOT = "apps/"
REFUSAL_ALLOWED_PATHS = {
    "apps/base/ui/src/feedback.rs",
    "apps/base/ui/src/lists.rs",
}

# Attributes whose value is read by a person.
UI_ATTRIBUTES = (
    "subtitle", "hint", "help", "description", "placeholder", "title", "aria-label",
    "message", "empty", "label", "alt", "confirm", "consequence", "detail",
    "notice", "summary", "working",
)
ATTRIBUTE = re.compile(r'\b(' + "|".join(re.escape(name) for name in UI_ATTRIBUTES) + r')\s*=\s*"([^"]*)"')
# A Rust literal counts as copy when the code before it names one of these.
UI_FIELDS = re.compile(
    r"(?:^|[^A-Za-z0-9])(subtitle|hint|help|description|placeholder|empty|message|title|label|confirm|"
    r"consequence|detail|dialog|notice|summary|working|copy)(?:[^A-Za-z0-9]|$)",
    re.I,
)
SHORT_UI_FIELDS = re.compile(
    r"(?:^|[^A-Za-z0-9_])(subtitle|hint|help|description|placeholder|empty|message|title|label|confirm|"
    r"consequence|detail|notice|summary|working)\s*[:=]\s*"
    r"(?:&?\s*(?:Some|format!|String::from|Cow::Borrowed)\s*\(\s*)*$",
    re.I,
)
SAY_CALL = re.compile(
    r"\.say\s*\(\s*(?:(?:[A-Za-z0-9_:]+::)?(?:StatusKind|NoticeKind)::[A-Za-z_]+\s*,\s*)?"
    r"(?:&?\s*(?:format!|String::from|Cow::Borrowed|Some)\s*\(\s*)*$"
)
INLINE_TEMPLATE = re.compile(r"\bsource\s*=\s*$")
UI_CONSTANTS = re.compile(
    r"\b[A-Z][A-Z0-9_]*_(?:DESCRIPTION|TEXT|HINT|MESSAGE|EMPTY|TITLE|LABEL|CONFIRM|CONSEQUENCE|DETAIL|"
    r"NOTICE|SUMMARY|COPY|ERROR|WARNING)\b"
)
SQL_FRAGMENT = re.compile(
    r"\bSELECT\b.*\bFROM\b|\bINSERT\s+INTO\b|\bUPDATE\s+\w+\s+SET\b|\bDELETE\s+FROM\b",
    re.S,
)
ABBREVIATIONS = {
    "e.g", "i.e", "etc", "vs", "cf", "approx", "no", "al", "dr", "mr", "ms", "st",
    "sdn", "bhd", "inc", "ltd", "pty", "pte",
}
INTERNAL = re.compile(r"(?i)\b(principal|capability|capabilities|scope|effective|bounded)\b")
JARGON = re.compile(
    r"(?i)\b(mounted|provisioned|immutable|retained|frozen|payloads?|artifacts?|idempotent|evidence|adapters?)\b"
)
COMMA_SO = re.compile(r",\s+so\s+(?!(?:far|much|many|long)\b)", re.I)
REFUSAL = re.compile(r"(?i)\byou do not have permission\b")
REFUSAL_MESSAGE = (
    'hand-typed permission refusal: use bilibi_ui::forbidden("..."), '
    'bilibi_ui::forbidden_server_owner("...") or EmptyState::forbidden("...")'
)
# Curated unambiguous "Do not use" entries from docs/GLOSSARY.md.
# Intentionally omits context-dependent words (account, tenant, user, role,
# permission, site, business) and vendor/supplier while that terminology is
# being decided.
GLOSSARY_SYNONYMS = [
    (re.compile(r"(?i)\borganisations?\b"), "company or tenant"),
    (re.compile(r"(?i)\b(?:two[- ]factor|second[- ]factor)\b"), "2FA"),
    (re.compile(r"\b(?:MFA|OTP)\b"), "2FA"),
    (re.compile(r"(?i)\bAI (?:apps?|agents?)\b"), "AI bot"),
    (re.compile(r"(?i)\b(?:service accounts?|system users?)\b"), "principal"),
    (re.compile(r"(?i)\bpermission sets?\b"), "role"),
    (re.compile(r"(?i)\b(?:einvoices?|electronic invoices?)\b"), "e-invoice"),
    (re.compile(r"(?i)\bset of books\b"), "book"),
    (re.compile(r"(?i)\bre-login\b"), "step-up"),
]
# `workspace` in Bilibi means pages open side by side (apps/base/tiling);
# flag it only in phrases where it is used as a synonym for `tenant`.
WORKSPACE_TILING_CONTEXT = re.compile(r"(?i)\b(?:tiled|shared|tile|tiles|layout|layouts|side by side)\b")
WORKSPACE_FOR_TENANT = [
    re.compile(r"(?i)\b(?:this|your|every|each|all|another|current|separate|platform)\s+workspaces?\b"),
    re.compile(
        r"(?i)\bworkspace\s+(?:members?|memberships?|switch(?:es)?|settings?|admins?|administrators?|"
        r"owners?|users?|roles?|compan(?:y|ies)|data|names?|slugs?|public\s+site)\b"
    ),
    re.compile(r"(?i)\b(?:join|switch|leave|enter|create|delete|provision)\s+(?:a\s+|the\s+|this\s+)?workspaces?\b"),
    re.compile(r"(?i)\bworkspace(?:'s|’s)\b"),
    re.compile(r"(?i)\bworkspace\s+(?:and|or)\s+compan(?:y|ies)\b|\bcompan(?:y|ies)\s+(?:and|or)\s+(?:the\s+)?workspace\b"),
]
DOTTED_KEY = re.compile(r"\b([a-z][a-z0-9_]+\.[a-z][a-z0-9_]+(?:\.[a-z][a-z0-9_]+)*)\b")
DOMAIN_TLDS = {
    "com", "org", "net", "edu", "gov", "io", "dev", "app", "co", "my", "sg", "uk", "au",
    "test", "local", "localhost", "invalid", "example", "internal", "lan", "arpa",
}
FILE_EXTS = {
    "rs", "html", "css", "js", "mjs", "ts", "json", "toml", "yaml", "yml", "xml", "csv",
    "tsv", "txt", "md", "pdf", "png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "zip",
    "gz", "tar", "tgz", "xlsx", "xls", "docx", "doc", "pptx", "ppt", "sql", "ics", "vcf",
    "eml", "sh", "py", "env", "log", "pem", "crt", "key", "p12", "wasm", "ttf", "woff",
    "woff2", "bin", "exe", "dmg", "deb", "rpm",
}
US_SPELLING = re.compile(
    r"(?i)\b("
    r"customiz(?:e|ed|es|ing|ation|ations)|"
    r"finaliz(?:e|ed|es|ing|ation)|"
    r"localiz(?:e|ed|es|ing|ation)|"
    r"aging|"
    r"organizations?|"
    r"colors?|colored|coloring|"
    r"canceled|canceling"
    r")\b"
)
MINOR_WORDS = {
    "a", "an", "and", "as", "at", "by", "for", "from", "in", "into", "of", "on", "or",
    "per", "the", "to", "up", "via", "vs", "with", "without",
}
ALLOWED_PROPER_PHRASES = (
    "Tenant Admin",
    "User Viewer",
    "Core Administrator",
    "Platform Operator",
    "AI Connect",
    "AI Chat",
    "Design Library",
    "Sdn. Bhd.",
    "Sdn Bhd",
)
ALLOWED_PROPER_WORDS = {
    "2FA", "AI", "API", "ASCII", "AWS", "Askama", "Bahasa", "Bhd", "Bilibi", "Bilibi's",
    "CSS", "CSV", "Corp", "DNS", "EN", "ERP", "EUR", "Email", "English", "Excel",
    "GBP", "GMT", "GST", "GeoNames", "GitHub", "GmbH", "Google", "HTML", "HTTP", "HTTPS",
    "Heroicons", "ID", "IDs", "IMAP", "IP", "ISO", "Inc", "Instrument", "JSON", "JWT",
    "LHDN", "LLC", "LLM", "LiveView", "Ltd", "MCP", "MIME", "MS", "MYR", "Malaysia",
    "Malaysian", "Melayu", "Microsoft", "OAuth", "OIDC", "OS", "PDF", "Passkey",
    "Passkeys", "PostgreSQL", "PowerPoint", "Pte", "Pty", "QR", "REST", "RFC", "Rust",
    "SAML", "SCIM", "SGD", "SMS", "SMTP", "SQL", "SSH", "SSL", "SSO", "SST", "Sans",
    "Sdn", "Singapore", "TLS", "TOTP", "Tailwind", "Telegram", "UI", "URI", "URL",
    "URLs", "USD", "UTC", "UTF", "UUID", "VAT", "WebAuthn", "Webhook", "WhatsApp",
    "Word", "XML", "YAML", "iCalendar",
    "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday",
    "January", "February", "March", "April", "May", "June", "July", "August",
    "September", "October", "November", "December",
    "Jan", "Feb", "Mar", "Apr", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
}
TITLE_CASE_WORD = re.compile(r"^[A-Z][a-z]+(?:[-’'][A-Za-z]+)*$")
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
    # Walk outside HTML tags so Askama tags inside `<...>` attributes never leak
    # class names as text, while block tags (`{% ... %}`) outside `<...>` still
    # separate adjacent controls (`Cancel` / `Save`, `On` / `Off`).
    i, n = 0, len(clean)
    in_tag = False
    buf, start_pos = [], None

    def flush():
        nonlocal buf, start_pos
        if start_pos is not None:
            value = re.sub(r"\s+", " ", "".join(buf)).strip()
            if value:
                yield line_of(clean, start_pos), value
        buf, start_pos = [], None

    while i < n:
        if clean.startswith("{%", i):
            end = clean.find("%}", i + 2)
            end = n if end < 0 else end + 2
            if not in_tag:
                yield from flush()
            i = end
        elif clean.startswith("{{", i):
            end = clean.find("}}", i + 2)
            end = n if end < 0 else end + 2
            if not in_tag and start_pos is not None:
                buf.append(" ")
            i = end
        elif in_tag:
            ch = clean[i]
            if ch in ('"', "'"):
                quote = ch
                i += 1
                while i < n and clean[i] != quote:
                    if clean.startswith("{%", i):
                        end = clean.find("%}", i + 2)
                        i = n if end < 0 else end + 2
                    elif clean.startswith("{{", i):
                        end = clean.find("}}", i + 2)
                        i = n if end < 0 else end + 2
                    else:
                        i += 1
                if i < n:
                    i += 1
            elif ch == ">":
                in_tag = False
                i += 1
            else:
                i += 1
        elif clean[i] == "<":
            yield from flush()
            in_tag = True
            i += 1
        else:
            ch = clean[i]
            if start_pos is None:
                if not ch.isspace():
                    start_pos = i
                    buf.append(ch)
            else:
                buf.append(ch)
            i += 1
    yield from flush()


WRAPPER_LINE = re.compile(
    r"^(?:[\s(=,&]|Some\(|Ok\(|Err\(|format!\(|String::from\(|Cow::Borrowed\(|"
    r"(?:[A-Za-z0-9_:]+::)?(?:StatusKind|NoticeKind)::[A-Za-z_]+,?)*$"
)


def code_prefix(source, pos):
    """Code before a string literal, including up to 3 preceding lines when rustfmt wrapped it."""
    start = source.rfind("\n", 0, pos) + 1
    parts = [source[start:pos]]
    if not WRAPPER_LINE.match(parts[0]):
        return parts[0]
    prev_end = start - 1
    found_lines = 0
    while prev_end > 0 and found_lines < 3:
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

    `prefix` is the code before the literal (including the preceding code lines
    when rustfmt wraps the literal onto its own line), so a caller can tell a
    UI field (`subtitle:`) or `.say(...)` call from a word inside the text.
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
    """Text a person could read, not a code fragment, path, MIME type, SQL or JSON key."""
    stripped = text.strip()
    return (
        len(WORD.findall(stripped)) >= 4
        and bool(re.search(r"[a-z]", stripped))
        and " " in stripped
        and "://" not in stripped
        and not stripped.startswith(("{", "\"", "'"))
        and not re.search(r"[{}]\s*;", stripped)
        and not SQL_FRAGMENT.search(stripped)
    )


def short_ui_text(text):
    """Short user-visible label, heading, button or flash (1 to 3 words)."""
    stripped = text.strip()
    count = len(WORD.findall(stripped))
    return (
        1 <= count < 4
        and bool(re.search(r"[A-Za-z]", stripped))
        and "://" not in stripped
        and not stripped.startswith(("/", "{", "<", "#", "."))
        and not re.match(r"^[a-z0-9_./:-]+$", stripped)
        and not SQL_FRAGMENT.search(stripped)
    )


def find_dotted_key(text):
    """Return the first dotted setting/operation key in prose, ignoring domains and files."""
    for match in DOTTED_KEY.finditer(text):
        token = match.group(1)
        start, end = match.start(1), match.end(1)
        if start > 0 and text[start - 1] in "@/":
            continue
        if end < len(text) and text[end] in "@/":
            continue
        parts = token.split(".")
        if parts[-1] in DOMAIN_TLDS or parts[-1] in FILE_EXTS:
            continue
        return token
    return None


def is_title_case(text):
    """True when a short label/heading uses Title Case instead of sentence case."""
    stripped = text.strip()
    if not stripped or stripped[-1] in ".!?":
        return False
    if any(ch in stripped for ch in "·•|/;,()[]{}:=<>"):
        return False
    masked = stripped
    for phrase in ALLOWED_PROPER_PHRASES:
        masked = re.sub(rf"(?<!\w){re.escape(phrase)}(?!\w)", "", masked)
    tokens = masked.split()
    if tokens and re.match(r"^(?:[A-Z]|\d+)\.$", tokens[0]):
        tokens = tokens[1:]
    if not (2 <= len(tokens) <= 6):
        return False
    words = [tok.strip('"\'“”‘’+-•*') for tok in tokens]
    words = [w for w in words if w]
    if len(words) < 2 or not words[0][0].isupper():
        return False
    capped, lower_major = [], []
    for word in words[1:]:
        if word == "&" or word in ALLOWED_PROPER_WORDS or word.isupper() or word[0].isdigit():
            continue
        if word.lower() in MINOR_WORDS:
            if word[0].isupper():
                capped.append(word)
            continue
        if TITLE_CASE_WORD.match(word):
            capped.append(word)
        elif word[0].islower():
            lower_major.append(word)
    return bool(capped) and not lower_major


def glossary_tell(text, path=""):
    """Return a glossary synonym tell if text uses a 'Do not use' term from docs/GLOSSARY.md."""
    for pattern, preferred in GLOSSARY_SYNONYMS:
        match = pattern.search(text)
        if match:
            return f"glossary synonym ({match.group(0)}): use {preferred}"
    if not path.startswith("apps/base/tiling/") and not WORKSPACE_TILING_CONTEXT.search(text):
        for pattern in WORKSPACE_FOR_TENANT:
            match = pattern.search(text)
            if match:
                return f"glossary synonym ({match.group(0)}): use tenant (workspace means pages open side by side)"
    return None


def tells(text, path=""):
    """Return (word_count, warning_tells, failure_tells) for one UI string."""
    found = []
    failures = []
    words = len(WORD.findall(text))
    if path not in REFUSAL_ALLOWED_PATHS and REFUSAL.search(text):
        failures.append(REFUSAL_MESSAGE)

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
    if COMMA_SO.search(text):
        found.append("', so ' joining clauses")
    if words > 6:
        internal = INTERNAL.search(text)
        if internal:
            found.append(f"internal word ({internal.group(0)})")
    dotted = find_dotted_key(text) if words >= 3 else None
    if dotted:
        found.append(f"internal key in prose ({dotted})")
    jargon_text = DOTTED_KEY.sub(" ", text) if dotted else text
    jargon = JARGON.search(jargon_text)
    if jargon:
        found.append(f"jargon ({jargon.group(0)})")
    synonym = glossary_tell(text, path)
    if synonym:
        found.append(synonym)
    if is_title_case(text):
        found.append("Title Case in label")
    us = US_SPELLING.search(text)
    if us:
        found.append(f"US spelling ({us.group(0)})")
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
    return words, found, failures


def candidates(path, source):
    if path.endswith(".html"):
        for line, text in template_texts(source):
            yield line, text
    elif path.endswith(".rs"):
        seen = set()
        for line, prefix, text in rust_strings(source):
            if INLINE_TEMPLATE.search(prefix) and ("{%" in text or "<" in text):
                for sub_line, sub_text in template_texts(text):
                    key = (line + sub_line - 1, sub_text)
                    if key not in seen:
                        seen.add(key)
                        yield key
                continue
            json_key = re.search(r'"\s*(?:description|title|message|label)\s*"\s*:\s*$', prefix)
            if json_key:
                continue
            is_say = bool(SAY_CALL.search(prefix))
            is_ui_field = bool(UI_FIELDS.search(prefix) or UI_CONSTANTS.search(prefix))
            is_short_ui = bool(SHORT_UI_FIELDS.search(prefix))
            if (is_ui_field or is_say) and prose(text):
                key = (line, text)
                if key not in seen:
                    seen.add(key)
                    yield key
            elif (is_short_ui or is_say) and short_ui_text(text):
                key = (line, text)
                if key not in seen:
                    seen.add(key)
                    yield key
            elif path not in REFUSAL_ALLOWED_PATHS and REFUSAL.search(text):
                # Catch hand-typed permission refusals anywhere in Rust strings
                # (for example `#[error("You do not have permission...")]` or `Err("...")`).
                key = (line, text)
                if key not in seen:
                    seen.add(key)
                    yield key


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
            _, found, failures = tells(text, path)
            combined = failures + found
            if combined:
                warnings.append((path, line, re.sub(r"\s+", " ", text), combined))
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
    parser.add_argument(
        "--warn-only",
        action="store_true",
        help="Report all findings (including hand-typed permission refusals) as warnings and exit 0.",
    )
    args = parser.parse_args()
    if args.whole_tree:
        report_whole_tree()
    base = resolve_base(args.base)
    require_apps_root = os.path.isdir(ROOT)
    warnings, failures, checked = [], [], 0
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
            _, found, hard = tells(text, path)
            normalized = re.sub(r"\s+", " ", text)
            if hard:
                if args.warn_only:
                    found = hard + found
                else:
                    failures.append((path, line, normalized, hard))
            if found:
                warnings.append((path, line, normalized, found))
    body = os.environ.get("PR_BODY")
    section = ""
    if body is not None:
        match = re.search(r"^##\s+Interface copy\s*$(.*?)(?=^##\s|\Z)", body.replace("\r", ""), re.S | re.M)
        section = match.group(1) if match else ""
    error_summary = []
    for path, line, text, hard in failures:
        tell = "; ".join(hard)
        print(f"::error file={path},line={line}::{tell}: {text}")
        error_summary.append(f"- `{path}:{line}`: {tell} - \"{text}\"")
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
    if (error_summary or summary) and os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            if error_summary:
                out.write("### Interface copy errors\n" + "\n".join(error_summary) + "\n")
            if summary:
                out.write("### Interface copy warnings\n" + "\n".join(summary) + "\n")
    if failures:
        print(
            f"interface-copy: {checked} string(s) checked, {len(warnings)} warned, "
            f"{unanswered} not answered, {len(failures)} error(s). "
            "Fix hand-typed permission refusals with bilibi_ui::forbidden."
        )
        sys.exit(1)
    note = (
        "Warning only (--warn-only); this check exits 0."
        if args.warn_only
        else "This check never fails on warnings; answer each warning under '## Interface copy' in the pull request body."
    )
    print(f"interface-copy: {checked} string(s) checked, {len(warnings)} warned, {unanswered} not answered. {note}")


if __name__ == "__main__":
    main()
