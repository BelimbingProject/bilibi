#!/usr/bin/env python3
"""Build the CI matrix from the actual runnable list; timings only affect ordering."""
import argparse
import json
import re
import sys
from pathlib import Path

SHARDS = {'base': 4, 'privacy': 2, 'core': 4, 'web': 3, 'mounted': 1}
TIMINGS = Path(__file__).with_name('walkthrough-seconds.json')
NAME = re.compile(r'[a-z0-9][a-z0-9_-]*')


def plan(lines, timings, unsharded):
    groups = {group: [] for group in SHARDS}
    seen = set()
    for line in lines:
        group, name, model = line.strip().split('|')
        if group not in groups or not NAME.fullmatch(name) or name in seen or model not in ('0', '1'):
            raise ValueError(f'invalid or duplicate walkthrough: {line.strip()}')
        seen.add(name)
        groups[group].append((name, model == '1'))
    if not seen:
        raise ValueError('no walkthroughs listed')

    matrix = []
    for group, entries in groups.items():
        if unsharded:
            matrix.append({'group': group, 'name': group, 'tests': '', 'model': group == 'base'})
            continue
        if not entries:
            continue
        if group == 'mounted':
            # Keep the original mount/unmount sequence in its own checkout.
            matrix.append({'group': group, 'name': group, 'tests': '', 'model': any(m for _, m in entries)})
            continue
        n = min(SHARDS[group], len(entries))
        batches = [[] for _ in range(n)]
        loads = [0] * n
        # Unknown/new tests always run, with a conservative starting weight.
        def weight(entry):
            return max(1, timings.get(entry[0], 45))
        for entry in sorted(entries, key=lambda item: (-weight(item), item[0])):
            index = min(range(n), key=lambda i: (loads[i], i))
            batches[index].append(entry)
            loads[index] += weight(entry)
        for i, batch in enumerate(batches, start=1):
            matrix.append({
                'group': group,
                'name': f'{group}-{i}',
                'tests': ' '.join(name for name, _ in batch),
                'model': any(model for _, model in batch),
            })
    return {'include': matrix}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--unsharded', action='store_true')
    args = parser.parse_args()
    timings = json.loads(TIMINGS.read_text())
    print(json.dumps(plan(sys.stdin, timings, args.unsharded), separators=(',', ':')))


if __name__ == '__main__':
    main()
