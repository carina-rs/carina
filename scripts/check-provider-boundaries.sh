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
HIT = re.compile(r"(?<![A-Za-z])aws|Aws(?:cc)?(?![a-z])|(?<![A-Z])AWS|amazonaws|\bRegion\b")
TOKEN_CHARS = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-")
RAW_STRING = re.compile(r'(?:br|cr|r)(#*)"')
CHAR = re.compile(r"(?:b)?'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|[^\n])|[^'\\\n])'")
WORD = re.compile(r"(?:r#)?[A-Za-z_][A-Za-z0-9_]*")
PERMANENT = {"carina-state/src/backends/s3.rs", "carina-state/Cargo.toml"}
# The set is the child issues of carina#4768; carina#4768 itself stands for its
# stage-3 line until child issues exist.
OWNERS = {
    "carina#4759", "carina#4760", "carina#4762", "carina#4763", "carina#4764",
    "carina#4765", "carina#4766", "carina#4768", "carina-plugin-wit#47", "permanent",
}
errors = []


def read_text(path):
    try:
        return path.read_text(encoding="utf-8")
    except (OSError, UnicodeError) as error:
        filename = path.relative_to(ROOT) if path.is_relative_to(ROOT) else path
        raise ValueError(f"{filename}: {error}") from error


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
        if language in {"rust", "wit", "pest"} and source.startswith("/*", index):
            depth, index = 1, index + 2
            while depth and index < len(source):
                if language != "pest" and source.startswith("/*", index):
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


def arguments(tokens):
    """Split a macro/meta argument list without splitting nested groups."""
    result, start, depth = [], 0, 0
    for index, token in enumerate(tokens):
        if token.kind != "code":
            continue
        if token.value in {"(", "[", "{"}:
            depth += 1
        elif token.value in {")", "]", "}"}:
            depth -= 1
        elif token.value == "," and depth == 0:
            result.append(tokens[start:index])
            start = index + 1
    if start < len(tokens):
        result.append(tokens[start:])
    return result


def literal_string(tokens, crate_dir):
    if len(tokens) == 1 and tokens[0].kind == "literal" and tokens[0].value.startswith(('"', 'r')):
        return string_value(tokens[0].value)
    if len(tokens) >= 4 and [t.value for t in tokens[1:3]] == ["!", "("] and tokens[-1].value == ")":
        parts = arguments(tokens[3:-1])
        if tokens[0].value == "env" and len(parts) == 1 and literal_string(parts[0], crate_dir) == "CARGO_MANIFEST_DIR":
            return str(crate_dir)
        if tokens[0].value == "concat":
            values = [literal_string(part, crate_dir) for part in parts]
            if all(value is not None for value in values):
                return "".join(values)
    return None


def conditional_paths(attr):
    if len(attr) < 3 or [t.value for t in attr[:2]] != ["cfg_attr", "("]:
        return []
    parts = arguments(attr[2:-1])
    if not parts or cfg_value(parts[0]) is False:
        return []
    paths = []
    for part in parts[1:]:
        if len(part) == 3 and [t.value for t in part[:2]] == ["path", "="]:
            paths.append(string_value(part[2].value))
        else:
            paths.extend(conditional_paths(part))
    return paths


class RustWalker:
    def __init__(self):
        self.scanned = {}
        self.text = {}
        self.skipped_includes = set()
        self.active = set()

    def included(self, path, tokens, crate_dir, source):
        pairs = delimiters(tokens)
        for index, token in enumerate(tokens):
            if token.value in {"include", "include_str", "include_bytes"} and token.kind == "code":
                if index + 2 >= len(tokens) or tokens[index + 1].value != "!" or tokens[index + 2].value not in {"(", "[", "{"}:
                    continue
                end = pairs[index + 2]
                parts = arguments(tokens[index + 3:end])
                target = literal_string(parts[0], crate_dir) if len(parts) == 1 else None
                if target is None:
                    if token.value == "include_bytes":
                        self.skipped_includes.add((path, token.start))
                        continue
                    line = source.count("\n", 0, token.start) + 1
                    raise ValueError(f"cannot follow non-literal {token.value}! at {path.relative_to(ROOT)}:{line}")
                child = (path.parent / target).resolve()
                if not child.is_file():
                    raise ValueError(f"{path.relative_to(ROOT)}: {token.value}! file not found: {child}")
                if token.value == "include":
                    self.file(child, crate_dir)
                elif token.value == "include_bytes":
                    # Binary assets are excluded from host provider-boundary scans.
                    continue
                elif child.suffix in {".md", ".mdx"}:
                    # Markdown is user documentation, outside the host provider boundary.
                    continue
                else:
                    self.text[child] = read_text(child)
            if token.value == "#" and index + 1 < len(tokens) and tokens[index + 1].value == "[":
                end = pairs[index + 1]
                attr = tokens[index + 2:end]
                if len(attr) == 3 and [t.value for t in attr[:2]] == ["grammar", "="]:
                    target = literal_string(attr[2:], crate_dir)
                    if target is not None:
                        child = (crate_dir / "src" / target).resolve()
                        if not child.is_file():
                            raise ValueError(f"{path.relative_to(ROOT)}: grammar file not found: {child}")
                        self.text[child] = read_text(child)

    def file(self, path, crate_dir, mod_rs=False):
        path = path.resolve()
        key = (path, crate_dir, mod_rs)
        if key in self.scanned:
            return
        if path in self.active:
            raise ValueError(f"recursive module: {path.relative_to(ROOT)}")
        self.active.add(path)
        source = read_text(path)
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
                # Non-items include enum discriminants, struct expressions and
                # match arms: their comparisons/shifts must not swallow a comma.
                if item and value == "<":
                    angles += 1
                elif item and value == ">":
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
                test_only, override, alternatives = False, None, []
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
                    alternatives.extend(conditional_paths(attr))
                    if len(attr) >= 3 and attr[0].value == "cfg_attr":
                        parts = arguments(attr[2:-1])
                        if parts and cfg_value(parts[0]) is False:
                            blank(clean, tokens[cursor].start, tokens[end].end)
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
                        candidates = [(path_directory / value, True) for value in alternatives]
                        if override is None:
                            defaults = [directory / f"{name}.rs", directory / name / "mod.rs"]
                            found = [candidate for candidate in defaults if candidate.is_file()]
                            if len(found) > 1 or not found and not alternatives:
                                raise ValueError(f"expected one module file for {name} in {directory.relative_to(ROOT)}")
                            candidates.extend((candidate, False) for candidate in found)
                        else:
                            candidates.append((path_directory / override, True))
                        for child, overridden in candidates:
                            if not child.is_file():
                                raise ValueError(f"module file not found: {child.relative_to(ROOT)}")
                            self.file(child, crate_dir, mod_rs=overridden)
                        cursor = body + 1
                        continue
                    if tokens[body].value == "{":
                        directories = [path_directory / value for value in alternatives]
                        directories.append(path_directory / override if override is not None else directory / name)
                        for child_dir in directories:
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
        clean = "".join(clean)
        # Scan attributes too (e.g. doc = include_str!), after test-only items
        # have been blanked, so their includes cannot pull test data into scope.
        self.included(path, [token for token in tokens if not clean[token.start].isspace()], crate_dir, source)
        self.scanned[key] = (source, clean)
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
    workspace = tomllib.loads(read_text(ROOT / "Cargo.toml"))["workspace"]
    manifests = {ROOT / "Cargo.toml"}
    walker = RustWalker()
    members = set()
    for pattern in workspace["members"]:
        matches = list(ROOT.glob(pattern))
        if not matches:
            raise ValueError(f"workspace member not found: {pattern}")
        members.update(matches)
    excluded = {path for pattern in workspace.get("exclude", []) for path in ROOT.glob(pattern)}
    pending = sorted(members - excluded)
    visited = set()
    while pending:
        member = pending.pop().resolve()
        if member in visited or not member.is_relative_to(ROOT) or member.is_relative_to(ROOT / "vendor"):
            continue
        visited.add(member)
        manifest = member / "Cargo.toml"
        data = tomllib.loads(read_text(manifest))
        # Cargo auto-members need not appear in workspace.members. Follow only
        # production/build dependencies, including target and inherited tables.
        for table in [data, *data.get("target", {}).values()]:
            for section in ("dependencies", "build-dependencies"):
                for alias, dependency in table.get(section, {}).items():
                    if not isinstance(dependency, dict):
                        continue
                    base = member
                    if dependency.get("workspace"):
                        dependency = workspace.get("dependencies", {}).get(alias, {})
                        base = ROOT
                    if isinstance(dependency, dict) and "path" in dependency:
                        pending.append((base / dependency["path"]).resolve())
        name = data["package"]["name"]
        if name.startswith("carina-provider-") and name not in {"carina-provider-protocol", "carina-provider-resolver"}:
            continue
        manifests.add(manifest)
        roots = [member / "src/lib.rs", member / "src/main.rs"]
        roots.extend(sorted((member / "src/bin").glob("*.rs")))
        roots.extend(sorted((member / "src/bin").glob("*/main.rs")))
        explicit = [target["path"] for target in [data.get("lib", {}), *data.get("bin", [])] if "path" in target]
        build = data["package"].get("build", True)
        if isinstance(build, str):
            explicit.append(build)
        elif build is not False:
            roots.append(member / "build.rs")
        for target in explicit:
            path = member / target
            if not path.is_file():
                raise ValueError(f"crate root not found: {path.relative_to(ROOT)}")
            roots.append(path)
        for path in roots:
            if path.is_file():
                walker.file(path, member, mod_rs=True)
    sources = {}
    for path in manifests:
        source = read_text(path)
        sources[path] = source, toml_production(source)
    for (path, _, _), (source, clean) in walker.scanned.items():
        if path in sources:
            # The same source may be reached as both a crate root and a module.
            previous = sources[path][1]
            clean = "".join(a if a != " " else b for a, b in zip(previous, clean))
        sources[path] = source, clean
    wit_files = sorted((ROOT / "carina-plugin-wit/wit").rglob("*.wit"))
    if not wit_files:
        errors.append("carina-plugin-wit/wit: the submodule must be checked out (no .wit files found)")
    for path in wit_files:
        source = read_text(path)
        sources[path] = source, "".join(lex(source, "wit")[1])
    # Embedded grammars ignore comments; other text keeps every line even when
    # the same file is also reached as Rust, TOML or WIT source.
    for path, source in walker.text.items():
        clean = "".join(lex(source, "pest")[1]) if path.suffix == ".pest" else source
        sources[path] = source, clean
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
            # Use the source span, not (line, token): two equal tokens on the
            # same line are two occurrences. Multiple HITs within one token
            # still identify just that one token occurrence.
            occurrence = (path.relative_to(ROOT).as_posix(), line, start, clean[start:end])
            occurrences[occurrence] = lines[line - 1]
    return occurrences, len(sources), len({path for path, _, _ in walker.scanned}), len(walker.skipped_includes)


def read_allowlist():
    path = ROOT / "scripts/provider-boundary-allowlist.txt"
    if not path.is_file():
        errors.append("scripts/provider-boundary-allowlist.txt: allowlist file is missing")
        return []
    entries, previous = [], None
    seen, path_tokens = set(), set()
    for number, line in enumerate(read_text(path).splitlines(), 1):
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
        filename, token_field, owner, reason = fields
        if not filename or Path(filename).is_absolute() or ".." in Path(filename).parts:
            errors.append(f"{location}: path must be relative to the repository root")
        if owner not in OWNERS:
            errors.append(f"{location}: invalid owner {owner!r}; expected one of {', '.join(sorted(OWNERS))}")
        if not reason.strip():
            errors.append(f"{location}: reason must be non-empty")
        if owner == "permanent":
            if filename not in PERMANENT:
                errors.append(f"{location}: permanent is allowed only for the S3 state backend paths")
            if "s3 state backend" not in reason.lower():
                errors.append(f"{location}: permanent reason must mention the S3 state backend")
        tokens = {}
        for spec in token_field.split(","):
            token, separator, count = spec.rpartition("=")
            if not spec or spec != spec.strip() or separator and (not token or token != token.strip()):
                errors.append(f"{location}: tokens must be a comma-separated list of non-empty literal tokens without surrounding whitespace")
                continue
            if not separator:
                errors.append(f"{location}: tokens must use token=count")
                continue
            key = (filename, token)
            if key in path_tokens:
                errors.append(f"{location}: duplicate allowlist token {token!r} for {filename}; a token may appear only once per path")
            path_tokens.add(key)
            if not re.fullmatch(r"[1-9][0-9]*", count):
                hint = "; remove the token instead of using zero" if count == "0" else ""
                errors.append(f"{location}: count for token {token!r} must be a positive integer{hint}")
                continue
            tokens[token] = int(count)
        entries.append((filename, tokens, owner, location))
    return entries


try:
    occurrences, file_count, rust_count, skipped_includes = scan_tree()
    entries = read_allowlist()
    allowed = set()
    counts = Counter()
    by_path = defaultdict(list)
    for occurrence in occurrences:
        by_path[occurrence[0]].append(occurrence)
    for path, tokens, owner, location in entries:
        matches = {item for item in by_path[path] if item[3] in tokens}
        name = f"{location}: {path} | {','.join(tokens)}"
        if not matches:
            errors.append(f"stale allowlist entry {name}; remove it")
        actual_counts = Counter(item[3] for item in matches)
        for token, expected in tokens.items():
            actual = actual_counts[token]
            if actual != expected:
                errors.append(f"allowlist count mismatch {location}: {path} | {token}: expected {expected} occurrence(s), actual {actual}")
            if actual == 0:
                errors.append(f"stale allowlist token {token!r} in {name}; remove it")
        counts[owner] += len(matches)
        allowed.update(matches)
    for path, line, start, token in sorted(occurrences.keys() - allowed):
        print(f"VIOLATION (provider name / AWS identifier): {path}:{line}: {token}")
        print("  " + occurrences[path, line, start, token])
    for error in errors:
        print("VIOLATION (provider boundary scan): " + error)
    print(f"  Scanned {file_count} files ({rust_count} production Rust files); {len(occurrences)} production occurrence(s), {len(entries)} allowlist entry/entries.")
    print(f"  Skipped {skipped_includes} non-literal include_bytes! site(s).")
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


def read_manifest(path):
    try:
        return tomllib.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError) as error:
        print(f'VIOLATION (provider diagnostic authority): {path}: {error}')
        sys.exit(1)


workspace = read_manifest(Path('Cargo.toml')).get('workspace', {}).get('dependencies', {})
for manifest in sorted(Path('.').glob('*/Cargo.toml')):
    data = read_manifest(manifest)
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
