#!/usr/bin/env bash
# Keep artifact hashing in the resolver. An optional root supports fixtures.
set -euo pipefail

repo_root=${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
python3 - "$repo_root" <<'PY'
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
host = root / 'carina-plugin-host/src'
resolver = root / 'carina-provider-resolver/src/verified_artifact.rs'
violations = []

# Hmac<Sha256> and its Sha256-only import remain allowed. Match grouped and
# multiline Digest imports as well as direct calls, including split lines.
host_hash = re.compile(
    r'\bSha256\s*::\s*(?:digest|new|default)\b'
    r'|\bDigest\s*::\s*digest\b|\bSha512\w*\b'
    r'|\bsha2\s*::\s*Digest\b'
    r'|\buse\s+sha2\s*::\s*\{[^;]*\bDigest\b'
)
if not host.is_dir():
    violations.append('carina-plugin-host/src: missing source directory')
else:
    for path in sorted(host.rglob('*')):
        if not path.is_file():
            continue
        text = path.read_text()
        for match in host_hash.finditer(text):
            line = text.count('\n', 0, match.start()) + 1
            violations.append(f'{path.relative_to(root)}:{line}: forbidden host SHA hashing or Digest import')

if not resolver.is_file():
    violations.append('carina-provider-resolver/src/verified_artifact.rs: missing source file')
else:
    text = resolver.read_text()
    # Earlier test-support cfg attributes must not truncate the production scan.
    tests = re.search(r'#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*mod\s+tests\s*\{', text)
    production = text[:tests.start()] if tests else text
    count = len(re.findall(r'\bSha256\s*::\s*(?:digest|new)\b', production))
    if count != 1:
        violations.append(
            f'{resolver.relative_to(root)}: expected exactly one production Sha256::digest/new '
            f'occurrence (in hash_artifact), found {count}'
        )

if violations:
    print('ERROR: Provider wasm is hashed once in ProviderArtifactBytes; take ArtifactSha256 (carina#4719).', file=sys.stderr)
    for violation in violations:
        print(violation, file=sys.stderr)
    sys.exit(1)

print('OK: provider artifact hashing is confined to ProviderArtifactBytes (carina#4719).')
PY
