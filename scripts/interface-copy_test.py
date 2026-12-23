#!/usr/bin/env python3
"""Check interface-copy.py --whole-tree, and that the per-diff mode still warns only on added lines.

The copy script does not run inside Bilibi, so this exercises the command on disposable checkouts.
"""
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("interface-copy.py")

GIT = ["git", "-c", "user.name=Copy Check", "-c", "user.email=copy-check@example.com"]


def git(repo, *args):
    subprocess.run([*GIT, *args], cwd=repo, check=True, capture_output=True, text=True)


def write(repo, path, text):
    dest = Path(repo) / path
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(text, encoding="utf-8")


def run(repo, *args, env=None):
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        cwd=repo,
        capture_output=True,
        text=True,
        env=env,
    )


def check(condition, result, message):
    if condition:
        return
    sys.stderr.write(f"{message}\n--- stdout ---\n{result.stdout}\n--- stderr ---\n{result.stderr}\n")
    sys.exit(1)


def groups(stdout):
    grouped = {}
    current = None
    for line in stdout.splitlines():
        if line.startswith("interface-copy:") or not line:
            continue
        if line.startswith("  "):
            grouped[current].append(line)
        else:
            current = line
            grouped[current] = []
    return grouped


def platform_checkout(repo):
    write(
        repo,
        ".gitignore",
        "/apps/domains/*\n!/apps/domains/Cargo.toml\n/apps/extensions/*\n!/apps/extensions/Cargo.toml\n",
    )
    write(
        repo,
        "apps/base/sample/templates/page.html",
        '<p>Save the company. You can change it later.</p>\n'
        '<p subtitle="The system stores this for the tenant.">Stored</p>\n',
    )
    write(
        repo,
        "apps/base/sample/src/page.rs",
        "fn labels() {\n"
        '    let hint = "Choose the right scope for this company record.";\n'
        '    let note = "The system lets you edit the scope of this record.";\n'
        "}\n",
    )
    write(repo, "apps/base/sample/templates/clean.html", '<p hint="Type the company name."></p>\n')
    write(
        repo,
        "apps/base/sample/fixtures/skip.html",
        '<p subtitle="Rest assured the skipped fixture stays unchanged today."></p>\n',
    )
    write(
        repo,
        "docs/page.html",
        '<p subtitle="This page explains how the filter relates to the top bar today."></p>\n',
    )
    git(repo, "init", "-b", "main")
    git(repo, "add", ".gitignore", "apps/base/sample", "docs/page.html")
    git(repo, "commit", "-m", "base")
    git(repo, "checkout", "-b", "change")
    write(
        repo,
        "apps/base/sample/templates/added.html",
        '<p hint="Nothing is changed until you save this."></p>\n',
    )
    git(repo, "add", "apps/base/sample/templates/added.html")
    git(repo, "commit", "-m", "add a hint")
    write(repo, "apps/domains/sample/bilibi.container.toml", 'id = "sample"\nlayer = "domain"\n')
    write(
        repo,
        "apps/domains/sample/templates/page.html",
        '<p hint="Save the name; keep the old code."></p>\n',
    )
    write(repo, "apps/extensions/sample/bilibi.container.toml", 'id = "sample"\nlayer = "extension"\n')
    write(
        repo,
        "apps/extensions/sample/templates/page.html",
        '<p hint="Pick one company - the rest stay put."></p>\n',
    )
    write(
        repo,
        "apps/base/sample/templates/draft.html",
        '<p hint="Please note this stays visible on the page today."></p>\n',
    )


def test_platform():
    with tempfile.TemporaryDirectory(prefix="interface-copy-") as repo:
        platform_checkout(repo)
        listed = subprocess.run(
            ["git", "ls-files"], cwd=repo, check=True, capture_output=True, text=True
        ).stdout
        if "apps/domains/sample/templates/page.html" in listed:
            sys.exit("domain fixture was tracked; the whole-tree test would not prove the filesystem walk")
        if "apps/base/sample/templates/draft.html" in listed:
            sys.exit("draft fixture was tracked")

        diff = run(repo, "--base", "main")
        check(diff.returncode == 0, diff, "per-diff mode failed")
        check(diff.stderr == "", diff, "per-diff mode wrote to stderr")
        check("whole tree" not in diff.stdout, diff, "per-diff mode ran the whole tree")
        check(
            '::warning file=apps/base/sample/templates/added.html,line=1::'
            "unasked reassurance (Nothing is changed): Nothing is changed until you save this."
            in diff.stdout,
            diff,
            "per-diff mode missed the added hint",
        )
        check("Save the company. You can change it later." not in diff.stdout, diff, "per-diff mode warned on an unchanged string")
        check("Save the name; keep the old code." not in diff.stdout, diff, "per-diff mode read a gitignored mount")
        check("Please note this stays visible" not in diff.stdout, diff, "per-diff mode read an untracked file")
        check(
            "interface-copy: 1 string(s) checked, 1 warned, 0 not answered." in diff.stdout,
            diff,
            "per-diff summary changed",
        )

        whole = run(repo, "--whole-tree", "--base", "main")
        check(whole.returncode == 0, whole, "whole-tree mode failed")
        check(whole.stderr == "", whole, "whole-tree mode wrote to stderr")
        found = groups(whole.stdout)
        expected = [
            "apps/base/sample/src/page.rs",
            "apps/base/sample/templates/added.html",
            "apps/base/sample/templates/draft.html",
            "apps/base/sample/templates/page.html",
            "apps/domains/sample/templates/page.html",
            "apps/extensions/sample/templates/page.html",
        ]
        check(list(found) == expected, whole, f"grouping was {list(found)}")
        check(
            found["apps/base/sample/templates/page.html"]
            == [
                '  1: more than one sentence: "Save the company. You can change it later."',
                '  2: talks about the system (The system): "The system stores this for the tenant."',
            ],
            whole,
            "page.html findings were not grouped in line order",
        )
        check(
            found["apps/base/sample/src/page.rs"]
            == ['  2: internal word (scope): "Choose the right scope for this company record."'],
            whole,
            "rust hint was not reported, or a non-UI string was",
        )
        check(
            found["apps/domains/sample/templates/page.html"]
            == ['  1: semicolon chain or dash clause: "Save the name; keep the old code."'],
            whole,
            "mounted domain string missing",
        )
        check(
            found["apps/extensions/sample/templates/page.html"]
            == ['  1: semicolon chain or dash clause: "Pick one company - the rest stay put."'],
            whole,
            "mounted extension string missing",
        )
        check(
            found["apps/base/sample/templates/added.html"]
            == ['  1: unasked reassurance (Nothing is changed): "Nothing is changed until you save this."'],
            whole,
            "added hint missing from the whole tree",
        )
        check(
            found["apps/base/sample/templates/draft.html"]
            == [
                '  1: talks about the system (Please note): "Please note this stays visible on the page today."'
            ],
            whole,
            "untracked hint missing from the whole tree",
        )
        for absent in (
            "Type the company name.",
            "Rest assured the skipped fixture",
            "how the filter relates",
            "lets you edit the scope",
            "apps/base/sample/fixtures/skip.html",
            "docs/page.html",
        ):
            check(absent not in whole.stdout, whole, f"whole-tree reported {absent}")
        check(
            "interface-copy: whole tree, 9 string(s) checked, 7 warned in 6 file(s). "
            "Mounted domains: sample. Mounted extensions: sample. "
            "Warning only; this check never fails."
            in whole.stdout,
            whole,
            "whole-tree summary changed",
        )


def test_domain_repository():
    with tempfile.TemporaryDirectory(prefix="interface-copy-domain-") as repo:
        git(repo, "init", "-b", "main")
        write(repo, "templates/page.html", '<p hint="Save the name; keep the old code."></p>\n')
        write(
            repo,
            "fixtures/skip.html",
            '<p hint="Rest assured the domain fixture stays unchanged today."></p>\n',
        )
        whole = run(repo, "--whole-tree")
        check(whole.returncode == 0, whole, "domain whole-tree mode failed")
        check(whole.stderr == "", whole, "domain whole-tree mode wrote to stderr")
        found = groups(whole.stdout)
        check(list(found) == ["templates/page.html"], whole, f"domain grouping was {list(found)}")
        check("Save the name; keep the old code." in found["templates/page.html"][0], whole, "domain string missing")
        check("Rest assured the domain fixture" not in whole.stdout, whole, "domain fixtures were scanned")
        check("Mounted domains:" not in whole.stdout, whole, "a domain checkout was described as the Platform")
        check(
            "interface-copy: whole tree, 1 string(s) checked, 1 warned in 1 file(s). "
            "Warning only; this check never fails."
            in whole.stdout,
            whole,
            "domain summary changed",
        )


def test_extractors_and_refusals():
    import os

    with tempfile.TemporaryDirectory(prefix="interface-copy-extract-") as repo:
        write(repo, "apps/base/sample/templates/base.html", "<p>Ready</p>\n")
        git(repo, "init", "-b", "main")
        git(repo, "add", "apps/base/sample/templates/base.html")
        git(repo, "commit", "-m", "base")
        git(repo, "checkout", "-b", "change")

        # 1. HTML consequence=, detail=, confirm= + template tag boundary safety
        write(
            repo,
            "apps/base/sample/templates/confirm.html",
            '{% call dialog::confirm_dialog(id="d", consequence="Remove this workspace?", '
            'detail="Personal copies are unaffected. This cannot be undone.", '
            'confirm="Delete All") %}{% endcall %}\n'
            '<button class="{% if on %}active{% endif %} transition-colors">Save</button>\n'
            "{% call ui::button() %}Cancel{% endcall %}{% call ui::button() %}Save{% endcall %}\n",
        )
        # 2. Rust ConfirmDialog fields, inline Askama template, single-line and wrapped .say(...)
        write(
            repo,
            "apps/base/sample/src/web.rs",
            "#[template(\n"
            '    source = r#"{% call dialog::confirm_dialog(id="i", consequence="End access?", '
            'detail="No second-factor check is needed.", confirm="Revoke") %}{% endcall %}"#,\n'
            '    ext = "html"\n'
            ")]\n"
            "struct Inline;\n"
            "fn demo() {\n"
            "    let _ = ConfirmDialog {\n"
            '        consequence: "Remove from this workspace?",\n'
            '        detail: "The draft is replaced. Nothing changes for runs.",\n'
            '        confirm: "Delete Item",\n'
            "    };\n"
            '    self.say(StatusKind::Info, "Customize this view, so it matches.");\n'
            "    self.say(\n"
            "        StatusKind::Success,\n"
            "        format!(\n"
            '            "Received {}. Choose it below to install it.",\n'
            "            name\n"
            "        ),\n"
            "    );\n"
            "}\n",
        )
        # 3. Canonical helper files are allowed to contain "You do not have permission"
        write(
            repo,
            "apps/base/ui/src/feedback.rs",
            'pub fn forbidden(action: &str) -> String { format!("You do not have permission to {action}.") }\n',
        )
        write(
            repo,
            "apps/base/ui/src/lists.rs",
            'pub fn forbidden_text() -> &\'static str { "You do not have permission to open this." }\n',
        )
        git(repo, "add", "apps/")
        git(repo, "commit", "-m", "extractors and canonical helpers")

        res = run(repo, "--base", "main")
        check(res.returncode == 0, res, "canonical helper files should not fail refusal check")
        for expected in (
            "glossary synonym (this workspace)",
            "more than one sentence: Personal copies are unaffected. This cannot be undone.",
            "Title Case in label: Delete All",
            "glossary synonym (second-factor): use 2FA",
            "unasked reassurance (Nothing changes)",
            "Title Case in label: Delete Item",
            "US spelling (Customize)",
            "', so ' joining clauses",
            "more than one sentence: Received {}. Choose it below to install it.",
        ):
            check(expected in res.stdout, res, f"missing expected tell: {expected}")
        for unexpected in (
            "transition-colors",
            "Cancel Save",
            "apps/base/ui/src/feedback.rs",
            "apps/base/ui/src/lists.rs",
        ):
            check(unexpected not in res.stdout, res, f"unexpected false positive: {unexpected}")

        # 4. Hand-typed refusal outside feedback.rs / lists.rs fails in default mode
        write(
            repo,
            "apps/core/sample/src/lib.rs",
            '#[error("You do not have permission to change this record.")]\n'
            "struct Denied;\n",
        )
        write(
            repo,
            "apps/core/sample/templates/denied.html",
            "<p>you do not have permission to view this.</p>\n",
        )
        git(repo, "add", "apps/core/sample")
        git(repo, "commit", "-m", "add hand-typed refusals")

        fail = run(repo, "--base", "main")
        check(fail.returncode == 1, fail, "hand-typed refusal must fail without --warn-only")
        check(
            "::error file=apps/core/sample/src/lib.rs,line=1::hand-typed permission refusal: use bilibi_ui::forbidden"
            in fail.stdout,
            fail,
            "missing ::error for Rust hand-typed refusal",
        )
        check(
            "::error file=apps/core/sample/templates/denied.html,line=1::hand-typed permission refusal: use bilibi_ui::forbidden"
            in fail.stdout,
            fail,
            "missing ::error for HTML hand-typed refusal",
        )

        # 5. --warn-only downgrades refusal errors to warnings, writes summary, and exits 0
        summary_file = Path(repo) / "step-summary.md"
        env = dict(os.environ, GITHUB_STEP_SUMMARY=str(summary_file))
        warn = run(repo, "--warn-only", "--base", "main", env=env)
        check(warn.returncode == 0, warn, "--warn-only must exit 0 even with hand-typed refusals")
        check("::error " not in warn.stdout, warn, "--warn-only must not emit ::error")
        check(
            "::warning file=apps/core/sample/src/lib.rs,line=1::hand-typed permission refusal: use bilibi_ui::forbidden"
            in warn.stdout,
            warn,
            "--warn-only must emit ::warning for hand-typed refusals",
        )
        summary_text = summary_file.read_text(encoding="utf-8")
        check("### Interface copy warnings" in summary_text, warn, "missing summary header")
        check("apps/core/sample/src/lib.rs:1" in summary_text, warn, "missing refusal line in summary")


def test_rules_and_false_positive_guards():
    with tempfile.TemporaryDirectory(prefix="interface-copy-rules-") as repo:
        write(repo, "apps/base/sample/templates/base.html", "<p>Ready</p>\n")
        git(repo, "init", "-b", "main")
        git(repo, "add", "apps/base/sample/templates/base.html")
        git(repo, "commit", "-m", "base")
        git(repo, "checkout", "-b", "change")

        # Should trigger each new rule
        write(
            repo,
            "apps/base/sample/templates/should_flag.html",
            # Glossary synonyms
            "<p>Select an organisation to continue.</p>\n"
            "<p>Turn on two-factor sign-in for your staff.</p>\n"
            "<p>Enter the second factor code from your phone.</p>\n"
            "<p>Paste this into your AI app to connect.</p>\n"
            "<p>Check all workspaces before continuing.</p>\n"
            "<p>Join workspace</p>\n"
            # Jargon list (all 10 terms)
            "<p>Only mounted modules appear here.</p>\n"
            "<p>Tenant is not provisioned yet.</p>\n"
            "<p>Audit rows are immutable once written.</p>\n"
            "<p>Keep retained rows after purge.</p>\n"
            "<p>First column is frozen on phones.</p>\n"
            "<p>Inspect the request payload here.</p>\n"
            "<p>Download the build artifact now.</p>\n"
            "<p>Retries are idempotent across calls.</p>\n"
            "<p>Stored audit evidence stays visible.</p>\n"
            "<p>Configure the phone adapter settings.</p>\n"
            # ', so '
            "<p>No sessions match, so try another filter.</p>\n"
            # Dotted setting / operation keys
            "<p>Raise artifacts.max_bytes before uploading large files.</p>\n"
            "<p>Check privacy.field.reveal before opening records.</p>\n"
            # Title Case labels
            "<h2>All Events</h2>\n"
            "<button>Create Role</button>\n"
            "<h2>User Management</h2>\n"
            "<button>Set Up</button>\n"
            "<h2>SQL Query</h2>\n"
            "<button>Add Tenant</button>\n"
            "<h2>Roles & Permissions</h2>\n"
            # US spelling
            "<p>Customize your table columns.</p>\n"
            "<p>Customized layouts stay personal.</p>\n"
            "<p>Customizing columns takes one click.</p>\n"
            "<p>Open column customization here.</p>\n"
            "<p>Finalize the draft before sending.</p>\n"
            "<p>Finalized bills lock their dates.</p>\n"
            "<p>Finalizing takes a moment.</p>\n"
            "<p>Finalization completes the run.</p>\n"
            "<p>Update localization settings here.</p>\n"
            "<p>Open the aging report today.</p>\n"
            "<p>Your organization set this default.</p>\n"
            "<p>Pick a badge color below.</p>\n"
            "<p>This order was canceled yesterday.</p>\n",
        )

        # Must NOT trigger false positives
        write(
            repo,
            "apps/base/sample/templates/should_pass.html",
            # Vendor / supplier intentionally not flagged yet
            "<p>Choose a vendor for this purchase order.</p>\n"
            "<p>Choose a supplier for this purchase order.</p>\n"
            # Legitimate tiling workspace
            "<p>Open records side by side in a tiled workspace.</p>\n"
            "<p>Shared workspaces</p>\n"
            "<p>Workspace</p>\n"
            # ', so far' is not two joined sentences
            "<p>No errors, so far.</p>\n"
            # Non-key dotted tokens: domains, abbreviations, decimals, versions, files, emails
            "<p>Use shop.example.com or try.bilibi.localhost for testing.</p>\n"
            "<p>Send mail to team@acme.example.test when ready.</p>\n"
            "<p>Enter a company name, e.g. Acme Sdn. Bhd. or i.e. trading name.</p>\n"
            "<p>Works with v1.0 and totals 0.00 in report.csv today.</p>\n"
            # Allowed proper names, acronyms, single words, sentence-start proper nouns
            "<h2>Tenant Admin</h2>\n"
            "<h2>User Viewer</h2>\n"
            "<a>Back to Design Library</a>\n"
            "<button>Export to CSV</button>\n"
            "<button>Open in Excel</button>\n"
            "<button>Connect GitHub</button>\n"
            "<button>Send Email</button>\n"
            "<button>Save</button>\n"
            "<p>Bilibi is ready.</p>\n"
            "<h2>Monday morning</h2>\n"
            "<h2>A. Foundations</h2>\n"
            "<button>Save to disk</button>\n"
            # UK spellings
            "<p>Customise, finalise, localisation, ageing, colour and cancelled are fine.</p>\n",
        )
        write(
            repo,
            "apps/base/tiling/templates/workspace.html",
            "<p>Remove this workspace from the shared bar.</p>\n",
        )
        git(repo, "add", "apps/")
        git(repo, "commit", "-m", "rules and guards")

        res = run(repo, "--base", "main")
        check(res.returncode == 0, res, "warnings-only diff should exit 0")
        check("should_pass.html" not in res.stdout, res, "false positive in should_pass.html")
        check("apps/base/tiling/templates/workspace.html" not in res.stdout, res, "false positive in apps/base/tiling/")

        # Verify every line of should_flag.html was flagged!
        expected_lines = len(
            (Path(repo) / "apps/base/sample/templates/should_flag.html").read_text(encoding="utf-8").splitlines()
        )
        flagged_lines = set()
        for out_line in res.stdout.splitlines():
            prefix = "::warning file=apps/base/sample/templates/should_flag.html,line="
            if out_line.startswith(prefix):
                num = int(out_line[len(prefix):].split("::", 1)[0])
                flagged_lines.add(num)
        missing = sorted(set(range(1, expected_lines + 1)) - flagged_lines)
        check(not missing, res, f"should_flag.html missed lines: {missing}")

        # Verify key tell labels appeared
        for expected in (
            "glossary synonym (organisation): use company or tenant",
            "glossary synonym (two-factor): use 2FA",
            "glossary synonym (second factor): use 2FA",
            "glossary synonym (AI app): use AI bot",
            "glossary synonym (all workspaces): use tenant",
            "glossary synonym (Join workspace): use tenant",
            "jargon (mounted)",
            "jargon (provisioned)",
            "jargon (immutable)",
            "jargon (retained)",
            "jargon (frozen)",
            "jargon (payload)",
            "jargon (artifact)",
            "jargon (idempotent)",
            "jargon (evidence)",
            "jargon (adapter)",
            "', so ' joining clauses",
            "internal key in prose (artifacts.max_bytes)",
            "internal key in prose (privacy.field.reveal)",
            "Title Case in label: All Events",
            "Title Case in label: Create Role",
            "Title Case in label: User Management",
            "Title Case in label: Set Up",
            "Title Case in label: SQL Query",
            "Title Case in label: Add Tenant",
            "Title Case in label: Roles & Permissions",
            "US spelling (Customize)",
            "US spelling (Finalize)",
            "US spelling (localization)",
            "US spelling (aging)",
            "US spelling (organization)",
            "US spelling (color)",
            "US spelling (canceled)",
        ):
            check(expected in res.stdout, res, f"missing expected tell: {expected}")


if __name__ == "__main__":
    test_platform()
    test_domain_repository()
    test_extractors_and_refusals()
    test_rules_and_false_positive_guards()
    print("interface-copy_test: ok")
