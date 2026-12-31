#!/usr/bin/env python3
"""Select official Domains and Extensions for CI (docs/versions.md).

Platform-only automation.
Companion refs are PR-body data, never shell commands or repository overrides.

  compatibility.py                 write the matrix for this event
  compatibility.py affected domains|platform
                                   write affected=true|false for a pull request
  compatibility.py companion-ref ROLE ID
                                   print the selected branch ref for one container
"""
import json
import os
import posixpath
import re
import subprocess
import sys
from pathlib import Path

from catalogue import CATALOGUE, Refused, check, expect, load, release_tags, version_tuple

ROOT = Path(__file__).resolve().parent.parent
# Files that cannot change what either workflow compiles or boots.
_HARMLESS_PREFIXES = ('docs/', '.agents/', '.amp/', '.claude/')
_HARMLESS_FILES = {'.gitignore', '.editorconfig', '.gitattributes'}

# The signed-in shell's browser-only files, shared with select-walkthroughs.py
# (docs/runtime-parity.md, "What a pull request runs"). bilibi-ui compiles them
# in, so Cargo reaches most packages, but no server code or mounted page reads
# them: they change only what the staff shell does in the browser. A pull
# request that changes nothing else runs the shell's browser smoke and skips
# the Domains. A pure-CSS shell asset would join this list; none exists yet.
# Class strings in shell.js also feed the shared stylesheet, so removing a
# utility's only Platform use there could first fail a Domain CSS check on
# main; this gap is accepted, because Domains use shared components.
SHELL_BROWSER_ONLY = frozenset({'apps/base/ui/assets/shell.js'})
# The shell's server-drawn markup. Walkthroughs and mounted pages read it, so a
# change to it is never browser-only.
SHELL_MARKUP = 'apps/base/ui/templates/shell.html'
# The line every pull request body states (docs/versions.md). It is the whole
# decision to mount Domains or not, so it is a plain string match, not a parse.
BREAKING = re.compile(r'^Breaking:\s*(yes|no)\s*$', re.IGNORECASE | re.MULTILINE)


def breaking_declaration(body):
    """The pull request's `Breaking: yes|no` line, or '' when it states none."""
    values = {match.group(1).lower() for match in BREAKING.finditer(body or '')}
    expect(len(values) <= 1,
           'Write one Breaking line: the pull request body states both Breaking: yes and Breaking: no.')
    return values.pop() if values else ''


def builds(event_name, ref):
    """Profiles to run: main also stores the debug cache that pull requests restore."""
    if event_name == 'pull_request':
        return ['check']
    if event_name == 'push' and ref == 'refs/heads/main':
        return ['check', 'release']
    return ['release']


def branch_commit(remote, ref):
    result = subprocess.run(
        ['git', 'ls-remote', '--refs', remote, ref],
        cwd=ROOT, capture_output=True, text=True, check=False)
    expect(result.returncode == 0, f'cannot resolve {ref} in {remote}: {result.stderr.strip()}')
    for line in result.stdout.splitlines():
        commit, name = line.split('\t', 1)
        if name == ref:
            return commit
    raise Refused(f'{remote} has no branch {ref}')


def companion_refs(event, event_name, catalogue):
    # Other event types ignore companion directives, including manual runs
    # whose payload might be copied from a pull request.
    overrides = {}
    if event_name == 'pull_request':
        for line in (event['pull_request'].get('body') or '').splitlines():
            if not line.strip().startswith('Bilibi-Companion:'):
                continue
            match = re.fullmatch(r'Bilibi-Companion: (domains|extensions)/([a-z][a-z0-9]*(?:_[a-z0-9]+)*)=([A-Za-z0-9_./-]+)', line.strip())
            expect(match, 'write Bilibi-Companion: domains/finance=fix/platform-change (docs/versions.md)')
            role, container, branch = match.groups()
            key = (role, container)
            label = f'{role}/{container}'
            expect(container in catalogue.get(role, {}), f'{label}: companion is not listed in catalogue.json')
            expect(key not in overrides, f'{label}: more than one companion branch')
            companion = f'refs/heads/{branch}'
            result = subprocess.run(['git', 'check-ref-format', companion], capture_output=True, check=False)
            expect(result.returncode == 0, f'{label}: invalid companion branch {branch!r}')
            overrides[key] = companion
    return overrides


def matrix(event, event_name, ref, domains_at):
    catalogue = load(CATALOGUE)
    check(catalogue)

    overrides = companion_refs(event, event_name, catalogue)
    if event_name == 'pull_request' and breaking_declaration((event.get('pull_request') or {}).get('body')) == 'yes':
        missing = [f'{role}/{container}'
                   for role in ('domains', 'extensions')
                   for container in catalogue.get(role, {})
                   if (role, container) not in overrides]
        expect(not missing,
               'Breaking: yes needs a Bilibi-Companion line for every official Domain and Extension, because '
               'the change can break any of them. Missing: ' + ', '.join(missing) + '. Add one line per entry, '
               'for example Bilibi-Companion: domains/finance=fix/platform-change, or point an entry that needs '
               'no change at its main branch, Bilibi-Companion: domains/people=main '
               '(docs/versions.md#platform-changes-and-companion-prs).')
    latest_release = ref.startswith('refs/tags/v') or domains_at == 'latest-release'
    profiles = builds(event_name, ref)
    entries = []
    for role in ('domains', 'extensions'):
        for container, facts in catalogue.get(role, {}).items():
            url = facts['repository']
            repository = re.fullmatch(r'https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)', url)
            expect(repository, f'{role}/{container}: CI needs a GitHub repository URL')
            finance = (role, container) == ('domains', 'finance')
            dedup_main_lint = not finance and 'check' in profiles and 'release' in profiles
            selected_ref = overrides.get((role, container), 'refs/heads/main')
            commit, error = '', ''
            if finance or dedup_main_lint:
                try:
                    if latest_release:
                        tags = release_tags(repository.group(1))
                        expect(tags, f'{url} has no release tag yet (docs/versions.md); tag one or run with domains_at=main')
                        version = max(tags, key=version_tuple)
                        selected_ref = f'refs/tags/v{version}'
                        _, commit = tags[version]
                    else:
                        commit = branch_commit(url, selected_ref)
                except Refused as refusal:
                    error = str(refusal)

            if finance:
                phases = [(build, 'build') for build in profiles]
                phases.append(('check', 'lint'))
            elif dedup_main_lint:
                # On main, the check row already runs fmt, clippy and
                # walkthrough lint against the pinned commit, so the release
                # row skips duplicate debug lint and runs only the release
                # build and boot gates.
                phases = [(build, 'build' if build == 'release' else 'all') for build in profiles]
            else:
                phases = [(build, 'all') for build in profiles]
            entries.extend({
                'role': role,
                'id': container,
                'repository': repository.group(1),
                'ref': selected_ref,
                'latest_release': latest_release and not (finance or dedup_main_lint),
                'commit': commit,
                'error': error,
                'build': build,
                'phase': phase,
            } for build, phase in phases)
    # A pull request's check build restores the build main saved for its own
    # mount. Pull requests run no release build. Finance gets its own release
    # cache (`domains-release-finance`) because its crate graph and unified
    # features otherwise recompile ~128 crates (~27 min) on every push from the
    # shared release build; the other mounts share `domains-release` to stay
    # well under the 10 GB repository cache cap. Only Finance has a lint row,
    # on every event.
    caches = set()
    for entry in entries:
        if entry['phase'] == 'lint':
            entry['cache'] = 'domains-lint'
        elif entry['build'] == 'check':
            entry['cache'] = f"domains-check-{entry['id']}"
        elif entry['id'] == 'finance':
            entry['cache'] = 'domains-release-finance'
        else:
            entry['cache'] = f"domains-{entry['build']}"
        entry['cache_saver'] = entry['cache'] not in caches
        caches.add(entry['cache'])
    return {'include': entries}


def stages(selected, event_name, ref):
    """Split the rows into those that start at once and those that wait for a saved build.

    Only a push to main saves builds. There, a row that shares another row's
    cache waits for that row, restores the build it saved from this commit and
    compiles its own mount, not the Platform crates again. The row it waits
    for is a stage of its own, so it waits for no other row. Every other run
    starts all its rows at once.
    """
    saves = event_name == 'push' and ref == 'refs/heads/main'
    after = [row for row in selected['include'] if saves and not row['cache_saver']]
    awaited = {row['cache'] for row in after}
    shared = [row for row in selected['include'] if row not in after and row['cache'] in awaited]
    first = [row for row in selected['include'] if row not in after and row not in shared]
    return {'include': first}, {'include': shared}, {'include': after}


def compiled_in(path):
    """True when a Rust source includes `path` with include_str! or include_bytes!."""
    result = subprocess.run(
        ['git', 'grep', '-lF', posixpath.basename(path), '--', '*.rs'],
        cwd=ROOT, check=False, capture_output=True, text=True)
    return any(
        posixpath.normpath(posixpath.join(posixpath.dirname(source), included)) == path
        for source in result.stdout.split()
        for included in re.findall(r'include_(?:str|bytes)!\("([^"]+)"\)', (ROOT / source).read_text())
    )


def harmless(path):
    """True when `path` cannot change a mounted build or the unmounted Rust gates."""
    return (
        (path.endswith('.md') and not compiled_in(path))
        or path.startswith(_HARMLESS_PREFIXES)
        or path == 'LICENSE'
        or path in _HARMLESS_FILES
    )


def affects_domains(path):
    """True when a pull request file can change a mounted Domain or Extension."""
    if harmless(path) or path in SHELL_BROWSER_ONLY:
        return False
    if path.startswith('.github/'):
        return path == '.github/workflows/domains.yml' or path.startswith('.github/actions/')
    return True


def affects_platform(path):
    """True when a pull request file can change the unmounted Rust gates or the walkthrough runs."""
    if harmless(path):
        return False
    if path.startswith('.github/'):
        return (path in ('.github/workflows/ci.yml', '.github/workflows/walkthroughs.yml')
                or path.startswith('.github/actions/'))
    return True


def companion_requested(event):
    body = (event.get('pull_request') or {}).get('body') or ''
    return any(line.strip().startswith('Bilibi-Companion:') for line in body.splitlines())


def decide(which, event_name, event, paths):
    """Return whether CI must run, and a short reason.

    `paths` is the pull-request diff. Anything that is not a pull request runs.
    An empty diff still runs: there is nothing to prove the change is harmless.
    """
    if event_name != 'pull_request':
        return True, 'not a pull request'
    if which == 'domains':
        body = (event.get('pull_request') or {}).get('body') or ''
        breaking = breaking_declaration(body)
        expect(breaking,
               'Write "Breaking: yes" or "Breaking: no" in the pull request body: yes when this change can '
               'break an official Domain or Extension, no when it cannot (docs/versions.md).')
        if breaking == 'no':
            expect(not companion_requested(event),
                   'A Bilibi-Companion line selects a branch for a breaking change: write Breaking: yes, or '
                   'remove the line (docs/versions.md#platform-changes-and-companion-prs).')
            return False, 'declared Breaking: no'
        if companion_requested(event):
            return True, 'a companion branch is selected'
    if not paths:
        return True, 'the pull request diff is empty'
    predicate = affects_domains if which == 'domains' else affects_platform
    hitting = [path for path in paths if predicate(path)]
    if hitting:
        shown = ', '.join(hitting[:12])
        extra = '' if len(hitting) <= 12 else f' (+{len(hitting) - 12} more)'
        return True, shown + extra
    return False, "only files that cannot affect this check (docs, CI files it ignores, the shell's browser-only code)"


def changed_paths(event):
    base = event['pull_request']['base']['sha']
    result = subprocess.run(
        ['git', 'diff', '--no-renames', '--name-only', base, 'HEAD'],
        cwd=ROOT, check=False, capture_output=True, text=True)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip()
        raise SystemExit(f'compatibility: cannot diff {base}...HEAD\n{detail}')
    return [line for line in result.stdout.splitlines() if line]


def write_output(name, value):
    with Path(os.environ['GITHUB_OUTPUT']).open('a') as output:
        output.write(f'{name}={value}\n')


def affected_main(which):
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text())
    event_name = os.environ['GITHUB_EVENT_NAME']
    paths = changed_paths(event) if event_name == 'pull_request' else None
    affected, reason = decide(which, event_name, event, paths)
    print(f'affected={str(affected).lower()}: {reason}')
    write_output('affected', str(affected).lower())
    write_output('reason', reason)
    # A skipped select step must still leave a valid matrix. fromJSON('') fails
    # the workflow even when the domain job's `if` is false.
    write_output('matrix', '{"include":[]}')
    write_output('has_containers', 'false')
    write_output('matrix_shared', '{"include":[]}')
    write_output('has_shared', 'false')
    write_output('matrix_after', '{"include":[]}')
    write_output('has_after', 'false')


def matrix_main():
    try:
        event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text())
        event_name = os.environ['GITHUB_EVENT_NAME']
        ref = os.environ.get('GITHUB_REF', '')
        selected = matrix(event, event_name, ref, os.environ.get('DOMAINS_AT', ''))
        if event_name == 'pull_request' and any(row['phase'] == 'lint' for row in selected['include']):
            base = event['pull_request']['base']['ref']
            write_output('platform_base', branch_commit('origin', f'refs/heads/{base}'))
        for rows, name, has in zip(stages(selected, event_name, ref),
                                   ('matrix', 'matrix_shared', 'matrix_after'),
                                   ('has_containers', 'has_shared', 'has_after')):
            encoded = json.dumps(rows, separators=(',', ':'))
            print(f'{name}={encoded}')
            write_output(name, encoded)
            write_output(has, str(bool(rows['include'])).lower())
    except (Refused, OSError, ValueError, KeyError) as refusal:
        raise SystemExit(f'compatibility: {refusal}') from None


def main(argv):
    if len(argv) == 1:
        matrix_main()
        return
    if len(argv) == 3 and argv[1] == 'affected' and argv[2] in ('domains', 'platform'):
        try:
            affected_main(argv[2])
        except (Refused, OSError, ValueError, KeyError) as refusal:
            raise SystemExit(f'compatibility: {refusal}') from None
        return
    if len(argv) == 4 and argv[1] == 'companion-ref':
        try:
            catalogue = load(CATALOGUE)
            role, container = argv[2:]
            expect(container in catalogue.get(role, {}), f'{role}/{container} is not in catalogue.json')
            event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text())
            overrides = companion_refs(event, os.environ['GITHUB_EVENT_NAME'], catalogue)
            print(overrides.get((role, container), 'refs/heads/main'))
        except (Refused, OSError, ValueError, KeyError) as refusal:
            raise SystemExit(f'compatibility: {refusal}') from None
        return
    raise SystemExit('usage: compatibility.py [affected domains|platform | companion-ref ROLE ID]')


if __name__ == '__main__':
    main(sys.argv)
