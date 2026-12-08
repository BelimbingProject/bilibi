#!/usr/bin/env python3
"""Keep a restored Rust build fresh across CI jobs (docs/runtime-parity.md, CI build cache).

Cargo decides whether a Platform crate is stale by comparing its source
files' modification times with its compiled output. A fresh checkout gives
every file the checkout time, so a restored build looked stale and every job
recompiled all Platform crates even on a full cache hit. A saved build
records the commit it was compiled from; `settle` dates every tracked file
long ago and only the files changed since that commit now, so Cargo
recompiles exactly the crates the change can reach.

  rust-cache.py settle         after restoring a build, before Cargo runs
  rust-cache.py mark           record the commit the build in target was compiled from
  rust-cache.py save           before saving a build: mark it and drop linked programs
  rust-cache.py drop-older     delete all but the newest saved build of each kind (needs GH_TOKEN)
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import time

ROOT = Path.cwd()
MARKER = ROOT / 'target' / '.bilibi-cache-commit'
# Older than any build output, so an unchanged file never looks newer.
LONG_AGO = 946684800  # 2000-01-01


def git(*args, check=True):
    result = subprocess.run(['git', *args], cwd=ROOT, capture_output=True, text=True, check=False)
    if check and result.returncode != 0:
        raise SystemExit(f'rust-cache: git {" ".join(args)} failed: {result.stderr.strip()}')
    return result


def settle():
    if not MARKER.is_file():
        print('No restored build names its commit: Cargo compiles from the checkout as it is')
        return
    commit = MARKER.read_text().strip()
    if git('cat-file', '-e', f'{commit}^{{commit}}', check=False).returncode != 0:
        git('fetch', '--quiet', '--depth=1', 'origin', commit, check=False)
    changes = git('diff', '--no-renames', '--name-only', commit, 'HEAD', check=False)
    if changes.returncode != 0:
        print(f'The restored build was compiled from {commit[:12]}, which this checkout cannot compare: Cargo recompiles the Platform crates')
        return
    files = [name for name in git('ls-files', '-z').stdout.split('\0') if name]
    folders = {str(Path(name).parent) for name in files}
    for name in [*files, *folders]:
        path = ROOT / name
        if path.exists() and not path.is_symlink():
            os.utime(path, (LONG_AGO, LONG_AGO))
    now = time.time()
    changed = [name for name in changes.stdout.splitlines() if (ROOT / name).is_file()]
    for name in changed:
        os.utime(ROOT / name, (now, now))
    print(f'The restored build was compiled from {commit[:12]}; {len(changed)} file(s) changed since')


def mark():
    MARKER.parent.mkdir(parents=True, exist_ok=True)
    MARKER.write_text(git('rev-parse', 'HEAD').stdout.strip() + '\n')


def save():
    mark()
    # Linked programs are large and relinked anyway; keep what crates compile to.
    removed = 0
    for profile in ('debug', 'release'):
        folder = ROOT / 'target' / profile
        if not folder.is_dir():
            continue
        for name in ('examples', 'incremental'):
            if (folder / name).is_dir():
                subprocess.run(['rm', '-rf', str(folder / name)], check=True)
        programs = [path for path in folder.iterdir() if path.is_file()]
        programs += [path for path in (folder / 'deps').glob('*')
                     if path.is_file() and not path.suffix and os.access(path, os.X_OK)]
        for path in programs:
            removed += path.stat().st_size
            path.unlink()
    print(f'Recorded the commit and dropped {removed // 2**20} MiB of linked programs')


def drop_older():
    repository = os.environ['GITHUB_REPOSITORY']
    listed = subprocess.run(
        ['gh', 'api', '--paginate', f'repos/{repository}/actions/caches?ref=refs/heads/main&key=rust-&per_page=100',
         '--jq', '.actions_caches[] | [.id, .key, .created_at] | @tsv'],
        capture_output=True, text=True, check=True).stdout
    newest = {}
    entries = []
    for line in listed.splitlines():
        identifier, key, created = line.split('\t')
        # The key ends in the commit it was saved from; the rest names the build.
        kind = key.rsplit('-', 1)[0]
        entries.append((identifier, key, kind))
        if created > newest.get(kind, ('', ''))[0]:
            newest[kind] = (created, key)
    for identifier, key, kind in entries:
        if key != newest[kind][1]:
            subprocess.run(['gh', 'api', '-X', 'DELETE', f'repos/{repository}/actions/caches/{identifier}'],
                           check=True, capture_output=True)
            print(f'Deleted {key}')
    print(json.dumps({kind: key for kind, (_, key) in newest.items()}, indent=1))


def main(argv):
    commands = {'settle': settle, 'mark': mark, 'save': save, 'drop-older': drop_older}
    if len(argv) != 2 or argv[1] not in commands:
        raise SystemExit(f'usage: rust-cache.py {"|".join(commands)}')
    commands[argv[1]]()


if __name__ == '__main__':
    main(sys.argv)
