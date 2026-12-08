#!/usr/bin/env python3
"""Select the walkthroughs a pull request can affect (docs/runtime-parity.md, "Walkthroughs in CI").

Every example links the whole app, so Cargo's graph says every walkthrough
depends on every crate. The selection reads each example's own source instead:
a walkthrough is selected when its module, or a crate its source names
(`bilibi_<crate>`, `bilibi_base::<module>`, `bilibi_core::<module>`, or the
owner of a file it includes), is a changed crate or depends on one, or when a
changed crate or one depending on it depends on the walkthrough's business
module (not a Base one) and so can extend it at runtime. A
walkthrough that drives the composed app by URL or operation key names no crate
for what it reaches, so any module change selects it: those under apps/web (all
but the mounted group), and any example that takes the app's router or agent
operation registry. A pull request that changes something
every walkthrough runs (the host `apps/web`, the walkthrough fixture,
Cargo.lock, the runner, a file this script does not classify) selects them
all. Pushes, hand runs and tags select them all.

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
import tomllib

from compatibility import harmless

ROOT = Path(__file__).resolve().parent.parent
RUNNER = ROOT / 'scripts' / 'run-walkthroughs.sh'
GROUPS = ('base', 'privacy', 'core', 'web', 'mounted')

# Packages that compose the app rather than own a module: every walkthrough
# boots through them, so a change to one selects every walkthrough, and naming
# one in an example source says nothing about which module it proves.
HOSTS = {'bilibi-web', 'bilibi-base', 'bilibi-core', 'bilibi-domains', 'bilibi-extensions',
         'bilibi-walkthrough-fixture'}

# A change to a package under one of these folders is a module change.
MODULE_FOLDERS = ('apps/base/', 'apps/core/', 'apps/domains/', 'apps/extensions/')

# Files every walkthrough run reads: the runner, its selection, the build and
# cache, the launcher, the composition, and the shared walkthrough fixture.
EVERYTHING = {
    'Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'bilibi',
    '.github/workflows/walkthroughs.yml',
}
EVERYTHING_PREFIXES = ('.cargo/', '.github/actions/', 'fixtures/walkthrough/', 'scripts/lib/')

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

# Walkthroughs that check every module's contributions (the composed
# vocabulary, Staff role, schedules, optional capabilities, page search and
# the pinned composition): any module change selects them.
EVERY_MODULE = {
    'field-vocabulary', 'staff-role', 'optional-capabilities-catalogs',
    'scheduled-owner-catalog', 'page-search-descriptions', 'records-equivalence',
}

# The composed app's doors: through them an example reaches any module by URL or
# operation key.
APP_DOORS = re.compile(r'\b(?:staff_router|public_router)\b|"base/agent_api\.(?:registry|plans)"')


class Refused(Exception):
    pass


def walkthroughs():
    """The WALKTHROUGHS lines of the runner, as dicts, in list order."""
    text = RUNNER.read_text()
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
        group, name, folder, example, prepare, _, steps, _ = fields[:8]
        if group not in GROUPS:
            raise Refused(f'{name}: unknown group {group!r}')
        entries.append({'group': group, 'name': name, 'folder': folder, 'example': example,
                        'prepare': prepare, 'steps': steps})
    names = [entry['name'] for entry in entries]
    duplicates = sorted({name for name in names if names.count(name) > 1})
    if duplicates:
        raise Refused(f'scripts/run-walkthroughs.sh lists {", ".join(duplicates)} more than once')
    return entries


def packages():
    """Every Platform package: name -> (folder, normal and build dependencies)."""
    root_manifest = tomllib.loads((ROOT / 'Cargo.toml').read_text())
    shared = root_manifest['workspace'].get('dependencies', {})
    found = {}
    pending = [ROOT / member for member in root_manifest['workspace']['members']]
    while pending:
        folder = pending.pop().resolve()
        manifest = tomllib.loads((folder / 'Cargo.toml').read_text())
        name = manifest['package']['name']
        if name in found:
            continue
        uses = set()
        for table in ('dependencies', 'build-dependencies', 'dev-dependencies'):
            for dependency, spec in manifest.get(table, {}).items():
                base = folder
                if isinstance(spec, dict) and spec.get('workspace'):
                    # A workspace dependency's path is relative to the root.
                    spec, base = shared.get(dependency, {}), ROOT
                if not isinstance(spec, dict) or 'path' not in spec:
                    continue
                path = (base / spec['path']).resolve()
                pending.append(path)
                if table != 'dev-dependencies':
                    uses.add(path)
        found[name] = (folder, uses)
    by_folder = {folder: name for name, (folder, _) in found.items()}
    return {name: (folder.relative_to(ROOT).as_posix(), {by_folder[path] for path in uses})
            for name, (folder, uses) in found.items()}


def sources(entry):
    """The example files a walkthrough compiles: its entry, its folder, and #[path] modules."""
    examples = ROOT / entry['folder'] / 'examples'
    single = examples / f"{entry['example']}.rs"
    folder = examples / entry['example']
    pending = [single] if single.is_file() else sorted(folder.rglob('*.rs'))
    if not pending:
        raise Refused(f"{entry['name']}: {entry['folder']}/examples/{entry['example']} does not exist")
    seen = set()
    while pending:
        path = pending.pop().resolve()
        if path in seen or not path.is_file():
            continue
        seen.add(path)
        text = path.read_text()
        for included in re.findall(r'#\[path\s*=\s*"([^"]+)"\]', text):
            pending.append(path.parent / included)
        for module in re.findall(r'^\s*(?:pub\s+)?mod\s+([a-z_][a-z0-9_]*)\s*;', text, re.M):
            pending.extend([path.parent / f'{module}.rs', path.parent / module / 'mod.rs'])
    return seen


def host_imports(text):
    """(host, module) for each `bilibi_base::x` and each item of `bilibi_core::{x, y::z}`."""
    for start in re.finditer(r'\b(bilibi_(?:base|core))::', text):
        depth, expected = 0, True
        for token in re.finditer(r'//[^\n]*|\w+|\S', text[start.end():]):
            value = token.group()
            if value.startswith('//'):
                continue
            if value == '{':
                depth += 1
            elif value == '}':
                depth -= 1
            elif value == ',':
                expected = depth == 1
            elif expected:
                yield start.group(1), value
                expected = False
            if depth == 0:
                break


def plan():
    """Each walkthrough with the packages it proves, and the package of every Platform folder."""
    crates = packages()
    by_ident = {name.replace('-', '_'): name for name in crates}
    by_folder = {folder: name for name, (folder, _) in crates.items()}
    reexports = {}
    for host in ('bilibi-base', 'bilibi-core'):
        text = (ROOT / crates[host][0] / 'src' / 'lib.rs').read_text()
        for ident, alias in re.findall(r'^pub use (bilibi_\w+) as (\w+);', text, re.M):
            reexports[host.replace('-', '_'), alias] = by_ident[ident]
    entries = walkthroughs()
    for entry in entries:
        own = by_folder.get(entry['folder'])
        if own is None:
            raise Refused(f"{entry['name']}: {entry['folder']} is not a Platform package")
        files = sources(entry)
        named, included = set(), set()
        drives_app = False
        for path in files:
            text = path.read_text()
            drives_app = drives_app or bool(APP_DOORS.search(text))
            named.update(by_ident[ident] for ident in re.findall(r'\bbilibi_[a-z0-9_]+', text)
                         if ident in by_ident)
            named.update(reexports[found] for found in host_imports(text) if found in reexports)
            for literal in re.findall(r'\binclude_(?:str|bytes)!\(\s*"([^"]+)"', text):
                target = (path.parent / literal).resolve()
                included.add(target)
                package = owner(target.relative_to(ROOT).as_posix(), crates)
                if package:
                    named.add(package)
        entry['any_module'] = drives_app or (entry['folder'] == 'apps/web' and entry['group'] != 'mounted')
        if entry['prepare'] == 'geonames':
            named.add('bilibi-geonames')
        entry['package'] = own
        entry['proves'] = ({own} | named) - HOSTS
        entry['files'] = {path.relative_to(ROOT).as_posix() for path in files | included}
        entry['mounts'] = set(re.findall(r'@(?:un)?mount:([a-z0-9_]+)', entry['steps']))
    return entries, crates


def owner(path, crates):
    """The package whose folder holds `path`, the deepest one."""
    best = None
    for name, (folder, _) in crates.items():
        if path.startswith(folder + '/') and (best is None or len(folder) > len(crates[best][0])):
            best = name
    return best


def dependents(changed, crates):
    """The changed packages and every package that depends on one, stopping at hosts."""
    users = {name: set() for name in crates}
    for name, (_, uses) in crates.items():
        for used in uses:
            users[used].add(name)
    reached, pending = set(), list(changed)
    while pending:
        name = pending.pop()
        if name in reached:
            continue
        reached.add(name)
        if name not in HOSTS:
            pending.extend(users[name])
    return reached - HOSTS


def at_base(base, path):
    """The text of `path` at the pull request's base commit, or None."""
    result = subprocess.run(['git', 'show', f'{base}:{path}'], cwd=ROOT,
                            capture_output=True, text=True, check=False)
    return result.stdout if result.returncode == 0 else None


def current(path):
    """The text of `path` in this checkout."""
    return (ROOT / path).read_text()


def lock_packages(text):
    """Cargo.lock entries: name -> {(version, source, checksum)} and the dependency edges."""
    entries, edges = {}, {}
    for package in tomllib.loads(text).get('package', []):
        name = package['name']
        entries.setdefault(name, set()).add(
            (package.get('version'), package.get('source'), package.get('checksum')))
        edges.setdefault(name, set()).update(
            dependency.split(' ', 1)[0] for dependency in package.get('dependencies', []))
    return entries, edges


def lock_changes(base, crates):
    """The Platform packages a Cargo.lock change reaches, or None for a change to read as all.

    A Platform package's own entry changes with its manifest, which the diff
    already names. A third-party crate that was added, removed or moved to
    another version reaches every Platform package that uses it.
    """
    before = at_base(base, 'Cargo.lock') if base else None
    if before is None:
        return None
    old, old_edges = lock_packages(before)
    new, new_edges = lock_packages(current('Cargo.lock'))
    moved = {name for name in old.keys() | new.keys()
             if name not in crates and old.get(name) != new.get(name)}
    users = {}
    for edges in (old_edges, new_edges):
        for name, uses in edges.items():
            for used in uses:
                users.setdefault(used, set()).add(name)
    reached, pending = set(), list(moved)
    while pending:
        name = pending.pop()
        if name in reached:
            continue
        reached.add(name)
        if name not in crates:
            pending.extend(users.get(name, ()))
    return reached & crates.keys()


RUNNER_LISTS = re.compile(r'^(WALKTHROUGHS|NOT_RUN|KNOWN_FAILURES)=\(\n(?:.*?\n)?\)', re.S | re.M)


def runner_changes(base, entries):
    """The walkthroughs whose runner lines changed, or None when the runner itself changed."""
    before = at_base(base, 'scripts/run-walkthroughs.sh') if base else None
    if before is None:
        return None
    now = current('scripts/run-walkthroughs.sh')
    if RUNNER_LISTS.sub('', before) != RUNNER_LISTS.sub('', now):
        return None
    lines = lambda text: {line.strip() for block in RUNNER_LISTS.finditer(text)
                          for line in block.group(0).splitlines()[1:-1]}
    touched = lines(before) ^ lines(now)
    return {entry['name'] for entry in entries
            if any(f"|{entry['name']}|" in f'|{line.strip(chr(39))}' for line in touched)}


def select(paths, entries, crates, base=None):
    """Return (names, reason) for a pull request's changed paths; names None means all.

    `base` is the pull request's base commit, used to read what changed in
    Cargo.lock and in the runner's lists; without it either change selects all.
    """
    changed, direct = set(), set()
    for path in paths:
        if path == 'Cargo.lock':
            reached = lock_changes(base, crates)
            if reached is None or reached & HOSTS:
                return None, 'Cargo.lock moves a crate the host uses'
            changed |= reached
            continue
        if path == 'scripts/run-walkthroughs.sh':
            listed = runner_changes(base, entries)
            if listed is None:
                return None, f'{path} changed outside its lists'
            direct |= listed
            continue
        if path in EVERYTHING or path.startswith(EVERYTHING_PREFIXES):
            return None, f'{path} is read by every walkthrough run'
        if path.startswith('.github/'):
            continue
        if path.startswith('scripts/'):
            if path in GATE_SCRIPTS:
                continue
            return None, f'{path} may be run by walkthroughs'
        if harmless(path):
            continue
        if path.startswith('fixtures/containers/'):
            container = path.split('/')[2]
            mounting = {entry['name'] for entry in entries if container in entry['mounts']}
            if not mounting:
                return None, f'{path} is a fixture container no walkthrough mounts'
            direct |= mounting
            continue
        package = owner(path, crates)
        if package is None:
            return None, f'{path} is not in a Platform package'
        folder = crates[package][0]
        if path.startswith(f'{folder}/examples/'):
            # An example is its own program: only the walkthroughs built from it.
            using = {entry['name'] for entry in entries if path in entry['files']}
            direct |= using or {entry['name'] for entry in entries if entry['package'] == package}
            continue
        if package in HOSTS:
            return None, f'{path} is in {package}, which every walkthrough runs'
        changed.add(package)
    reached = dependents(changed, crates)
    # A business module extends another at runtime (Affiliation adds the Grid path
    # Person's search reads), so its change also runs the walkthroughs of each
    # business module it depends on. Not of Base ones: nearly every module
    # depends on those, which would leave almost nothing unselected.
    extended = {used for name in reached for used in crates[name][1]
                if crates[used][0].startswith(('apps/core/', 'apps/domains/', 'apps/extensions/'))}
    names = {entry['name'] for entry in entries
             if entry['proves'] & reached or entry['package'] in extended} | direct
    if any(crates[name][0].startswith(MODULE_FOLDERS) for name in changed):
        names |= EVERY_MODULE | {entry['name'] for entry in entries if entry['any_module']}
    if len(names) == len(entries):
        return None, 'every walkthrough proves a changed package'
    parts = []
    if changed:
        parts.append(f"changed {', '.join(sorted(changed))} ({len(reached)} packages with their dependents)")
    if direct:
        parts.append(f"examples {', '.join(sorted(direct))}")
    return names, '; '.join(parts) or 'no file can affect a walkthrough'


def changed_files(base):
    result = subprocess.run(['git', 'diff', '--no-renames', '--name-only', base, 'HEAD'],
                            cwd=ROOT, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise Refused(f'cannot diff {base}...HEAD: {result.stderr.strip() or result.stdout.strip()}')
    return [line for line in result.stdout.splitlines() if line]


# Walkthrough jobs: each runs about this many seconds of walkthroughs, and a
# run uses at most this many besides the mounted one. Every job starts from
# the one shared build, so a job costs little more than its walkthroughs; the
# cap keeps one pull request from taking most of the shared runners.
JOB_SECONDS = 300
MAX_JOBS = 9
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


def jobs(chosen, seconds):
    """Spread the walkthroughs over jobs: the mounted ones together, the rest by time."""
    timed = lambda entry: seconds.get(entry['name'], UNTIMED_SECONDS)
    rest = sorted((entry for entry in chosen if entry['group'] != 'mounted'), key=timed, reverse=True)
    count = max(1, min(MAX_JOBS, -(-sum(map(timed, rest)) // JOB_SECONDS))) if rest else 0
    bins = [[] for _ in range(count)]
    for entry in rest:
        min(bins, key=lambda names: sum(map(timed, names))).append(entry)
    bins = [names for names in bins if names]
    planned = [(f'{index} of {len(bins)}', names) for index, names in enumerate(bins, 1)]
    mounted = [entry for entry in chosen if entry['group'] == 'mounted']
    if mounted:
        planned.append(('mounted', mounted))
    order = {entry['name']: index for index, entry in enumerate(chosen)}
    return [{
        'id': label,
        'walkthroughs': ' '.join(entry['name'] for entry in sorted(names, key=lambda entry: order[entry['name']])),
        'seconds': sum(map(timed, names)),
        'language_model': any(entry['name'] == 'language-detection' for entry in names),
    } for label, names in planned]


def report(entries, names, reason, seconds, output=None):
    chosen = [entry for entry in entries if names is None or entry['name'] in names]
    mode = 'all' if names is None else ('none' if not chosen else 'some')
    planned = jobs(chosen, seconds)
    line = f'Walkthroughs selected: {mode} ({len(chosen)} of {len(entries)}): {reason}'
    any_module = sum(bool(entry.get('any_module')) for entry in entries)
    rule = f'Any module change runs the {any_module} walkthroughs that drive the composed app'
    print(line)
    print(rule)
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
            handle.write(f'{line}\n\n{rule}\n\n' '| Job | Minutes | Walkthroughs |\n| --- | --- | --- |\n')
            for job in planned:
                handle.write(f"| {job['id']} | {job['seconds'] // 60} | {job['walkthroughs']} |\n")


def github(entries, crates):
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
    if event_name != 'pull_request':
        return None, f'a {event_name} event runs every walkthrough'
    paths = changed_files(event['pull_request']['base']['sha'])
    if not paths:
        return None, 'the pull request diff is empty'
    return select(paths, entries, crates, event['pull_request']['base']['sha'])


def check(entries):
    names = {entry['name'] for entry in entries}
    missing = sorted(EVERY_MODULE - names)
    if missing:
        raise Refused(f'EVERY_MODULE names {", ".join(missing)}, which are not walkthroughs')


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--files', nargs='*')
    mode.add_argument('--github', action='store_true')
    parser.add_argument('--seconds', help="a folder holding an earlier run's seconds.tsv files")
    args = parser.parse_args(argv)
    try:
        entries, crates = plan()
        check(entries)
        if args.files is not None:
            names, reason = select(args.files, entries, crates)
            report(entries, names, reason, recorded_seconds(args.seconds))
            return 0
        names, reason = github(entries, crates)
        report(entries, names, reason, recorded_seconds(args.seconds), os.environ['GITHUB_OUTPUT'])
        return 0
    except Refused as refusal:
        print(f'select-walkthroughs: {refusal}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
