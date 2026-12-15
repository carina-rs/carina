#!/usr/bin/env bash
# Check production host code and WIT for provider-specific dependencies.
set -euo pipefail

repo_root=${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
cd "$repo_root"
violations=0

# ── Check 1: production host code and WIT ───────────────────────────────────
echo "=== Check 1: production host provider names / AWS identifiers ==="
if ! python3 - <<'CHECK_PROVIDER_NAMES'
from bisect import bisect_right
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path.cwd()
HIT = re.compile(r"(?<![A-Za-z])aws|Aws(?![a-z])|AWS|amazonaws|\bRegion\b")
TOKEN_CHARS = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.-")
RAW_STRING = re.compile(r'(?:br|cr|r)(#*)"')
CHAR = re.compile(r"(?:b)?'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|[^\n])|[^'\\\n])'")
WORD = re.compile(r"(?:r#)?[A-Za-z_][A-Za-z0-9_]*")
PERMANENT = {"carina-state/src/backends/s3.rs", "carina-state/Cargo.toml"}
errors = []


@dataclass
class Lexeme:
    value: str
    start: int
    end: int
    kind: str = "code"


def blank(clean, start, end):
    # Preserve source offsets and line numbers in every diagnostic.
    clean[start:end] = ["\n" if c == "\n" else " " for c in clean[start:end]]


def lex(source, language="rust"):
    """Keep literals atomic for structure, but retain their contents for the scan."""
    clean = list(source)
    tokens = []
    index = 0
    while index < len(source):
        start = index
        if source[index].isspace():
            index += 1
            continue
        if (language == "toml" and source[index] == "#") or (
            language != "toml" and source.startswith("//", index)
        ):
            end = source.find("\n", index)
            index = len(source) if end < 0 else end
            blank(clean, start, index)
            continue
        if language == "rust" and source.startswith("/*", index):
            depth, index = 1, index + 2
            while depth and index < len(source):
                if source.startswith("/*", index):
                    depth += 1
                    index += 2
                elif source.startswith("*/", index):
                    depth -= 1
                    index += 2
                else:
                    index += 1
            if depth:
                raise ValueError("unterminated block comment")
            blank(clean, start, index)
            continue
        raw = RAW_STRING.match(source, index) if language == "rust" else None
        char = CHAR.match(source, index) if language == "rust" else None
        kind = "literal"
        if raw:
            terminator = '"' + raw.group(1)
            end = source.find(terminator, raw.end())
            if end < 0:
                raise ValueError("unterminated raw string")
            index = end + len(terminator)
        elif char:
            index = char.end()
        elif source[index] == '"' or (language == "toml" and source[index] == "'") or (
            language == "rust" and source[index:index + 2] in {'b"', 'c"'}
        ):
            if source[index] in "bc":
                index += 1
            quote = source[index]
            delimiter = quote * 3 if language == "toml" and source.startswith(quote * 3, index) else quote
            index += len(delimiter)
            while index < len(source):
                if source[index] == "\\" and quote == '"':
                    index += 2
                elif source.startswith(delimiter, index):
                    index += len(delimiter)
                    break
                else:
                    index += 1
            else:
                raise ValueError("unterminated string")
        else:
            word = WORD.match(source, index)
            index = word.end() if word else index + 1
            kind = "code"
        tokens.append(Lexeme(source[start:index], start, index, kind))
    return tokens, clean


def string_value(literal):
    raw = RAW_STRING.match(literal)
    if raw:
        return literal[raw.end():len(literal) - len(raw.group(1)) - 1]
    # Paths and cfg feature names are Rust strings; handle Rust's escapes too.
    escapes = {"n": "\n", "r": "\r", "t": "\t", "0": "\0", "\\": "\\", '"': '"', "'": "'"}

    def unescape(match):
        value = match.group(1)
        if value.startswith("u{"):
            return chr(int(value[2:-1].replace("_", ""), 16))
        if value.startswith("x"):
            return chr(int(value[1:], 16))
        if value[0].isspace():
            return ""
        return escapes[value]

    return re.sub(r"\\(u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|\s+|.)", unescape, literal[1:-1])


def cfg_value(tokens):
    """Kleene three-valued logic: None means an unknown production condition."""
    values = [t.value for t in tokens]
    if values in (["test"], ["doctest"]):
        return False
    if len(tokens) == 3 and values[:2] == ["feature", "="]:
        return False if string_value(values[2]) in {"test-utils", "test-shutdown"} else None
    if len(tokens) < 3 or values[1] != "(" or values[-1] != ")":
        return None
    children, start, depth = [], 2, 0
    for index in range(2, len(tokens) - 1):
        value = values[index]
        if value == "," and depth == 0:
            children.append(cfg_value(tokens[start:index]))
            start = index + 1
        elif value == "(":
            depth += 1
        elif value == ")":
            depth -= 1
    if start < len(tokens) - 1:
        children.append(cfg_value(tokens[start:-1]))
    if values[0] == "not" and len(children) == 1:
        return None if children[0] is None else not children[0]
    if values[0] == "all":
        return False if False in children else None if None in children else True
    if values[0] == "any":
        return True if True in children else None if None in children else False
    return None


def delimiters(tokens):
    pairs, stack = {}, []
    closing = {")": "(", "]": "[", "}": "{"}
    for index, token in enumerate(tokens):
        if token.kind != "code":
            continue
        if token.value in {"(", "[", "{"}:
            stack.append(index)
        elif token.value in closing:
            if not stack or tokens[stack[-1]].value != closing[token.value]:
                raise ValueError(f"unbalanced delimiter at offset {token.start}")
            start = stack.pop()
            pairs[start] = index
    if stack:
        raise ValueError("unclosed delimiter")
    return pairs


class RustWalker:
    def __init__(self):
        self.scanned = {}
        self.active = set()

    def file(self, path, mod_rs=False):
        path = path.resolve()
        key = (path, mod_rs)
        if key in self.scanned:
            return
        if path in self.active:
            raise ValueError(f"recursive module: {path.relative_to(ROOT)}")
        self.active.add(path)
        source = path.read_text()
        tokens, clean = lex(source)
        pairs = delimiters(tokens)
        # Crate roots and #[path] inclusions both have mod.rs directory rules.
        module_dir = path.parent if mod_rs or path.name == "mod.rs" else path.with_suffix("")

        def item_end(start, limit):
            # use groups and const/static initializers end at ';', not their first
            # brace. Other item bodies end at their balanced closing brace.
            cursor = start
            while cursor < limit and tokens[cursor].value in {"pub", "unsafe", "async", "default"}:
                cursor += 1
                if cursor < limit and tokens[cursor].value == "(":
                    cursor = pairs[cursor] + 1
            keyword = tokens[cursor].value if cursor < limit else ""
            if keyword == "const":
                qualifier = cursor + 1
                while qualifier < limit and (
                    tokens[qualifier].value in {"unsafe", "extern"} or tokens[qualifier].kind == "literal"
                ):
                    qualifier += 1
                if qualifier < limit and tokens[qualifier].value == "fn":
                    keyword = "fn"
            semicolon = keyword in {"use", "static", "type", "let", "const"}
            item = keyword in {"fn", "impl", "mod", "struct", "enum", "union", "trait", "extern", "macro_rules", "macro"} or semicolon
            cursor = start
            angles = 0
            while cursor < limit:
                value = tokens[cursor].value
                if value == ";":
                    return cursor + 1
                if value == "," and not item and not angles:
                    return cursor + 1
                if value == "<":
                    angles += 1
                elif value == ">":
                    angles = max(0, angles - 1)
                if value in {"(", "[", "{"} and tokens[cursor].kind == "code":
                    end = pairs[cursor] + 1
                    if value == "{" and not semicolon and not angles:
                        return end + (end < limit and tokens[end].value == ";")
                    cursor = end
                else:
                    cursor += 1
            return limit

        def walk(start, limit, directory, path_directory):
            cursor = start
            while cursor < limit:
                attribute_start = cursor
                test_only, override = False, None
                while cursor < limit and tokens[cursor].value == "#":
                    bracket = cursor + 1
                    inner = bracket < limit and tokens[bracket].value == "!"
                    bracket += inner
                    if bracket >= limit or tokens[bracket].value != "[":
                        break
                    end = pairs[bracket]
                    attr = tokens[bracket + 1:end]
                    if len(attr) >= 3 and attr[0].value == "cfg" and attr[1].value == "(":
                        test_only |= cfg_value(attr[2:-1]) is False
                    if len(attr) == 3 and [t.value for t in attr[:2]] == ["path", "="]:
                        override = string_value(attr[2].value)
                    cursor = end + 1
                    if inner:
                        if test_only:
                            begin = tokens[start].start if start < limit else len(source)
                            finish = tokens[limit - 1].end if start < limit else len(source)
                            blank(clean, begin, finish)
                            return
                        attribute_start = cursor
                if cursor >= limit:
                    break
                if test_only:
                    end = item_end(cursor, limit)
                    blank(clean, tokens[attribute_start].start, tokens[end - 1].end)
                    cursor = end
                    continue
                # A visibility restriction may sit between attributes and mod.
                declaration = cursor
                if tokens[declaration].value == "pub":
                    declaration += 1
                    if declaration < limit and tokens[declaration].value == "(":
                        declaration = pairs[declaration] + 1
                if declaration < limit and tokens[declaration].value == "unsafe":
                    declaration += 1
                if declaration + 2 < limit and tokens[declaration].value == "mod":
                    name = tokens[declaration + 1].value.removeprefix("r#")
                    body = declaration + 2
                    if tokens[body].value == ";":
                        if override is not None:
                            child = path_directory / override
                            if not child.is_file():
                                raise ValueError(f"module file not found: {child.relative_to(ROOT)}")
                        else:
                            candidates = [directory / f"{name}.rs", directory / name / "mod.rs"]
                            found = [candidate for candidate in candidates if candidate.is_file()]
                            if len(found) != 1:
                                raise ValueError(f"expected one module file for {name} in {directory.relative_to(ROOT)}")
                            child = found[0]
                        self.file(child, mod_rs=override is not None)
                        cursor = body + 1
                        continue
                    if tokens[body].value == "{":
                        child_dir = path_directory / override if override is not None else directory / name
                        walk(body + 1, pairs[body], child_dir, child_dir)
                        cursor = pairs[body] + 1
                        continue
                token = tokens[cursor]
                if token.kind == "code" and token.value in {"(", "[", "{"}:
                    walk(cursor + 1, pairs[cursor], directory, path_directory)
                    cursor = pairs[cursor] + 1
                else:
                    cursor += 1

        walk(0, len(tokens), module_dir, path.parent)
        self.scanned[key] = (source, "".join(clean))
        self.active.remove(path)


def toml_production(source):
    tokens, clean = lex(source, "toml")
    pairs = delimiters(tokens)
    skip, start = False, 0
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if token.kind != "code" or token.value not in {"[", "{"}:
            index += 1
            continue
        end = pairs[index]
        prefix = source[source.rfind("\n", 0, token.start) + 1:token.start]
        if token.value != "[" or prefix.strip() or "\n" in source[token.start:tokens[end].end]:
            # Skip complete array/inline-table values, including nested arrays
            # whose opening bracket happens to be at the beginning of a line.
            index = end + 1
            continue
        if skip:
            blank(clean, start, token.start)
        array = tokens[index + 1].value == "["
        first, closing = index + 1 + array, end - array
        header = source[tokens[first].start:tokens[closing].start].strip()
        table = tomllib.loads(header + " = 0")
        keys = []
        while isinstance(table, dict):
            key, table = next(iter(table.items()))
            keys.append(key)
        skip = keys[0] == "dev-dependencies" or (
            len(keys) >= 3 and keys[0] == "target" and keys[2] == "dev-dependencies"
        )
        start = token.start
        index = end + 1
    if skip:
        blank(clean, start, len(source))
    return "".join(clean)


def scan_tree():
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
    manifests = {ROOT / "Cargo.toml"}
    walker = RustWalker()
    members = set()
    for pattern in workspace["members"]:
        matches = list(ROOT.glob(pattern))
        if not matches:
            raise ValueError(f"workspace member not found: {pattern}")
        members.update(matches)
    excluded = {path for pattern in workspace.get("exclude", []) for path in ROOT.glob(pattern)}
    for member in sorted(members - excluded):
        manifest = member / "Cargo.toml"
        data = tomllib.loads(manifest.read_text())
        name = data["package"]["name"]
        if name.startswith("carina-provider-") and name not in {"carina-provider-protocol", "carina-provider-resolver"}:
            continue
        manifests.add(manifest)
        roots = [member / "src/lib.rs", member / "src/main.rs", member / "build.rs"]
        roots.extend(sorted((member / "src/bin").glob("*.rs")))
        for path in roots:
            if path.is_file():
                walker.file(path, mod_rs=True)
    sources = {path: (path.read_text(), toml_production(path.read_text())) for path in manifests}
    for (path, _), (source, clean) in walker.scanned.items():
        if path in sources:
            # The same source may be reached as both a crate root and a module.
            previous = sources[path][1]
            clean = "".join(a if a != " " else b for a, b in zip(previous, clean))
        sources[path] = source, clean
    wit_files = sorted((ROOT / "carina-plugin-wit/wit").rglob("*.wit"))
    if not wit_files:
        errors.append("carina-plugin-wit/wit: the submodule must be checked out (no .wit files found)")
    for path in wit_files:
        source = path.read_text()
        sources[path] = source, "".join(lex(source, "wit")[1])
    occurrences = {}
    for path, (source, clean) in sorted(sources.items()):
        lines = source.splitlines()
        newlines = [match.start() for match in re.finditer("\n", source)]
        for hit in HIT.finditer(clean):
            start, end = hit.span()
            while start and clean[start - 1] in TOKEN_CHARS:
                start -= 1
            while end < len(clean) and clean[end] in TOKEN_CHARS:
                end += 1
            line = bisect_right(newlines, hit.start()) + 1
            occurrence = (path.relative_to(ROOT).as_posix(), line, clean[start:end])
            occurrences[occurrence] = lines[line - 1]
    return occurrences, len(sources), len({path for path, _ in walker.scanned})


def read_allowlist():
    path = ROOT / "scripts/provider-boundary-allowlist.txt"
    if not path.is_file():
        errors.append("scripts/provider-boundary-allowlist.txt: allowlist file is missing")
        return []
    entries, previous = [], None
    seen = set()
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        location = f"scripts/provider-boundary-allowlist.txt:{number}"
        encoded = line.encode("utf-8")
        if previous is not None and encoded < previous:
            errors.append(f"{location}: allowlist entries must be in sorted byte order")
        previous = encoded
        if line in seen:
            errors.append(f"{location}: duplicate allowlist entry")
        seen.add(line)
        fields = line.split(" | ")
        if len(fields) != 4:
            errors.append(f"{location}: expected exactly 4 fields separated by ' | '")
            continue
        filename, expression, owner, reason = fields
        if not filename or Path(filename).is_absolute() or ".." in Path(filename).parts:
            errors.append(f"{location}: path must be relative to the repository root")
        if not re.fullmatch(r"(?:carina|carina-plugin-wit)#[1-9][0-9]*|permanent", owner):
            errors.append(f"{location}: invalid owner {owner!r}; expected carina#<n>, carina-plugin-wit#<n>, or permanent")
        if not reason.strip():
            errors.append(f"{location}: reason must be non-empty")
        if owner == "permanent":
            if filename not in PERMANENT:
                errors.append(f"{location}: permanent is allowed only for the S3 state backend paths")
            if "s3 state backend" not in reason.lower():
                errors.append(f"{location}: permanent reason must mention the S3 state backend")
        try:
            pattern = re.compile(expression)
        except re.error as error:
            errors.append(f"{location}: invalid token-regex: {error}")
            continue
        entries.append((filename, pattern, owner, location))
    return entries


try:
    occurrences, file_count, rust_count = scan_tree()
    entries = read_allowlist()
    allowed = set()
    counts = Counter()
    by_path = defaultdict(list)
    for occurrence in occurrences:
        by_path[occurrence[0]].append(occurrence)
    for path, pattern, owner, location in entries:
        matches = {item for item in by_path[path] if pattern.fullmatch(item[2])}
        if not matches:
            errors.append(f"stale allowlist entry {location}: {path} | {pattern.pattern}; remove it")
        counts[owner] += len(matches)
        allowed.update(matches)
    for path, line, token in sorted(occurrences.keys() - allowed):
        print(f"VIOLATION (provider name / AWS identifier): {path}:{line}: {token}")
        print("  " + occurrences[path, line, token])
    for error in errors:
        print("VIOLATION (provider boundary scan): " + error)
    print(f"  Scanned {file_count} files ({rust_count} production Rust files); {len(occurrences)} production occurrence(s), {len(entries)} allowlist entry/entries.")
    for owner, count in sorted(counts.items()):
        print(f"  {owner}: {count} production occurrence(s)")
    violation_count = len(occurrences.keys() - allowed) + len(errors)
    print(f"  Total: {violation_count} provider name / AWS identifier violation(s).")
    sys.exit(bool(violation_count))
except (OSError, ValueError, KeyError) as error:
    print(f"VIOLATION (provider boundary scan): {error}")
    print("  Total: 1 provider name / AWS identifier violation(s).")
    sys.exit(1)
CHECK_PROVIDER_NAMES
then
    violations=$((violations + 1))
fi
echo "  Done."

# ── Check 6: provider builds cannot acquire host diagnostic authority ───────
echo "=== Check 6: provider diagnostic host features ==="
if ! python3 - <<'CHECK_PROVIDER_FEATURES'
from pathlib import Path
import sys
import tomllib

violations = []
workspace = tomllib.loads(Path('Cargo.toml').read_text()).get('workspace', {}).get('dependencies', {})
for manifest in sorted(Path('.').glob('*/Cargo.toml')):
    data = tomllib.loads(manifest.read_text())
    name = data['package']['name']
    if not (name == 'carina-plugin-sdk' or name.startswith('carina-provider-') and name not in {'carina-provider-protocol', 'carina-provider-resolver'}):
        continue
    tables = [data, *data.get('target', {}).values()]
    core_aliases = {'carina-core'}
    for table in tables:
        for section in ('dependencies', 'build-dependencies'):
            for alias, dependency in table.get(section, {}).items():
                dependency = dependency if isinstance(dependency, dict) else {}
                inherited = workspace.get(alias, {}) if dependency.get('workspace') else {}
                inherited = inherited if isinstance(inherited, dict) else {}
                package = dependency.get('package', inherited.get('package', alias))
                if package == 'carina-plugin-host':
                    violations.append(f'{manifest}: providers cannot depend on carina-plugin-host')
                if package == 'carina-core':
                    core_aliases.add(alias)
                    forbidden = {'provider-host', 'guest-runtime'} & (set(dependency.get('features', [])) | set(inherited.get('features', [])))
                    if forbidden:
                        violations.append(f'{manifest}: provider enables host features {sorted(forbidden)}')
    for feature, members in data.get('features', {}).items():
        for member in members:
            dependency, separator, enabled = member.partition('/')
            if separator and dependency.rstrip('?') in core_aliases and enabled in {'provider-host', 'guest-runtime'}:
                violations.append(f'{manifest}: feature {feature} enables host authority {member}')
for violation in violations:
    print('VIOLATION (provider diagnostic authority): ' + violation)
sys.exit(bool(violations))
CHECK_PROVIDER_FEATURES
then
    violations=$((violations + 1))
fi
echo "  Done."

# ── Result ────────────────────────────────────────────────────────────────────
echo ""
if [ "$violations" -gt 0 ]; then
    echo "ERROR: Found $violations provider boundary violation(s)."
    echo "Provider-agnostic crates must not contain provider-specific code."
    echo "Move provider-specific logic to the appropriate provider crate."
    exit 1
fi

echo "OK: All provider boundary checks passed."
