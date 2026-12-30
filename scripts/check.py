#!/usr/bin/env python3
"""Check a change as CI does: `./bilibi check`.

It checks every Domain and Extension mounted here, and the Platform itself when
nothing is mounted or the Platform has changes of its own (what mounting
rewrites is not one). `scripts/domain-ci.sh` calls the same steps, so a pass here
is a pass there:

    prepare   discovery, the stylesheet and Cargo.lock; for the Platform also contrast
    rules     the source rules below and scripts/db-hosts.py (seconds, no compile);
              when the Platform is checked, also its own maps and catalogue
    lint      rustfmt, and Clippy with warnings as errors
    test      the small tests of money and permission rules (AGENTS.md, Checks): in CI
              and when named, all of them; else those in the crates the change edits

A source rule never fails on a problem that was already there. It reads the
files as they are now and as they were where the branch left its main branch,
and fails only on what the change adds. In CI, a commit already on the main
branch is compared with the one before the push, or else with its first parent;
a repository the run only mounts is compared with itself, so it is only reported. Nothing is recorded in a file, so the
number of old problems can only fall, and a rule added to the Platform later
does not break a Domain that moves to it. A line that moved to another file, or
was edited and still breaks the rule, is not new.

Usage: check.py [prepare] [rules] [lint] [test] [--all] [--release]
  --all      also list the old problems, to fix them
  --release  run the small tests on a release build, to reuse one CI made
"""
import argparse
from collections import Counter
from functools import cache
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tomllib
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
STEPS = ("prepare", "rules", "lint", "test")
CONTAINER_FILE = "bilibi.container.toml"
SUFFIXES = (".rs", ".html", ".sql", ".js", ".mjs", ".ts", "Cargo.toml")
COMMENT = ("//", "/*", "*")
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
IN_CI = os.environ.get("GITHUB_ACTIONS") == "true"


class Problem(NamedTuple):
    path: str
    line: int
    text: str
    message: str


# --- The source rules -------------------------------------------------------
# Each takes the files of one repository ({path: text}) and yields its problems.
# It is asked twice, before and after the change; what did not change is read once.


@cache
def script(name):
    """A rule that is also a script of its own, such as scripts/page-spacing.py."""
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def per_file(problems):
    """A rule that reads each file alone: `problems(path, text)` gives (line, message)."""
    @cache
    def one(path, text):
        found = problems(path, text)
        lines = text.splitlines() if found else []
        return [Problem(path, number, lines[number - 1].strip(), message) for number, message in found]

    return lambda files: [problem for path, text in files.items() for problem in one(path, text)]


@cache
def crate_columns(files):
    files = dict(files)
    return [Problem(path, number, files[path].splitlines()[number - 1].strip(), message)
            for path, number, message in script("list-columns").check(files)]


def list_columns(files):
    # The Platform's own lists are in Base and Core; a mounted repository has neither folder.
    depth = 3 if any(path.startswith("apps/base/") for path in files) else 1
    crates = {}
    for path, text in files.items():
        if depth == 1 or path.startswith(("apps/base/", "apps/core/")):
            crates.setdefault(tuple(path.split("/")[:depth]), []).append((path, text))
    return [problem for crate in crates.values() for problem in crate_columns(tuple(crate))]


def pattern(expression, suffixes, message, skip=()):
    expression = re.compile(expression)

    def problems(path, text):
        if not path.endswith(suffixes) or path.startswith(skip) or not expression.search(text):
            return []
        return [(number, message) for number, line in enumerate(text.splitlines(), 1)
                if not line.strip().startswith(COMMENT) for _ in expression.findall(line)]

    return per_file(problems)


ESCAPES = re.compile(r"#!?\[\s*allow\(|\bunsafe\s*(?:\{|fn\b|impl\b|extern\b)")


def lints(files):
    """Module crates outside the Platform's lints, and what Clippy would refuse in them.

    Discovery already refuses a Platform crate without them, so this finds nothing there.
    """
    for manifest in [path for path in files if path.count("/") == 1 and path.endswith("/Cargo.toml")]:
        try:
            declared = tomllib.loads(files[manifest])
        except tomllib.TOMLDecodeError:
            continue  # Cargo says what is wrong with it.
        if declared.get("lints", {}).get("workspace") is True:
            continue
        name = declared.get("package", {}).get("name", manifest)
        yield Problem(manifest, 1, name, f"{name} does not use the Platform's code checks. Add `[lints]` and "
                      "`workspace = true` to its Cargo.toml, so Clippy refuses unsafe code and an `#[allow]` without a reason.")
        folder = manifest.removesuffix("Cargo.toml")
        for path, text in files.items():
            if path.startswith(folder) and path.endswith(".rs"):
                for number, line in enumerate(text.splitlines(), 1):
                    if (escape := ESCAPES.search(line)) and not line.strip().startswith(COMMENT):
                        yield Problem(path, number, line.strip(),
                                      "Use `#[expect(<lint>, reason = \"<why>\")]` instead of `#[allow]`: an `expect` fails "
                                      "once it is no longer needed." if escape[0].startswith("#") else "Write this without unsafe code.")


UI = ("apps/base/ui/",)
RULES = [
    ("crates or exceptions outside the Platform's lints", lints),
    ("forbidden code", per_file(lambda *file: script("forbidden-code").problems(*file))),
    ("record controls and headings", per_file(lambda *file: script("ui-controls").problems(*file))),
    ("lists that do not name their table", list_columns),
    ("hand-written gaps", per_file(lambda *file: script("page-spacing").problems(*file))),
    ("money rounded outside the shared rule", per_file(lambda *file: script("money-rounding").problems(*file))),
    ("business dates read from the UTC day", per_file(lambda *file: script("company-day").problems(*file))),
    ("`Html::raw`", pattern(
        r"\bHtml::raw\(", (".rs",),
        "`Html::raw` skips escaping and is for shared components in `base/ui`. Render a component "
        "(apps/base/ui/README.md) or use `Html::text`; hand-built markup has already shipped unbalanced tags (#331).", UI)),
    ("`|safe`", pattern(
        r"\|\s*safe\b", (".html", ".rs"),
        "`|safe` is not needed: pass an `Html` value, which Askama already trusts. A `String` marked safe is an escaping hole.", UI)),
    ("temporary page-write allowances", pattern(
        r"\bPending::Temporary\b", (".rs",),
        "A `Pending` allowance lets a page write skip its operation contract. Declare the write in `PageWrites` and call "
        "`PageContracts::submit`, so agents, bulk runs and rules pass the same checks (ADR 01).",
        # These define and consume the variants.
        ("apps/base/module_registry/", "apps/base/agent_api/src/page.rs"))),
    ("hand-written LIKE escaping", pattern(
        r"""replace\(\s*'%',\s*"\\\\%"|matches!\(\w+, '%' \| '_'""", (".rs",),
        "Use `bilibi_database::like_contains(text)` (or `escape_like` for a prefix). Hand-written copies forgot `\\` "
        "or dropped `%` and `_`, so people could not search for them (#1672).",
        ("apps/base/database/",))),
]


# --- What a change adds -----------------------------------------------------


def git(repository, *args, check=True):
    done = subprocess.run(["git", "-C", str(repository), *args], capture_output=True)
    if done.returncode and check:
        raise SystemExit(f"check: git {args[0]} failed in {repository}: {done.stderr.decode().strip()}")
    return "" if done.returncode else done.stdout.decode(errors="replace")


def files_now(repository):
    """The working tree, with uncommitted and new files."""
    files = {}
    for path in git(repository, "ls-files", "-z", "--cached", "--others", "--exclude-standard").split("\0"):
        if path.endswith(SUFFIXES) and (repository / path).is_file():
            files[path] = (repository / path).read_text(encoding="utf-8", errors="replace")
    return files


def files_at(repository, commit):
    entries = [line.partition("\t") for line in git(repository, "ls-tree", "-r", "-z", commit).split("\0") if line]
    wanted = [(path, head.split()[2]) for head, _, path in entries if path.endswith(SUFFIXES) and " blob " in head]
    done = subprocess.run(["git", "-C", str(repository), "cat-file", "--batch"], check=True, capture_output=True,
                          input="".join(f"{blob}\n" for _, blob in wanted).encode()).stdout
    files, at = {}, 0
    for path, _ in wanted:
        header = done.index(b"\n", at)
        size = int(done[at:header].split()[2])
        files[path] = done[header + 1 : header + 1 + size].decode("utf-8", errors="replace")
        at = header + size + 2
    return files


def triggered(repository):
    """Whether this CI run is about a change to this repository, and not one that only mounts it."""
    origin = git(repository, "remote", "get-url", "origin", check=False).strip().removesuffix(".git").lower()
    return origin.endswith("/" + os.environ.get("GITHUB_REPOSITORY", "").lower())


def base_commit(repository):
    """Where this branch left its main branch, or None when this checkout cannot say.

    In CI a repository the run only mounts has no change to judge: a released version never blocks the Platform.
    """
    if IN_CI and not triggered(repository):
        return "HEAD"
    head = git(repository, "rev-parse", "HEAD").strip()
    named = os.environ.get("GITHUB_BASE_REF")
    for ref in ([f"origin/{named}"] if named else []) + ["origin/HEAD", "origin/main", "main"]:
        commit = git(repository, "merge-base", ref, "HEAD", check=False).strip()
        if commit and not (IN_CI and commit == head):
            return commit
    # CI checks a pull request out as one merge commit without its history. Its first parent is the main branch.
    parents = [line.split()[1] for line in git(repository, "cat-file", "-p", "HEAD").splitlines() if line.startswith("parent ")]
    if IN_CI or len(parents) == 2:
        earlier = parents[:1]
        if IN_CI and os.environ.get("GITHUB_EVENT_NAME") == "push":
            before = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())["before"]
            if before.strip("0"):  # All zeros: a new branch or tag, so there is no earlier push.
                earlier = [before]
        for commit in earlier:
            if not git(repository, "cat-file", "-t", commit, check=False):
                git(repository, "fetch", "--quiet", "--depth=1", "origin", commit, check=False)
            if git(repository, "cat-file", "-t", commit, check=False):
                return commit
    return EMPTY_TREE if IN_CI and not parents else None


def added(before, after):
    """The problems in `after` with no match in `before`: the same line, the line moved, or a line edited in its file that still breaks the same way."""
    for same in (lambda p: (p.path, p.text)), (lambda p: p.text), (lambda p: (p.path, p.message)):
        both = Counter(map(same, before)) & Counter(map(same, after))
        rest = []
        for problems in before, after:
            matched, left = both.copy(), []
            for problem in problems:
                if matched[same(problem)]:
                    matched[same(problem)] -= 1
                else:
                    left.append(problem)
            rest.append(left)
        before, after = rest
    return after


def containers():
    return [marker.parent for layer in ("domains", "extensions")
            for marker in sorted((ROOT / "apps" / layer).glob(f"*/{CONTAINER_FILE}"))]


def changed_files(repository):
    """The files the change adds, edits or removes, committed or not; None when this checkout cannot say."""
    base = base_commit(repository)
    if not base:
        return None
    changed = git(repository, "diff", "--name-only", "--no-renames", "-z", base)
    changed += git(repository, "ls-files", "-z", "--others", "--exclude-standard")
    return set(changed.split("\0")) - {""}


def platform_changed():
    """Whether the Platform checkout has changes of its own, beyond what mounting rewrites."""
    changed = changed_files(ROOT)
    if changed is None:
        return True
    rewritten = {"Cargo.lock", *(f"apps/{layer}/{file}" for layer in ("base", "core", "domains", "extensions")
                                 for file in ("Cargo.toml", "src/lib.rs"))}
    return bool(changed - rewritten)


def platform_judged():
    return not containers() or platform_changed()


def show(level, repository, problem):
    if IN_CI:
        print(f"::{level} file={problem.path},line={problem.line}::{problem.message}")
    else:
        where = (repository / problem.path).relative_to(ROOT)
        print(f"  {where}:{problem.line}: {problem.message}")


def check_rules(repositories, list_all):
    """Print each repository's counts and what its change adds; return how many problems are new."""
    total = 0
    for repository in repositories:
        name = "Bilibi" if repository == ROOT else str(repository.relative_to(ROOT))
        if repository != ROOT and Path(git(repository, "rev-parse", "--show-toplevel").strip()) != repository.resolve():
            raise SystemExit(f"check: {name} is not its own Git checkout. Mount it with git clone.")
        now, base = files_now(repository), base_commit(repository)
        if IN_CI and not base:
            raise SystemExit(f"check: {name}: this checkout does not have the commit your change starts from, so new "
                             "problems cannot be told apart. Set `fetch-depth: 0` on the checkout step. After a force "
                             "push the replaced commit may be gone; the next push is checked normally.")
        then = files_at(repository, base) if base else now
        summary = [f"### {name}: source rules", "| Problem | Before | Now |", "| --- | --- | --- |"]
        print(f"{name}, " + (f"compared with {base[:12]}:" if base else "old and new problems together:"))
        if not base:
            print("  This checkout does not have the commit your change starts from, so new problems are not told apart.")
        for label, find in RULES:
            before, after = list(find(then)), list(find(now))
            new = added(before, after)
            total += len(new)
            if before or after:
                print(f"  {len(after):5}  {label}" + (f" (was {len(before)})" if len(before) != len(after) else ""))
                summary.append(f"| {label} | {len(before)} | {len(after)} |")
            for problem in after if list_all else new:
                show("error" if problem in new else "warning", repository, problem)
        if len(summary) == 3:
            print("  No problems.")
        elif os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
                out.write("\n".join(summary) + "\n\n")
    return total


# --- The steps --------------------------------------------------------------


def run(title, *command, quiet=False):
    """Run one check. A quiet one prints only when it fails."""
    print(f"\n== {title}", flush=True)
    done = subprocess.run([str(part) for part in command], cwd=ROOT, text=True,
                          stdout=subprocess.PIPE if quiet else None, stderr=subprocess.STDOUT if quiet else None)
    if done.returncode:
        print(done.stdout or "", end="")
        raise SystemExit(done.returncode)


def python(title, name, *args, quiet=False):
    run(title, sys.executable, SCRIPTS / f"{name}.py", *args, quiet=quiet)


def prepare():
    # Built once here. Without it the UI crate builds the stylesheet itself and
    # recompiles whenever a file under apps changes.
    os.environ.setdefault("BILIBI_DEV_CSS", str(ROOT / ".local/dev/app.css"))
    if containers():
        python("Every mounted Domain and Extension has the shape the Platform accepts", "discover-modules")
    python("The Platform's own composition is committed unmounted", "discover-modules", "--check")
    run("The stylesheet builds and covers every class used", SCRIPTS / "build-assets.sh", "--check", "--output",
        os.environ["BILIBI_DEV_CSS"])
    if platform_judged():
        # Needs the npm packages the stylesheet build installs, so it is not one of the rules.
        python("Text and focus contrast", "contrast", quiet=True)
    if containers():
        # --locked cannot add mounted crates to Cargo.lock; this does.
        run("Cargo.lock resolves", "cargo", "metadata", "--format-version", "1", quiet=True)


def rules(list_all):
    print("\n== Source rules: a change adds no new problem", flush=True)
    repositories = containers()
    if platform_judged():
        repositories.append(ROOT)
    new = check_rules(repositories, list_all)
    python("Only hosts reach the process pool (ADR 38)", "db-hosts")
    if ROOT in repositories:
        python("The shared helper catalogue is current", "shared-helpers", "--check")
        python("The Base capability map is current", "base-capabilities", "--check")
        python("The catalogue of official software is well formed", "catalogue", "--check")
        python("The agent command line links no Bilibi crate", "cli-door")
    if new:
        raise SystemExit(f"\ncheck: this change adds {new} problem{'' if new == 1 else 's'}, listed above. Fix what it adds; the old ones can wait.")


def lint():
    clippy = ("clippy", "--workspace", "--all-targets")
    run("Format", "cargo", "fmt", "--all", "--", "--check")
    run("Clippy", ROOT / "bilibi", "cargo", *clippy, "--locked", "--", "-D", "warnings")
    members = {Path(package["manifest_path"]).resolve() for package in script("db-hosts").metadata()["packages"]}
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    for container in containers():
        walkthrough = container / "fixtures/walkthrough"
        # Cargo fmt follows declared modules only, so it misses files that a
        # build script lists. Format-check every tracked file.
        sources = [walkthrough / path for path in git(walkthrough, "ls-files", "-z", "--", "*.rs", check=False).split("\0")
                   if path] if walkthrough.is_dir() else []
        if sources:
            run(f"Format of the files in {walkthrough.relative_to(ROOT)}", "rustfmt", "--edition", "2021", "--check", *sources)
        manifest = walkthrough / "Cargo.toml"
        # A member of the root workspace is already checked above.
        if not manifest.is_file() or manifest.resolve() in members:
            continue
        where = manifest.relative_to(ROOT)
        if "workspace" not in tomllib.loads(manifest.read_text()):
            raise SystemExit(f"check: {where} is neither a [workspace] of its own nor a member of the root one")
        run(f"Format of {where}", "cargo", "fmt", "--manifest-path", manifest, "--all", "--", "--check")
        lock = manifest.with_name("Cargo.lock")
        if lock.is_file():
            run(f"Clippy of {where}", "cargo", *clippy, "--manifest-path", manifest, "--locked", "--", "-D", "warnings")
            continue
        # Start from the composed lock to keep the pinned versions. It names
        # packages this workspace does not have, so --locked cannot be used.
        try:
            lock.write_bytes((ROOT / "Cargo.lock").read_bytes())
            run(f"Clippy of {where}", "cargo", *clippy, "--manifest-path", manifest, "--", "-D", "warnings")
        finally:
            lock.unlink(missing_ok=True)


def test(everything, release):
    """Run the crates that have small tests: all of them in CI and for `check test`, else only those this change edits.

    CI runs them after building the app, and all together, so Cargo reuses that build. Alone they compile most of it.
    """
    small = script("forbidden-code").TESTS
    folders = set()
    for repository in [*containers(), ROOT]:
        files = files_now(repository)
        touched = changed_files(repository) if not everything else None
        edited = files if touched is None else touched & files.keys()
        crates = {path.rpartition("/src/")[0] for path in edited if "/src/" in path}
        folders |= {repository / crate for crate in crates
                    if any(path.startswith(f"{crate}/src/") and small.search(text) for path, text in files.items())}
    names = sorted(package["name"] for package in script("db-hosts").metadata()["packages"]
                   if Path(package["manifest_path"]).parent in folders)
    if not names:
        print("\n== Small tests: none for this change", flush=True)
        return
    stylesheet = Path(os.environ.setdefault("BILIBI_DEV_CSS", str(ROOT / ".local/dev/app.css")))
    if not stylesheet.is_file():
        run("The stylesheet builds", SCRIPTS / "build-assets.sh", "--output", stylesheet)
    run("Small tests of money and permission rules", "cargo", "test", "--locked", "--lib", "--quiet",
        *(["--release"] if release else []), *(argument for name in names for argument in ("-p", name)))


def main():
    sys.stdout.reconfigure(line_buffering=True)
    os.chdir(ROOT)
    for stop in signal.SIGTERM, signal.SIGHUP:
        signal.signal(stop, lambda number, _: sys.exit(128 + number))
    parser = argparse.ArgumentParser(prog="./bilibi check", description="Check your change the way CI does.")
    parser.add_argument("steps", nargs="*", metavar="step", help=f"only these steps: {', '.join(STEPS)}")
    parser.add_argument("--all", action="store_true", help="also list the old problems, to fix them")
    parser.add_argument("--release", action="store_true", help="run the small tests on a release build")
    args = parser.parse_args()
    if unknown := [step for step in args.steps if step not in STEPS]:
        parser.error(f"unknown step {unknown[0]}; the steps are {', '.join(STEPS)}")
    steps = args.steps or STEPS
    if "prepare" in steps:
        prepare()
    if "rules" in steps:
        rules(args.all)
    if "lint" in steps:
        lint()
    if "test" in steps:
        test(IN_CI or "test" in args.steps, args.release)


if __name__ == "__main__":
    main()
