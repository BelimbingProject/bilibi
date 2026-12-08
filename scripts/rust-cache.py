#!/usr/bin/env python3
"""Keep a restored Rust build fresh across CI jobs (docs/runtime-parity.md, CI build cache).

Cargo decides whether a Platform crate is stale by comparing its source
files' modification times with its compiled output. A fresh checkout gives
every file the checkout time, so a restored build looked stale and every job
recompiled all Platform crates even on a full cache hit. A saved build
records the commit it was compiled from; `settle` dates every tracked file
long ago and only the files changed since that commit now (for a deleted one,
the nearest folder still there), so Cargo recompiles exactly the crates the
change can reach. When the build was compiled from the checked-out commit, the
Git ref files apps/web/build.rs watches are dated long ago too.

  rust-cache.py settle         after restoring a build, before Cargo runs
  rust-cache.py mark           record the commit the build in target was compiled from
  rust-cache.py save           before saving a build: mark it and drop linked programs
  rust-cache.py drop-older PREFIX
                               keep the newest saved build of each kind whose key
                               starts with PREFIX and delete the older ones (needs GH_TOKEN)
"""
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
    changes = git('diff', '--no-renames', '--name-only', '-z', commit, 'HEAD', check=False)
    if changes.returncode != 0:
        print(f'The restored build was compiled from {commit[:12]}, which this checkout cannot compare: Cargo recompiles the Platform crates')
        return
    files = [name for name in git('ls-files', '-z').stdout.split('\0') if name]
    folders = {str(Path(name).parent) for name in files}
    refs = []
    if commit == git('rev-parse', 'HEAD').stdout.strip():
        for name in ('HEAD', 'refs/heads', 'packed-refs'):
            path = ROOT / git('rev-parse', '--git-path', name).stdout.strip()
            refs += [path, *path.rglob('*')]
    for name in [*files, *folders, *refs]:
        path = ROOT / name
        if path.exists() and not path.is_symlink():
            os.utime(path, (LONG_AGO, LONG_AGO))
    now = time.time()
    changed = [name for name in changes.stdout.split('\0') if name]
    for name in changed:
        path = ROOT / name
        while not path.exists():
            path = path.parent
        os.utime(path, (now, now))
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


def drop_older(prefix):
    repository = os.environ['GITHUB_REPOSITORY']
    listed = subprocess.run(
        ['gh', 'api', '--paginate', f'repos/{repository}/actions/caches?ref=refs/heads/main&key={prefix}&per_page=100',
         '--jq', '.actions_caches[] | [.id, .key, .created_at] | @tsv'],
        capture_output=True, text=True, check=False)
    if listed.returncode != 0:
        print(f'::warning::Could not list the saved builds: {listed.stderr.strip()}')
        return
    entries = [line.split('\t') for line in listed.stdout.splitlines()]
    newest = set()
    for identifier, key, _ in sorted(entries, key=lambda entry: entry[2], reverse=True):
        # A key ends in the ISO week (2026-W50) and the commit it was saved
        # from; the rest names the build.
        kind = key.rsplit('-', 3)[0]
        if kind not in newest:
            newest.add(kind)
            continue
        deleted = subprocess.run(['gh', 'api', '-X', 'DELETE', f'repos/{repository}/actions/caches/{identifier}'],
                                 capture_output=True, text=True, check=False)
        print(f'Deleted {key}' if deleted.returncode == 0
              else f'::warning::Could not delete {key}: {deleted.stderr.strip()}')


def main(argv):
    commands = {'settle': (settle, 0), 'mark': (mark, 0), 'save': (save, 0), 'drop-older': (drop_older, 1)}
    command, arguments = commands.get(argv[1] if len(argv) > 1 else '', (None, 0))
    if command is None or len(argv) != 2 + arguments:
        raise SystemExit('usage: rust-cache.py settle|mark|save|drop-older PREFIX')
    command(*argv[2:])


if __name__ == '__main__':
    main(sys.argv)
