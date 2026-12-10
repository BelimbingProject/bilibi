#!/usr/bin/env python3
"""Select the walkthroughs a pull request runs (docs/runtime-parity.md, "Walkthroughs in CI").

Modules contribute to each other at runtime, so a change to one can break any
walkthrough: it runs them all. A pull request runs fewer only when it changes
nothing but: files that cannot affect a build (compatibility.py) and CI and
gate scripts no walkthrough runs, which run nothing; example programs, which run
their own walkthroughs; lines of the runner's lists, which run those lines'
walkthroughs; the signed-in shell's browser-only files, which run its browser
smoke; and the shell's template, which runs that smoke and the walkthroughs
that read the shell's markup. The walkthroughs in the runner's NIGHTLY list are
left out of that all-selection unless the change is under their module folder;
they still run on every push to main and in the nightly run. Pushes, hand runs
and tags run them all.

  select-walkthroughs.py --files PATH...          print the selection for these changed files
  select-walkthroughs.py --github                 write the selection for this GitHub event
"""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from compatibility import SHELL_BROWSER_ONLY, SHELL_MARKUP, harmless

ROOT = Path(__file__).resolve().parent.parent
RUNNER = 'scripts/run-walkthroughs.sh'
GROUPS = ('base', 'privacy', 'core', 'web', 'mounted')

# Scripts no walkthrough runs: the other CI gates and release tooling. Any
# other script selects everything, so a new helper is safe until listed here.
GATE_SCRIPTS = {
    'scripts/base-capabilities.py', 'scripts/catalogue.py', 'scripts/cli-door.py',
    'scripts/contrast.py', 'scripts/db-hosts.py', 'scripts/domain-ci.sh',
    'scripts/exceptions.py', 'scripts/file-length-ratchet.py', 'scripts/forbidden-code.py',
    'scripts/merge-live-base.sh', 'scripts/oauth-issuer-check.py', 'scripts/page-spacing.py',
    'scripts/platform-reuse.py', 'scripts/platform-reuse.toml', 'scripts/ratchets.py',
    'scripts/release.py', 'scripts/shared-helpers.py',
}

# The signed-in shell's browser smoke, and the walkthrough that checks a page
# without a desk stays inside the shell; both run for any shell change.
SHELL_SMOKE = 'shell-browser'
SHELL_ALWAYS = {SHELL_SMOKE, 'no-desk'}
SHELL = SHELL_BROWSER_ONLY | {SHELL_MARKUP}


class Refused(Exception):
    pass


def walkthroughs():
    """The WALKTHROUGHS lines of the runner, as dicts, in list order."""
    text = (ROOT / RUNNER).read_text()
    block = re.search(r'^WALKTHROUGHS=\(\n(.*?)\n\)', text, re.S | re.M)
    if not block:
        raise Refused('scripts/run-walkthroughs.sh has no WALKTHROUGHS=( ... ) list')
    entries = []
    for line in block.group(1).splitlines():
        line = line.strip()
        if not line.startswith("'"):
            continue
        fields = line.strip("'").split('|')
        fields += [''] * (8 - len(fields))
        group, name, folder, example = fields[:4]
        if group not in GROUPS:
            raise Refused(f'{name}: unknown group {group!r}')
        entries.append({'group': group, 'name': name, 'folder': folder, 'example': example})
    names = [entry['name'] for entry in entries]
    duplicates = sorted({name for name in names if names.count(name) > 1})
    if duplicates:
        raise Refused(f'scripts/run-walkthroughs.sh lists {", ".join(duplicates)} more than once')
    return entries


def nightly(entries):
    """The names in the runner's NIGHTLY list, kept to listed walkthroughs."""
    text = (ROOT / RUNNER).read_text()
    block = re.search(r'^NIGHTLY=\(\n(.*?)\n\)', text, re.S | re.M)
    names = set()
    if block:
        for line in block.group(1).splitlines():
            line = line.strip()
            if line.startswith("'") and line.endswith("'"):
                names.add(line.strip("'"))
    return names & {entry['name'] for entry in entries}


def at_base(base, path):
    """The text of `path` at the pull request's base commit, or None."""
    result = subprocess.run(['git', 'show', f'{base}:{path}'], cwd=ROOT,
                            capture_output=True, text=True, check=False)
    return result.stdout if result.returncode == 0 else None


RUNNER_LISTS = re.compile(r'^(WALKTHROUGHS|NOT_RUN|KNOWN_FAILURES)=\(\n(?:.*?\n)?\)', re.S | re.M)


def runner_changes(base, entries):
    """The walkthroughs whose runner lines changed, or None when the runner itself changed."""
    before = at_base(base, RUNNER) if base else None
    if before is None:
        return None
    now = (ROOT / RUNNER).read_text()
    if RUNNER_LISTS.sub('', before) != RUNNER_LISTS.sub('', now):
        return None
    lines = lambda text: {line.strip() for block in RUNNER_LISTS.finditer(text)
                          for line in block.group(0).splitlines()[1:-1]}
    touched = lines(before) ^ lines(now)
    return {entry['name'] for entry in entries
            if any(f"|{entry['name']}|" in f'|{line.strip(chr(39))}' for line in touched)}


def program_source(entry):
    """The source of a walkthrough's example: `examples/<name>.rs` or its folder."""
    program = ROOT / entry['folder'] / 'examples' / entry['example']
    files = [program.with_suffix('.rs')] if program.with_suffix('.rs').is_file() else sorted(program.rglob('*.rs'))
    return '\n'.join(path.read_text() for path in files)


def shell_markup_readers(entries):
    """The walkthroughs whose example names an id or data-role the shell template draws."""
    markup = (ROOT / SHELL_MARKUP).read_text()
    marks = set(re.findall(r'\b(?:id|data-role)="([A-Za-z][\w-]{2,})"', markup))
    if not marks:
        return None
    # A mark counts where the example names it as markup or a selector, not as
    # a word in code: after `#` or as an id/data-role value, and, for a
    # hyphenated mark such as `app-sidebar`, also as a quoted string.
    def either(names):
        return '(?:' + '|'.join(map(re.escape, sorted(names))) + ')'
    end = r'(?![\w-])'
    forms = [r'#' + either(marks) + end,
             r'(?:id|data-role)=\\?["\']' + either(marks) + end]
    hyphenated = {mark for mark in marks if '-' in mark}
    if hyphenated:
        forms.append(r'\\?["\']' + either(hyphenated) + r'\\?["\']')
    pattern = re.compile('|'.join(forms))
    return {entry['name'] for entry in entries if pattern.search(program_source(entry))}


def without_nightly(paths, entries, reason):
    """All walkthroughs except the NIGHTLY ones the change does not touch."""
    slow = nightly(entries)
    skipped = {entry['name'] for entry in entries if entry['name'] in slow
               and not any(path == entry['folder'] or path.startswith(f"{entry['folder']}/")
                           for path in paths)}
    if not skipped:
        return None, reason
    return ({entry['name'] for entry in entries} - skipped,
            f"{reason}; {len(skipped)} nightly walkthroughs are left out: {', '.join(sorted(skipped))}")


def select(paths, entries, base=None):
    """Return (names, reason) for a pull request's changed paths; names None means all.

    `base` is the pull request's base commit, used to read what changed in the
    runner's lists; without it a change to the runner selects all.
    """
    names = set()
    reason = None
    for path in (path for path in paths if path not in SHELL):
        if path == RUNNER:
            listed = runner_changes(base, entries)
            if listed is None:
                names, reason = None, f'{path} changed outside its lists'
                break
            names |= listed
        elif path.startswith('.github/'):
            if path == '.github/workflows/walkthroughs.yml' or path.startswith('.github/actions/'):
                names, reason = None, f'{path} is how the walkthroughs run'
                break
        elif path not in GATE_SCRIPTS and not harmless(path):
            # An example is its own program: `examples/<name>.rs` or its folder.
            using = set()
            for entry in entries:
                program = f"{entry['folder']}/examples/{entry['example']}"
                if path == f'{program}.rs' or path.startswith(f'{program}/'):
                    using.add(entry['name'])
            if not using:
                names, reason = None, f'{path} can affect any walkthrough'
                break
            names |= using
    # The NIGHTLY walkthroughs are slow and high-risk: a pull request runs one
    # only when it changes the walkthrough's module folder. Main and the nightly
    # run run them all.
    if names is None:
        return without_nightly(paths, entries, reason)
    if SHELL.intersection(paths):
        if names or not SHELL_ALWAYS <= {entry['name'] for entry in entries}:
            return without_nightly(paths, entries, 'the signed-in shell changed beside examples or runner lines')
        if SHELL_MARKUP not in paths:
            return {SHELL_SMOKE}, "only the signed-in shell's browser code changed, so its browser smoke runs"
        readers = shell_markup_readers(entries)
        if readers is None:
            return without_nightly(paths, entries, f'{SHELL_MARKUP} names no ids, so its readers are unknown')
        return SHELL_ALWAYS | readers, (f'{SHELL_MARKUP} changed, so the shell smoke, no-desk and the '
                                        'walkthroughs that read its markup run')
    return names, 'only examples or runner lines changed' if names else 'no file can affect a walkthrough'


def changed_files(base):
    result = subprocess.run(['git', 'diff', '--no-renames', '--name-only', base, 'HEAD'],
                            cwd=ROOT, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise Refused(f'cannot diff {base}...HEAD: {result.stderr.strip() or result.stdout.strip()}')
    return [line for line in result.stdout.splitlines() if line]


# Walkthrough jobs: each takes about this many seconds, running
# WALKTHROUGH_PARALLEL walkthroughs at once, and a run uses at most this many
# besides the reports timing job and the mounted one. Every job starts from the
# one shared build, so a job costs little more than its walkthroughs; the cap
# keeps one pull request from taking most of the shared runners.
JOB_SECONDS = 300
MAX_JOBS = 6
# `reports` proves eight oversight children overlap under 2.1s: each child's
# audit insert sleeps 0.3s and the default concurrency is 4, so the bound is
# two waves plus the queries. Greedy packing can seat it beside a long
# neighbour. On the AI bot chat pull request that neighbour was bulk-import,
# which held the job's Postgres for the whole step, and the proof took 2.66s,
# 2.73s and 3.05s with every child still ok. A new walkthrough changes the
# packing, so the neighbour is not stable. Its own job keeps the bound meaning
# overlap. docs/runtime-parity.md, "The reports timing proof runs alone".
ALONE = frozenset({'reports'})
# A walkthrough with no recorded time yet.
UNTIMED_SECONDS = 30


def recorded_seconds(folder):
    """name -> seconds from the seconds.tsv files an earlier run left in `folder`."""
    seconds = {}
    for path in Path(folder).rglob('seconds.tsv') if folder else ():
        for line in path.read_text().splitlines():
            name, _, value = line.partition('\t')
            if value.isdigit():
                seconds[name] = max(seconds.get(name, 0), int(value))
    return seconds


def jobs(chosen, seconds, parallel):
    """Spread the walkthroughs over jobs: the mounted ones together, the rest by time.

    Names in `ALONE` each get their own job, outside the six. See `ALONE`.
    """
    timed = lambda entry: seconds.get(entry['name'], UNTIMED_SECONDS)
    mounted = [entry for entry in chosen if entry['group'] == 'mounted']
    alone = [entry for entry in chosen if entry['name'] in ALONE and entry['group'] != 'mounted']
    rest = sorted((entry for entry in chosen
                   if entry['group'] != 'mounted' and entry['name'] not in ALONE),
                  key=timed, reverse=True)
    count = max(1, min(MAX_JOBS, -(-sum(map(timed, rest)) // (JOB_SECONDS * parallel)))) if rest else 0
    bins = [[] for _ in range(count)]
    for entry in rest:
        min(bins, key=lambda names: sum(map(timed, names))).append(entry)
    bins = [names for names in bins if names]
    planned = [(f'{index} of {len(bins)}', names, parallel) for index, names in enumerate(bins, 1)]
    for entry in alone:
        planned.append((entry['name'], [entry], 1))
    if mounted:
        # The mounted group changes the checkout, so it runs one at a time.
        planned.append(('mounted', mounted, 1))
    order = {entry['name']: index for index, entry in enumerate(chosen)}
    return [{
        'id': label,
        'walkthroughs': ' '.join(entry['name'] for entry in sorted(names, key=lambda entry: order[entry['name']])),
        'seconds': sum(map(timed, names)) // at_once,
        'language_model': any(entry['name'] == 'language-detection' for entry in names),
    } for label, names, at_once in planned]


def report(entries, names, reason, seconds, output=None):
    chosen = [entry for entry in entries if names is None or entry['name'] in names]
    mode = 'all' if names is None else ('none' if not chosen else 'some')
    parallel = os.environ.get('WALKTHROUGH_PARALLEL') or '1'
    if not parallel.isdigit() or int(parallel) < 1:
        raise Refused(f'WALKTHROUGH_PARALLEL is {parallel!r}, not a number of walkthroughs to run at once')
    planned = jobs(chosen, seconds, int(parallel))
    line = f'Walkthroughs selected: {mode} ({len(chosen)} of {len(entries)}): {reason}'
    print(line)
    for job in planned:
        print(f"  job {job['id']} (about {job['seconds'] // 60} min): {job['walkthroughs']}")
    if output:
        with Path(output).open('a') as handle:
            handle.write(f'affected={str(bool(chosen)).lower()}\n')
            handle.write(f"walkthroughs={' '.join(entry['name'] for entry in chosen)}\n")
            handle.write(f'jobs={json.dumps(planned, separators=(",", ":"))}\n')
    summary = os.environ.get('GITHUB_STEP_SUMMARY')
    if summary:
        with Path(summary).open('a') as handle:
            handle.write(f'{line}\n\n' '| Job | Minutes | Walkthroughs |\n| --- | --- | --- |\n')
            for job in planned:
                handle.write(f"| {job['id']} | {job['seconds'] // 60} | {job['walkthroughs']} |\n")


def github(entries):
    event_name = os.environ['GITHUB_EVENT_NAME']
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text())
    inputs = event.get('inputs') or {}
    # A hand run's `extra` lines are walkthroughs this list does not have yet.
    for line in (inputs.get('extra') or '').split(','):
        fields = line.strip().split('|')
        if len(fields) > 1 and fields[0] in GROUPS:
            entries.append({'group': fields[0], 'name': fields[1]})
    only = set((inputs.get('only') or '').split())
    if only:
        unknown = sorted(only - {entry['name'] for entry in entries})
        if unknown:
            raise Refused(f'no walkthrough is named {", ".join(unknown)}')
        return only, 'named in the hand run'
    if event_name == 'schedule':
        names = nightly(entries)
        if names:
            return names, 'the nightly schedule runs the walkthroughs a pull request skips'
        return None, 'a schedule event runs every walkthrough'
    if event_name != 'pull_request':
        return None, f'a {event_name} event runs every walkthrough'
    paths = changed_files(event['pull_request']['base']['sha'])
    if not paths:
        return None, 'the pull request diff is empty'
    return select(paths, entries, event['pull_request']['base']['sha'])


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--files', nargs='*')
    mode.add_argument('--github', action='store_true')
    parser.add_argument('--seconds', help="a folder holding an earlier run's seconds.tsv files")
    args = parser.parse_args(argv)
    try:
        entries = walkthroughs()
        if args.files is not None:
            names, reason = select(args.files, entries)
            report(entries, names, reason, recorded_seconds(args.seconds))
            return 0
        names, reason = github(entries)
        report(entries, names, reason, recorded_seconds(args.seconds), os.environ['GITHUB_OUTPUT'])
        return 0
    except Refused as refusal:
        print(f'select-walkthroughs: {refusal}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
