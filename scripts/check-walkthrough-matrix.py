#!/usr/bin/env python3
"""Verify both CI schedules against the Bash runner's runnable inventory."""
import collections
import json
import subprocess
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
runner = root / 'scripts/run-walkthroughs.sh'
planner = [sys.executable, root / 'scripts/plan-walkthroughs.py']
inventory = subprocess.check_output([runner, '--list'], cwd=root, text=True)
rows = [line.split('|') for line in inventory.splitlines()]
by_group = {}
for group, name, flag in rows:
    by_group.setdefault(group, {})[name] = flag == '1'


def schedule(*flags, source=inventory):
    output = subprocess.check_output([*planner, *flags], input=source, text=True)
    return json.loads(output)['include']


def check(jobs):
    scheduled = collections.Counter()
    assert len({job['name'] for job in jobs}) == len(jobs)
    for job in jobs:
        group = by_group[job['group']]
        names = job['tests'].split() or list(group)
        assert all(name in group for name in names)
        assert job['model'] == (any(group[name] for name in names) or
                                (job['name'] == 'base' and not job['tests']))
        scheduled.update(names)
    assert scheduled == collections.Counter(name for _, name, _ in rows)


jobs = schedule()
check(jobs)
check(schedule('--unsharded'))
assert jobs == schedule()
assert len([job for job in jobs if job['group'] == 'mounted']) == 1
base = [job['tests'].split() for job in jobs if job['group'] == 'base']
if {'bulk-import', 'bulk-update'} <= by_group.get('base', {}).keys():
    assert not any({'bulk-import', 'bulk-update'} <= set(batch) for batch in base)
unknown = 'base|ci-unmeasured-example|0\n'
assert any('ci-unmeasured-example' in job['tests'].split()
           for job in schedule(source=inventory + unknown))
for invalid in ('', inventory + inventory.splitlines()[0] + '\n', 'unknown|example|0\n'):
    probe = subprocess.run(planner, input=invalid, text=True, capture_output=True)
    assert probe.returncode != 0
print(f'{len(rows)} walkthroughs scheduled exactly once across {len(jobs)} batches; baseline matches')
