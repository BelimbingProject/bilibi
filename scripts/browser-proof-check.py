#!/usr/bin/env python3
"""Require browser proof on page/template changes. Compares HEAD with --base's merge base."""
import argparse
import os
import re
import subprocess
import sys

parser = argparse.ArgumentParser()
parser.add_argument('--base', default='origin/main')
args = parser.parse_args()
base = subprocess.check_output(['git', 'merge-base', args.base, 'HEAD'], text=True).strip()
changed = subprocess.check_output(['git', 'diff', '--name-only', '--no-renames', base, 'HEAD'], text=True).splitlines()
pages = [p for p in changed if p.startswith('apps/') and (p.endswith(('.html', '.askama')) or '/templates/' in p or '/pages/' in p or re.search(r'/page(?:s|_[^/]*)?\.rs$', p))]
if not pages:
    print('No pages or templates changed.')
    sys.exit(0)
body = re.sub(r'<!--.*?-->', '', os.environ.get('PR_BODY', ''), flags=re.S)
section = re.search(r'^##\s+Browser proof\s*\n(.*?)(?=^#{1,2}\s|\Z)', body, re.I | re.M | re.S)
filled = section and re.search(r'[^\s\-_*`\[\]():]', section.group(1))
reason = re.search(r'^\s*(?:[-*]\s*)?no visible change:\s*\S.*$', body, re.I | re.M)
if filled or reason:
    print('Browser proof supplied.')
else:
    print('Pages or templates changed; fill in ## Browser proof or write no visible change: <reason>.', file=sys.stderr)
    print('\n'.join(pages), file=sys.stderr)
    sys.exit(1)
