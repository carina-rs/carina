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
provider_resolver = root / 'carina-provider-resolver/src/provider_resolver.rs'
violations = []

# Explicit path: reason entries for SHA hashing of unrelated host data.
host_sha_allowlist = {
    # 'carina-plugin-host/src/example.rs': 'Explain the unrelated data being hashed.',
}

# Preserve offsets and line numbers while ignoring Rust comments and literals.
non_code = re.compile(
    r'//[^\n]*|/\*|\b(?:br|cr|r)(?P<hashes>#*)"'
    r'|"(?:\\[\s\S]|[^"\\])*"'
    r"|'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|[\s\S])|[^'\\\n])'"
)


def rust_code(source):
    code = list(source)
    position = 0
    while match := non_code.search(source, position):
        end = match.end()
        if match.group() == '/*':
            depth = 1
            for delimiter in re.finditer(r'/\*|\*/', source[end:]):
                depth += 1 if delimiter.group() == '/*' else -1
                if depth == 0:
                    end += delimiter.end()
                    break
            else:
                end = len(source)
        elif match.group('hashes') is not None:
            closing = '"' + match.group('hashes')
            closing_start = source.find(closing, end)
            end = len(source) if closing_start < 0 else closing_start + len(closing)
        code[match.start():end] = [
            '\n' if char == '\n' else ' ' for char in source[match.start():end]
        ]
        position = end
    return ''.join(code)


def production_code(source):
    code = rust_code(source)
    production = list(code)
    test_modules = re.compile(
        r'#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*'
        r'(?:#\s*\[[^\]]*\]\s*)*'
        r'(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+(?:r#)?\w+\s*\{'
    )
    position = 0
    while module := test_modules.search(code, position):
        opening = module.end()
        closing = opening
        depth = 1
        while closing < len(code) and depth:
            depth += (code[closing] == '{') - (code[closing] == '}')
            closing += 1
        if depth:
            break
        # Only hide this module's body; production code can follow an inner
        # test module. Match braces after stripping comments and literals.
        production[opening:closing - 1] = [
            '\n' if char == '\n' else ' ' for char in code[opening:closing - 1]
        ]
        position = closing
    return ''.join(production)


use_statements = re.compile(r'\buse\b[^;]*;')


def check_import_aliases(path, code):
    found = False
    for statement in use_statements.finditer(code):
        # Track each branch's full path through grouped Rust use trees, so an
        # unrelated alias beside a sha2 import remains allowed.
        branch = []
        parents = []
        for token in re.finditer(r'(?:r#)?\w+|[{},]', statement.group()):
            name = token.group()
            if name == '{':
                parents.append(branch.copy())
            elif name == '}':
                branch = parents.pop()
            elif name == ',':
                branch = parents[-1].copy() if parents else []
            elif name == 'as':
                if any(part in ('Sha256', 'Digest', 'sha2') for part in branch):
                    line = code.count('\n', 0, statement.start() + token.start()) + 1
                    violations.append(
                        f'{path.relative_to(root)}:{line}: forbidden SHA import alias; '
                        'import Sha256, Digest, and sha2 items without aliases'
                    )
                    found = True
            elif name != 'use':
                branch.append(name[2:] if name.startswith('r#') else name)
    return found


# Also match qualified calls such as <Sha256 as sha2::digest::Digest>::digest.
one_shot_digest = r'\b(?:Sha256|Digest)\s*(?:>\s*)?::\s*digest\b'
# Hmac<Sha256> and its Sha256-only import remain allowed. Match grouped and
# multiline Digest imports at any depth under sha2, including split lines.
host_hash = re.compile(
    r'(?P<hmac>\bHmac\s*(?:::\s*)?<\s*(?:sha2\s*::\s*)?Sha256\s*>)|'
    + one_shot_digest
    + r'|\bSha256\s*(?:>\s*)?::\s*(?:new|default)\b|\bSha512\w*\b'
    r'|\bsha2\s*::\s*Digest\b'
    r'|\buse\s+[^;]*\bsha2\s*::[^;]*\bDigest\b'
)
host_violations = False
if not host.is_dir():
    violations.append('carina-plugin-host/src: missing source directory')
else:
    for path in sorted(host.rglob('*')):
        if not path.is_file():
            continue
        code = rust_code(path.read_text())
        if check_import_aliases(path, code):
            host_violations = True
        if host_sha_allowlist.get(str(path.relative_to(root))):
            continue
        for match in host_hash.finditer(code):
            # Consume the whole HMAC type before matching its inner Sha256.
            if match.group('hmac'):
                continue
            line = code.count('\n', 0, match.start()) + 1
            violations.append(f'{path.relative_to(root)}:{line}: forbidden host SHA hashing or Digest import')
            host_violations = True

if not resolver.is_file():
    violations.append('carina-provider-resolver/src/verified_artifact.rs: missing source file')
else:
    code = production_code(resolver.read_text())
    check_import_aliases(resolver, code)
    allowed = [(match.start(), match.end()) for match in use_statements.finditer(code)]
    for name in ('hash_artifact', 'compiled_cache_file_name'):
        functions = list(re.finditer(r'\bfn\s+' + name + r'\s*\(', code))
        if len(functions) != 1:
            violations.append(
                f'{resolver.relative_to(root)}: expected exactly one production fn {name}, '
                f'found {len(functions)}'
            )
        for function in functions:
            opening = code.find('{', function.end())
            depth = 1
            closing = opening + 1
            while opening >= 0 and closing < len(code) and depth:
                depth += (code[closing] == '{') - (code[closing] == '}')
                closing += 1
            if opening < 0 or depth:
                violations.append(f'{resolver.relative_to(root)}: missing body for fn {name}')
            else:
                allowed.append((opening + 1, closing - 1))
    for match in re.finditer(r'\b(?:Sha256|Digest)\b', code):
        if any(start <= match.start() < end for start, end in allowed):
            continue
        line = code.count('\n', 0, match.start()) + 1
        violations.append(
            f'{resolver.relative_to(root)}:{line}: {match.group()} is only allowed in use '
            'statements or the bodies of hash_artifact and compiled_cache_file_name'
        )

if not provider_resolver.is_file():
    violations.append('carina-provider-resolver/src/provider_resolver.rs: missing source file')
else:
    code = production_code(provider_resolver.read_text())
    check_import_aliases(provider_resolver, code)
    for match in re.finditer(one_shot_digest, code):
        line = code.count('\n', 0, match.start()) + 1
        violations.append(
            f'{provider_resolver.relative_to(root)}:{line}: forbidden one-shot digest; '
            'reuse ArtifactSha256 for retained artifact bytes'
        )

if violations:
    print('ERROR: Provider wasm is hashed once in the resolver; reuse ArtifactSha256 (carina#4719).', file=sys.stderr)
    if host_violations:
        print(
            'SHA hashing in carina-plugin-host is reserved because provider wasm is hashed '
            'once in the resolver (carina#4719); hashing unrelated data needs an explicit '
            'allow entry in this script.',
            file=sys.stderr,
        )
    for violation in violations:
        print(violation, file=sys.stderr)
    sys.exit(1)

print('OK: provider artifact hashing is confined to the resolver (carina#4719).')
PY
