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


def run(repo, *args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        cwd=repo,
        capture_output=True,
        text=True,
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


if __name__ == "__main__":
    test_platform()
    test_domain_repository()
    print("interface-copy_test: ok")
