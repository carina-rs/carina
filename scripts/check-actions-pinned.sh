#!/usr/bin/env bash
# Require immutable refs for workflows and composite actions. An optional root supports fixtures.
set -euo pipefail

repo_root=${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
python3 - "$repo_root" <<'PY'
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
uses = re.compile(r'^\s*(?:-\s+)?uses:\s*(.*)$')
scalar = re.compile(r'''(?:"([^"]+)"|'([^']+)'|([^\s'"]+))(?:\s+#.*)?\s*''')
remote = re.compile(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*@[0-9a-f]{40}')
docker = re.compile(r'docker://[^\s@]+@sha256:[0-9a-f]{64}')
violations = []

for directory in ('workflows', 'actions'):
    for path in sorted((root / '.github' / directory).rglob('*')):
        if not path.is_file() or path.suffix not in ('.yml', '.yaml'):
            continue
        for number, line in enumerate(path.read_text().splitlines(), 1):
            match = uses.match(line)
            if not match:
                continue
            value = scalar.fullmatch(match[1])
            ref = next((group for group in value.groups() if group is not None), '') if value else ''
            if ref.startswith('./') or remote.fullmatch(ref) or docker.fullmatch(ref):
                continue
            violations.append(f'{path.relative_to(root)}:{number}: {line}')

if violations:
    print(
        'ERROR: Actions require a 40-character lowercase commit SHA; local refs and Docker sha256 digests are allowed.',
        file=sys.stderr,
    )
    for violation in violations:
        print(violation, file=sys.stderr)
    sys.exit(1)

print('OK: All GitHub Actions are pinned to commit SHAs or Docker digests.')
PY
