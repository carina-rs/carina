#!/usr/bin/env bash
# Exercise production-source discovery and the shrinking allowlist without builds.
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
checker="$repo_root/scripts/check-provider-boundaries.sh"
fixture_dir=$(mktemp -d "${TMPDIR:-/tmp}/carina-provider-boundaries.XXXXXX")
trap 'rm -rf "$fixture_dir"' EXIT
fixture="$fixture_dir/repo"
failures=0
valid_fixtures=0
regressions=0

reset_fixture() {
    rm -rf "$fixture"
    mkdir -p "$fixture/scripts" "$fixture/host/src" "$fixture/carina-plugin-wit/wit"
    cat > "$fixture/Cargo.toml" <<'EOF'
[workspace]
members = ["host"]
EOF
    cat > "$fixture/host/Cargo.toml" <<'EOF'
[package]
name = "fixture-host"
version = "0.1.0"
EOF
    printf 'pub fn production() {}\n' > "$fixture/host/src/lib.rs"
    printf 'package fixture:boundary;\nworld provider {}\n' > "$fixture/carina-plugin-wit/wit/world.wit"
    : > "$fixture/scripts/provider-boundary-allowlist.txt"
}

assert_accepted() {
    local output expected
    valid_fixtures=$((valid_fixtures + 1))
    if ! output=$(bash "$checker" "${2:-$fixture}" 2>&1); then
        printf 'FAIL: rejected %s:\n%s\n' "$1" "$output" >&2
        failures=$((failures + 1))
    else
        for expected in "${@:3}"; do
            if [[ "$output" != *"$expected"* ]]; then
                printf 'FAIL: unexpected diagnostic for %s (missing %s):\n%s\n' "$1" "$expected" "$output" >&2
                failures=$((failures + 1))
                return
            fi
        done
        printf 'PASS: accepted %s\n' "$1"
        if [[ "${2:-}" == "$repo_root" ]]; then
            printf '%s\n' "$output"
        fi
    fi
}

assert_rejected() {
    local description="$1" output expected
    shift
    regressions=$((regressions + 1))
    if output=$(bash "$checker" "$fixture" 2>&1); then
        printf 'FAIL: accepted %s\n' "$description" >&2
        failures=$((failures + 1))
        return
    fi
    for expected in "$@"; do
        if [[ "$output" != *"$expected"* ]]; then
            printf 'FAIL: unexpected diagnostic for %s (missing %s):\n%s\n' "$description" "$expected" "$output" >&2
            failures=$((failures + 1))
            return
        fi
    done
    printf 'PASS: rejected %s\n' "$description"
}

make_crate() {
    mkdir -p "$fixture/$1/src"
    printf '[package]\nname = "%s"\nversion = "0.1.0"\n' "${2:-fixture-dependency}" > "$fixture/$1/Cargo.toml"
    printf 'pub fn clean() {}\n' > "$fixture/$1/src/lib.rs"
}

reset_fixture
assert_accepted 'a clean tree'

printf 'const PROVIDER: &str = "aws";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a new production literal' \
    'VIOLATION (provider name / AWS identifier): host/src/lib.rs:1: aws' \
    'const PROVIDER: &str = "aws";'

printf 'host/src/lib.rs | aws=1 | carina#4775 | Move credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'an allowlisted occurrence'

printf 'const PROVIDER: &str = "awscc";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'fullmatch rather than a token prefix' 'host/src/lib.rs:1: awscc' 'stale allowlist entry' 'remove it'

reset_fixture
printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
printf 'const ANOTHER: &str = "aws";\n' >> "$fixture/host/src/lib.rs"
assert_rejected 'one more occurrence of an existing allowlisted token' \
    'allowlist count mismatch' 'host/src/lib.rs | aws' 'expected 1 occurrence(s), actual 2'
printf 'host/src/lib.rs | aws=3 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'one fewer occurrence while an entry still matches' 'expected 3 occurrence(s), actual 2'
printf 'const VALUE: &str = "aws aws";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'repeated allowlisted tokens on the same line' 'expected 1 occurrence(s), actual 2'
printf 'host/src/lib.rs | aws=2 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'two distinct occurrences on the same line'
printf 'host/src/lib.rs | aws=1,awscc=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'a stale token in an entry whose total count still matches' "stale allowlist token 'awscc'"
printf 'const VALUE: &str = "aws awscc";\n' > "$fixture/host/src/lib.rs"
assert_accepted 'a comma-separated list of literal tokens'

reset_fixture
printf 'const VALUE: &str = "aws aws";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws=2,AWS=0 | carina#4765 | Provider examples\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'a zero count for an absent token in a mixed entry' 'must be a positive integer' 'remove the token'
printf 'host/src/lib.rs | aws=2 | carina#4765 | Provider examples\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'removing a dropped token from an entry'
printf 'const VALUE: &str = "aws aws AWS";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws=2,AWS=1 | carina#4765 | Provider examples\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'distinct exact positive counts in the same entry'
printf 'const VALUE: &str = "aws AWS AWS";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a token swap while both tokens remain present and the total is unchanged' \
    'host/src/lib.rs | aws: expected 2 occurrence(s), actual 1' \
    'host/src/lib.rs | AWS: expected 1 occurrence(s), actual 2'

for target in host/src/lib.rs host/src/missing.rs host/src/unreachable.rs; do
    reset_fixture
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/unreachable.rs"
    printf '%s | aws=0 | carina#4775 | Removed code\n' "$target" > "$fixture/scripts/provider-boundary-allowlist.txt"
    assert_rejected "a zero-only entry for $target" 'must be a positive integer' 'remove the token'
done
printf 'host/src/unreachable.rs | aws=1 | carina#4775 | Unreachable code\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'a positive-count entry for an existing unscanned file' 'stale allowlist entry' 'remove it'

reset_fixture
printf 'fn f() { self.aws_message.is_some(); }\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws_message=1 | carina#4775 | Provider error\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'a field access counts only the provider identifier'
printf 'fn f() { error.aws_message.as_ref(); }\n' > "$fixture/host/src/lib.rs"
assert_accepted 'unrelated receiver and method changes keep the same token'
printf 'const VALUE: &str = "aws.Region.ap_northeast_1";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | Region=1,aws=1 | carina#4765 | Region examples\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'a dotted provider region yields separate aws and Region tokens'
printf 'const VALUE: &str = "aws.Region.us_east_1";\n' > "$fixture/host/src/lib.rs"
assert_accepted 'an unrelated dotted suffix keeps the same provider tokens'
printf 'const VALUE: &str = "aws.Region.ap_northeast_1";\n' > "$fixture/host/src/lib.rs"
: > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'separate diagnostics for each provider identifier in a dotted name' \
    'host/src/lib.rs:1: aws' 'host/src/lib.rs:1: Region' 'Total: 2 provider name / AWS identifier violation(s).'
printf 'const VALUE: &str = "aws.aws";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws=2 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'equal provider tokens separated by a dot count twice'
printf 'const VALUE: &str = "aws_Aws";\n' > "$fixture/host/src/lib.rs"
printf 'host/src/lib.rs | aws_Aws=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'multiple HIT matches within one literal token count once'
printf 'host/src/lib.rs | aws.aws=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
printf 'const VALUE: &str = "awsXaws";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'literal dots cannot match arbitrary characters' 'host/src/lib.rs:1: awsXaws' "stale allowlist token 'aws.aws'"
printf 'host/src/lib.rs | aws.*=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'a regex wildcard has no allowlist authority' 'host/src/lib.rs:1: awsXaws' "stale allowlist token 'aws.*'"

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
#[cfg(test)]
mod tests {
    const SOURCE: &str = r#"aws
}
"#;
    const BYTES: &[u8] = br"aws
}
";
    const ESCAPED: &[u8] = b"aws\"}";
    const BRACE: char = '}';
    fn borrowing<'a>(value: &'a str) -> &'a str { value }
}
EOF
assert_accepted 'test modules with multiline raw/byte strings, escaped quotes, chars and lifetimes'
printf 'const LIVE: &str = "awscc";\n' >> "$fixture/host/src/lib.rs"
assert_rejected 'production after a test string with a brace at column zero' \
    'host/src/lib.rs:13: awscc' 'const LIVE: &str = "awscc";' 'Total: 1 provider name / AWS identifier violation(s).'

for predicate in \
    'test' 'doctest' 'feature = "test-utils"' 'feature = "test-shutdown"' \
    'any(test, feature = "test-utils")' 'all(test, unix)' \
    'not(not(test))' 'all(not(test), feature = "test-shutdown")' 'any()'; do
    reset_fixture
    printf '#[cfg(%s)]\nmod x;\n' "$predicate" > "$fixture/host/src/lib.rs"
    printf 'const PROVIDER: &str = "aws";\n' > "$fixture/host/src/x.rs"
    assert_accepted "a module gated by cfg($predicate)"
done

for predicate in \
    'any(target_arch = "wasm32", test)' 'unix' 'feature = "production"' \
    'all(not(test), unix)' 'not(feature = "test-utils")' 'not(all(test, unix))' 'all()'; do
    reset_fixture
    printf '#[cfg(%s)]\nmod x;\n' "$predicate" > "$fixture/host/src/lib.rs"
    printf 'const PROVIDER: &str = "aws";\n' > "$fixture/host/src/x.rs"
    assert_rejected "a production-capable cfg($predicate) module" 'host/src/x.rs:1: aws'
done

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
struct Host;
struct Wrapper<const N: usize>;
#[cfg(test)]
use aws::{Aws, Region};
#[cfg(feature = "test-utils")]
#[allow(dead_code)]
fn helper() { let source = r##"aws } "#"##; }
#[cfg(all(test, unix))]
impl Host { fn helper() { let _ = "aws"; } }
#[cfg(doctest)]
const VALUE: &str = { "aws" };
#[cfg(test)]
static STATIC: &str = "aws";
#[cfg(test)]
pub const unsafe extern "C" fn qualified() { let _ = "aws"; }
#[cfg(test)]
fn generic() -> Wrapper<{ 1 }> { let _ = "aws"; loop {} }
#[cfg(unix)]
#[cfg(test)]
mod absent;
pub fn production() {}
EOF
assert_accepted 'test-only functions, impls, use groups, const blocks, statics and stacked cfgs'
printf 'pub fn later() { let _ = "aws"; }\n' >> "$fixture/host/src/lib.rs"
assert_rejected 'production following test-only items' 'pub fn later() { let _ = "aws"; }'

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
struct Host {
    #[cfg(test)]
    hidden: Aws,
    normal: bool,
}
enum Value {
    #[cfg(test)]
    Aws,
    Plain,
}
EOF
assert_accepted 'test-only fields and enum variants'
printf 'struct Live { #[cfg(test)] hidden: bool, visible: Aws }\n' >> "$fixture/host/src/lib.rs"
assert_rejected 'a production field following a test-only field' 'visible: Aws'

reset_fixture
printf 'enum E { #[cfg(test)] A = 1 << 2, Aws = 8, }\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a production enum discriminant after a test-only shift' 'host/src/lib.rs:1: Aws' 'Total: 1 provider name / AWS identifier violation(s).'
printf 'fn f() { S { #[cfg(test)] a: x < y, b: "aws" }; }\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a production struct-expression field after a test-only comparison' 'host/src/lib.rs:1: aws' 'Total: 1 provider name / AWS identifier violation(s).'
printf 'fn f() { match x { #[cfg(test)] a if x < y => 0, _ => "aws", } }\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a production match arm after a test-only comparison' 'host/src/lib.rs:1: aws'

reset_fixture
printf 'mod x;\n' > "$fixture/host/src/lib.rs"
printf '#![cfg(test)]\nconst VALUE: &str = "aws";\nmod absent;\n' > "$fixture/host/src/x.rs"
assert_accepted 'a file with an inner test cfg'

reset_fixture
printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/unreachable.rs"
assert_accepted 'unreachable Rust files'
printf 'mod unreachable;\n' > "$fixture/host/src/lib.rs"
assert_rejected 'the same file after a production declaration' 'host/src/unreachable.rs:1: aws'

reset_fixture
printf 'mod tests;\n' > "$fixture/host/src/lib.rs"
printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/tests.rs"
assert_rejected 'a production module named tests' 'host/src/tests.rs:1: aws'

for layout in flat directory inline nested-inline path path-in-file path-in-inline inline-path path-siblings path-inline-children; do
    reset_fixture
    case "$layout" in
        flat)
            printf 'mod flat;\n' > "$fixture/host/src/lib.rs"
            printf 'mod leaf;\n' > "$fixture/host/src/flat.rs"
            leaf='flat/leaf.rs' ;;
        directory)
            mkdir -p "$fixture/host/src/directory"
            printf 'mod directory;\n' > "$fixture/host/src/lib.rs"
            printf 'mod leaf;\n' > "$fixture/host/src/directory/mod.rs"
            leaf='directory/leaf.rs' ;;
        inline)
            printf 'mod a { pub(crate) mod b; }\n' > "$fixture/host/src/lib.rs"
            leaf='a/b.rs' ;;
        nested-inline)
            printf 'mod flat;\n' > "$fixture/host/src/lib.rs"
            printf 'mod a { mod b; }\n' > "$fixture/host/src/flat.rs"
            leaf='flat/a/b.rs' ;;
        path)
            printf '#[path = "renamed.rs"]\nmod different;\n' > "$fixture/host/src/lib.rs"
            leaf='renamed.rs' ;;
        path-in-file)
            printf 'mod flat;\n' > "$fixture/host/src/lib.rs"
            printf '#[path = "renamed.rs"]\nmod different;\n' > "$fixture/host/src/flat.rs"
            leaf='renamed.rs' ;;
        path-in-inline)
            printf 'mod flat;\n' > "$fixture/host/src/lib.rs"
            printf 'mod a { #[path = r#"renamed.rs"#] mod different; }\n' > "$fixture/host/src/flat.rs"
            leaf='flat/a/renamed.rs' ;;
        inline-path)
            printf '#[path = "custom"]\nmod a { mod b; }\n' > "$fixture/host/src/lib.rs"
            leaf='custom/b.rs' ;;
        path-siblings)
            printf '#[path = "renamed.rs"]\nmod different;\n' > "$fixture/host/src/lib.rs"
            printf 'mod leaf;\n' > "$fixture/host/src/renamed.rs"
            leaf='leaf.rs' ;;
        path-inline-children)
            printf '#[path = "renamed.rs"]\nmod different;\n' > "$fixture/host/src/lib.rs"
            printf 'mod a { mod b; }\n' > "$fixture/host/src/renamed.rs"
            leaf='a/b.rs' ;;
    esac
    mkdir -p "$(dirname "$fixture/host/src/$leaf")"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/$leaf"
    assert_rejected "$layout module resolution" "host/src/$leaf:1: aws"
done

for predicate in 'unix' 'not(test)' 'any(test, unix)'; do
    reset_fixture
    printf '#[cfg_attr(%s, path = "alternate.rs")]\nmod selected;\n' "$predicate" > "$fixture/host/src/lib.rs"
    printf 'pub fn clean() {}\n' > "$fixture/host/src/selected.rs"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/alternate.rs"
    assert_rejected "a cfg_attr($predicate) module path" 'host/src/alternate.rs:1: aws'
    printf 'pub fn clean() {}\n' > "$fixture/host/src/alternate.rs"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/selected.rs"
    assert_rejected "the default alongside a cfg_attr($predicate) path" 'host/src/selected.rs:1: aws'
done

for path in first second third; do
    reset_fixture
    cat > "$fixture/host/src/lib.rs" <<'EOF'
#[cfg_attr(unix, path = "first.rs", path = "second.rs")]
#[cfg_attr(feature = "production", path = "third.rs")]
mod selected;
EOF
    for candidate in first second third selected; do
        printf 'pub fn clean() {}\n' > "$fixture/host/src/$candidate.rs"
    done
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/$path.rs"
    assert_rejected "every cfg_attr candidate ($path)" "host/src/$path.rs:1: aws"
done

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
#[cfg_attr(a, path = "first.rs")]
#[cfg_attr(b, path = "second.rs")]
mod selected;
EOF
for candidate in first second; do
    printf 'pub fn clean() {}\n' > "$fixture/host/src/$candidate.rs"
done
assert_accepted 'stacked cfg_attr paths without a default module file'
for candidate in first second; do
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/$candidate.rs"
    assert_rejected "each cfg_attr alternative without a default ($candidate)" "host/src/$candidate.rs:1: aws"
    printf 'pub fn clean() {}\n' > "$fixture/host/src/$candidate.rs"
done
rm "$fixture/host/src/second.rs"
assert_rejected 'a missing cfg_attr alternative without a default' 'module file not found: host/src/second.rs'

reset_fixture
printf 'mod missing;\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a module with neither alternatives nor a default' 'expected one module file for missing in host/src'

for predicate in 'test' 'any(test, feature = "test-utils")' 'all(test, unix)'; do
    reset_fixture
    printf '#[cfg_attr(%s, path = "aws_tests.rs")]\nmod selected;\n' "$predicate" > "$fixture/host/src/lib.rs"
    printf 'pub fn clean() {}\n' > "$fixture/host/src/selected.rs"
    assert_accepted "a missing test-only cfg_attr($predicate) path"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/aws_tests.rs"
    assert_accepted "an existing test-only cfg_attr($predicate) path"
done

reset_fixture
printf '#[cfg_attr(unix, path = "missing.rs")]\nmod selected;\n' > "$fixture/host/src/lib.rs"
touch "$fixture/host/src/selected.rs"
assert_rejected 'a missing production-capable cfg_attr path' 'module file not found: host/src/missing.rs'

reset_fixture
printf 'include!("nested/fragment.rs");\n' > "$fixture/host/src/lib.rs"
mkdir -p "$fixture/host/src/nested"
cat > "$fixture/host/src/nested/fragment.rs" <<'EOF'
// aws is only a comment
#[cfg(test)] const TEST: &str = "aws";
include!("leaf.rs");
EOF
printf 'pub fn clean() {}\n' > "$fixture/host/src/nested/leaf.rs"
assert_accepted 'transitive include! files are Rust with comments and test cfgs'
printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/nested/leaf.rs"
assert_rejected 'transitive include! paths relative to each including file' 'host/src/nested/leaf.rs:1: aws'

for macro in include include_str include_bytes; do
    reset_fixture
    printf 'mod nested;\n' > "$fixture/host/src/lib.rs"
    printf '%s!(concat!(env!("CARGO_MANIFEST_DIR"), "/data/", "fragment",));\n' "$macro" > "$fixture/host/src/nested.rs"
    mkdir -p "$fixture/host/data"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/data/fragment"
    if [[ "$macro" == include_bytes ]]; then
        assert_accepted "$macro! with CARGO_MANIFEST_DIR skips binary assets from a nested module"
    else
        assert_rejected "$macro! with CARGO_MANIFEST_DIR from a nested module" 'host/data/fragment:1: aws'
    fi
    rm "$fixture/host/data/fragment"
    assert_rejected "a missing $macro! concat literal target" "$macro! file not found:"
done

for macro in include_str include_bytes; do
    reset_fixture
    printf 'const VALUE: &str = %s!(r#"data.txt"#);\n' "$macro" > "$fixture/host/src/lib.rs"
    cat > "$fixture/host/src/data.txt" <<'EOF'
// aws
#[cfg(test)]
"AWS"
EOF
    if [[ "$macro" == include_bytes ]]; then
        assert_accepted 'include_bytes! skips assets even with a text extension'
    else
        assert_rejected 'include_str! scans every line of other targets as plain text' \
            'host/src/data.txt:1: aws' 'host/src/data.txt:3: AWS' 'Total: 2 provider name / AWS identifier violation(s).'
    fi
    rm "$fixture/host/src/data.txt"
    assert_rejected "a missing $macro! literal target" "$macro! file not found:"
done

reset_fixture
printf 'include!("absent.rs");\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a missing include! literal target' 'include! file not found:'

reset_fixture
printf 'const BYTES: &[u8] = include_bytes!("data.bin");\n' > "$fixture/host/src/lib.rs"
printf '\377\376\naws\n' > "$fixture/host/src/data.bin"
assert_accepted 'include_bytes! skips binary assets containing aws and non-UTF-8 bytes'
rm "$fixture/host/src/data.bin"
assert_rejected 'a missing include_bytes! binary asset' 'include_bytes! file not found:'

for inclusion in grammar include_str; do
    reset_fixture
    printf 'mod nested { mod parser; }\n' > "$fixture/host/src/lib.rs"
    mkdir -p "$fixture/host/src/nested"
    if [[ "$inclusion" == grammar ]]; then
        printf '#[grammar = "syntax.pest"]\nstruct Parser;\n' > "$fixture/host/src/nested/parser.rs"
        missing_message='grammar file not found:'
    else
        printf 'const GRAMMAR: &str = include_str!("../syntax.pest");\n' > "$fixture/host/src/nested/parser.rs"
        missing_message='include_str! file not found:'
    fi
    printf '// aws\nword = { "clean" } // AWS\n' > "$fixture/host/src/syntax.pest"
    assert_accepted "$inclusion pest grammar ignores line comments"
    printf 'provider = { "aws" }\n' >> "$fixture/host/src/syntax.pest"
    assert_rejected "$inclusion pest grammar scans string literals" \
        'host/src/syntax.pest:3: aws' 'Total: 1 provider name / AWS identifier violation(s).'
    printf 'word = { "//aws" }\n' > "$fixture/host/src/syntax.pest"
    assert_rejected "$inclusion pest grammar keeps comment markers inside strings" \
        'host/src/syntax.pest:1: aws' 'Total: 1 provider name / AWS identifier violation(s).'
    cat > "$fixture/host/src/syntax.pest" <<'EOF'
/* aws
   AWS Region
*/ word = { "clean" } /* Aws amazonaws */
EOF
    assert_accepted "$inclusion pest grammar ignores multiline and inline block comments"
    printf 'provider = { "aws" }\n' >> "$fixture/host/src/syntax.pest"
    assert_rejected "$inclusion pest grammar scans literals after block comments with source line numbers" \
        'host/src/syntax.pest:4: aws' 'Total: 1 provider name / AWS identifier violation(s).'
    printf '/* aws /* this opener does not nest */\nword = { "clean" }\n' > "$fixture/host/src/syntax.pest"
    assert_accepted "$inclusion pest block comments do not nest"
    printf 'word = { "/*aws*/" }\n' > "$fixture/host/src/syntax.pest"
    assert_rejected "$inclusion pest grammar keeps block comment markers inside strings" \
        'host/src/syntax.pest:1: aws' 'Total: 1 provider name / AWS identifier violation(s).'
    printf '/* aws\n' > "$fixture/host/src/syntax.pest"
    assert_rejected "$inclusion pest grammar rejects an unterminated block comment" 'unterminated block comment'
    rm "$fixture/host/src/syntax.pest"
    assert_rejected "a missing $inclusion pest grammar target" "$missing_message"
done

for extension in md mdx; do
    reset_fixture
    printf '#![doc = include_str!("notes.%s")]\nconst TEXT: &str = include_str!("notes.%s");\n' \
        "$extension" "$extension" > "$fixture/host/src/lib.rs"
    printf '# User documentation\naws\n' > "$fixture/host/src/notes.$extension"
    assert_accepted "embedded .$extension user documentation containing aws"
    rm "$fixture/host/src/notes.$extension"
    assert_rejected "a missing include_str! .$extension document" 'include_str! file not found:'
done

reset_fixture
printf '#![doc = include_str!("notes.txt")]\npub fn clean() {}\n' > "$fixture/host/src/lib.rs"
printf '// aws\n' > "$fixture/host/src/notes.txt"
assert_rejected 'include_str! of plain text in an inner documentation attribute' 'host/src/notes.txt:1: aws'

reset_fixture
printf 'const TEXT: &str = include_str!("../../carina-plugin-wit/wit/world.wit");\n' > "$fixture/host/src/lib.rs"
printf '// aws\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_rejected 'an embedded WIT file keeps comments when also scanned as WIT' 'carina-plugin-wit/wit/world.wit:3: aws'

reset_fixture
printf 'mod embedded;\nconst TEXT: &str = include_str!("embedded.rs");\n' > "$fixture/host/src/lib.rs"
printf '// AWS\n#[cfg(test)] const TEST: &str = "aws";\n' > "$fixture/host/src/embedded.rs"
assert_rejected 'an embedded Rust file keeps test data when also scanned as Rust' \
    'host/src/embedded.rs:1: AWS' 'host/src/embedded.rs:2: aws'

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
#[cfg(test)] const TEST: &str = include_str!("missing.txt");
#[cfg(test)] include!("missing.rs");
#[cfg(test)] #[grammar = "missing.pest"] struct Parser;
#[cfg(test)] const BYTES: &[u8] = include_bytes!(env!("OUT_DIR"));
#[cfg(test)] include!(concat!(env!("OUT_DIR"), "/generated.rs"));
#[cfg(test)] const TEXT: &str = include_str!(env!("GENERATED_TEXT"));
EOF
assert_accepted 'test-only includes and grammars are not followed or counted' "$fixture" 'Skipped 0 non-literal include_bytes! site(s).'

for macro in include include_str; do
    for expression in 'concat!(env!("OUT_DIR"), "/generated.rs")' 'env!("GENERATED_TEXT")' 'GENERATED_PATH'; do
        reset_fixture
        printf 'mod nested;\n' > "$fixture/host/src/lib.rs"
        printf '// Generated input\n\n%s!(%s);\n' "$macro" "$expression" > "$fixture/host/src/nested.rs"
        assert_rejected "non-literal $macro!($expression)" "cannot follow non-literal $macro! at host/src/nested.rs:3"
    done
done

reset_fixture
printf '#![doc = include_str!(env!("GENERATED_TEXT"))]\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a non-literal include_str! in a documentation attribute' \
    'cannot follow non-literal include_str! at host/src/lib.rs:1'

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
const FIRST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/generated.bin"));
const SECOND: &[u8] = include_bytes!(env!("GENERATED_BYTES"));
const BYTES: &[u8] = include_bytes!(GENERATED_PATH);
EOF
assert_accepted 'only non-literal include_bytes! sites are skipped and counted' "$fixture" 'Skipped 3 non-literal include_bytes! site(s).'

for kind in rust module include include_str grammar workspace-manifest member-manifest wit allowlist; do
    reset_fixture
    case "$kind" in
        rust) target=host/src/lib.rs ;;
        module)
            printf 'mod nested;\n' > "$fixture/host/src/lib.rs"
            target=host/src/nested.rs ;;
        include)
            printf 'include!("fragment.rs");\n' > "$fixture/host/src/lib.rs"
            target=host/src/fragment.rs ;;
        include_str)
            printf 'const TEXT: &str = include_str!("data.txt");\n' > "$fixture/host/src/lib.rs"
            target=host/src/data.txt ;;
        grammar)
            printf '#[grammar = "syntax.pest"]\nstruct Parser;\n' > "$fixture/host/src/lib.rs"
            target=host/src/syntax.pest ;;
        workspace-manifest) target=Cargo.toml ;;
        member-manifest) target=host/Cargo.toml ;;
        wit) target=carina-plugin-wit/wit/world.wit ;;
        allowlist) target=scripts/provider-boundary-allowlist.txt ;;
    esac
    printf '\377' >> "$fixture/$target"
    assert_rejected "non-UTF-8 $kind input names its path" "$target: 'utf-8' codec can't decode"
done

for target in Cargo.toml host/Cargo.toml; do
    reset_fixture
    rm "$fixture/$target"
    assert_rejected "a read error for $target names its path" "$target: [Errno"
done

for root in src/main.rs src/bin/tool.rs src/bin/tool/main.rs build.rs; do
    reset_fixture
    mkdir -p "$(dirname "$fixture/host/$root")"
    printf 'fn main() { let _ = "aws"; }\n' > "$fixture/host/$root"
    assert_rejected "the $root crate root" "host/$root:1: aws"
done

for kind in lib bin build; do
    reset_fixture
    case "$kind" in
        lib) printf '[lib]\npath = "custom/entry.rs"\n' >> "$fixture/host/Cargo.toml" ;;
        bin) printf '[[bin]]\nname = "tool"\npath = "custom/entry.rs"\n' >> "$fixture/host/Cargo.toml" ;;
        build) printf 'build = "custom/entry.rs"\n' >> "$fixture/host/Cargo.toml" ;;
    esac
    mkdir -p "$fixture/host/custom"
    printf 'mod leaf;\n' > "$fixture/host/custom/entry.rs"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/custom/leaf.rs"
    assert_rejected "a custom $kind crate root and its module" 'host/custom/leaf.rs:1: aws'
    rm "$fixture/host/custom/entry.rs"
    assert_rejected "a missing explicit $kind crate root" 'crate root not found: host/custom/entry.rs'
done

reset_fixture
printf 'build = false\n' >> "$fixture/host/Cargo.toml"
printf 'fn main() { let _ = "aws"; }\n' > "$fixture/host/build.rs"
assert_accepted 'package.build = false disables build.rs'
printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'disabling the build script still scans the library' 'host/src/lib.rs:1: aws'

reset_fixture
cat > "$fixture/host/src/lib.rs" <<'EOF'
// aws
/// AWS Region
//! Aws
/* aws /* AWS */ amazonaws */
pub fn draws_laws<'a>(value: &'a str) -> char { let _ = value; '}' }
const UNICODE: &str = "Regioné";
EOF
printf '# aws AWS Region\n' >> "$fixture/host/Cargo.toml"
printf '// aws AWS Region\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_accepted 'line, nested block and doc comments; draws/laws; chars versus lifetimes'
printf 'const URL: &str = "https://service.amazonaws.com";\n' >> "$fixture/host/src/lib.rs"
assert_rejected 'comment markers inside a string' 'host/src/lib.rs:7: amazonaws'

for token in LAWS DRAWS MAX_DRAWS OUTLAWS; do
    reset_fixture
    printf 'const %s: usize = 1;\n' "$token" > "$fixture/host/src/lib.rs"
    assert_accepted "the $token identifier containing AWS after a letter"
done

for token in Region AWS_REGION MY_AWS AWS_ACCESS_KEY_ID DefaultAWSConfig fromAWS ProviderAWS Aws AwsCredentials AwsccProvider awscc amazonaws; do
    reset_fixture
    printf 'struct %s;\n' "$token" > "$fixture/host/src/lib.rs"
    assert_rejected "the $token identifier" "host/src/lib.rs:1: $token"
done

reset_fixture
printf 'const LABEL: &str = "AWS account";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'AWS at the start of a string' 'host/src/lib.rs:1: AWS'

reset_fixture
cat >> "$fixture/host/Cargo.toml" <<'EOF'
[dev-dependencies]
aws-config = "1" # AWS
[dev-dependencies.aws-sdk-sts]
version = "1"
[target.'cfg(unix)'.dev-dependencies]
aws-sdk-iam = "1"
[target.'cfg(windows)'.dev-dependencies.aws-sdk-s3]
version = "1"
EOF
assert_accepted 'dev-dependencies, including target-specific and dependency subtables'
printf '[features]\nproduction = ["aws"]\n' >> "$fixture/host/Cargo.toml"
assert_rejected 'production sections after dev-dependencies' 'production = ["aws"]'

for manifest in Cargo.toml host/Cargo.toml; do
    reset_fixture
    printf '\n[dependencies]\naws-config = "1"\n' >> "$fixture/$manifest"
    assert_rejected "AWS dependencies in $manifest" "$manifest:" 'aws-config'
done

reset_fixture
cat >> "$fixture/host/Cargo.toml" <<'EOF'
description = """
[dev-dependencies]
aws
"""
EOF
assert_rejected 'TOML section-like text inside a multiline string' 'host/Cargo.toml:6: aws'

reset_fixture
cat >> "$fixture/host/Cargo.toml" <<'EOF'
[package.metadata]
matrix = [
    ["clean"],
    ["also-clean"],
]
EOF
assert_accepted 'nested TOML arrays with brackets at the beginning of lines'
printf 'names = [\n    ["aws"],\n]\n' >> "$fixture/host/Cargo.toml"
assert_rejected 'a provider name in a nested TOML array' '["aws"]'

for name in carina-provider-foo carina-provider-protocol carina-provider-resolver; do
    reset_fixture
    printf '[workspace]\nmembers = ["host", "plugins/*"]\n' > "$fixture/Cargo.toml"
    mkdir -p "$fixture/plugins/example/src"
    printf '[package]\nname = "%s"\nversion = "0.1.0"\n' "$name" > "$fixture/plugins/example/Cargo.toml"
    printf 'const PROVIDER: &str = "aws";\n' > "$fixture/plugins/example/src/lib.rs"
    if [[ "$name" == carina-provider-foo ]]; then
        printf '[dependencies]\naws-config = "1"\n' >> "$fixture/plugins/example/Cargo.toml"
        assert_accepted 'provider crates selected by package name in globbed workspace members'
    else
        assert_rejected "the $name host exception" 'plugins/example/src/lib.rs:1: aws'
    fi
done

for section in dependencies build-dependencies 'target.'\''cfg(unix)'\''.dependencies' 'target.'\''cfg(windows)'\''.build-dependencies'; do
    reset_fixture
    printf '\n[%s]\nlocal = { path = "../deps/one" }\n' "$section" >> "$fixture/host/Cargo.toml"
    make_crate deps/one
    printf 'const VALUE: &str = "aws";\n' > "$fixture/deps/one/src/lib.rs"
    assert_rejected "an auto-member through $section" 'deps/one/src/lib.rs:1: aws'
    printf 'pub fn clean() {}\n' > "$fixture/deps/one/src/lib.rs"
    printf 'description = "aws"\n' >> "$fixture/deps/one/Cargo.toml"
    assert_rejected "the auto-member manifest through $section" 'deps/one/Cargo.toml:4: aws'
done

reset_fixture
printf '\n[dependencies]\none = { path = "../deps/one" }\n' >> "$fixture/host/Cargo.toml"
make_crate deps/one
make_crate deps/two
printf '[build-dependencies]\ntwo = { path = "../two" }\n' >> "$fixture/deps/one/Cargo.toml"
printf '[target.'\''cfg(unix)'\''.dependencies]\none = { path = "../one" }\n' >> "$fixture/deps/two/Cargo.toml"
assert_accepted 'transitive path dependencies with a cycle'
printf 'const VALUE: &str = "aws";\n' > "$fixture/deps/two/src/lib.rs"
assert_rejected 'a transitive auto-member reached through a build dependency' 'deps/two/src/lib.rs:1: aws'

reset_fixture
printf '[workspace.dependencies]\nlocal = { path = "deps/one" }\n' >> "$fixture/Cargo.toml"
printf '\n[target.'\''cfg(unix)'\''.build-dependencies]\nlocal = { workspace = true }\n' >> "$fixture/host/Cargo.toml"
make_crate deps/one
printf 'const VALUE: &str = "aws";\n' > "$fixture/deps/one/src/lib.rs"
assert_rejected 'an inherited workspace path resolved relative to the repository' 'deps/one/src/lib.rs:1: aws'

for section in dev-dependencies 'target.'\''cfg(unix)'\''.dev-dependencies'; do
    reset_fixture
    printf '\n[%s]\nlocal = { path = "../deps/one" }\n' "$section" >> "$fixture/host/Cargo.toml"
    make_crate deps/one
    printf 'description = "aws"\n' >> "$fixture/deps/one/Cargo.toml"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/deps/one/src/lib.rs"
    assert_accepted "a path used only by $section"
done

for target in ../vendor/local ../../external; do
    reset_fixture
    printf '\n[dependencies]\nlocal = { path = "%s" }\n' "$target" >> "$fixture/host/Cargo.toml"
    mkdir -p "$fixture/host/$target/src"
    printf 'not valid TOML\n' > "$fixture/host/$target/Cargo.toml"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/$target/src/lib.rs"
    assert_accepted "a path dependency outside the scan boundary ($target)"
done

for name in carina-provider-foo carina-provider-protocol carina-provider-resolver; do
    reset_fixture
    printf '\n[dependencies]\nlocal = { path = "../deps/one" }\n' >> "$fixture/host/Cargo.toml"
    make_crate deps/one "$name"
    printf 'const VALUE: &str = "aws";\n' > "$fixture/deps/one/src/lib.rs"
    if [[ "$name" == carina-provider-foo ]]; then
        assert_accepted 'a provider auto-member is excluded by package name'
        make_crate deps/two
        printf '[dependencies]\ntwo = { path = "../two" }\n' >> "$fixture/deps/one/Cargo.toml"
        printf 'const VALUE: &str = "aws";\n' > "$fixture/deps/two/src/lib.rs"
        assert_rejected 'a host auto-member reached through an excluded provider' 'deps/two/src/lib.rs:1: aws'
    else
        assert_rejected "the auto-member $name host exception" 'deps/one/src/lib.rs:1: aws'
    fi
done

reset_fixture
cat >> "$fixture/carina-plugin-wit/wit/world.wit" <<'EOF'
/* aws
   /* Aws Region */
   AWS
*/ interface clean {} /* amazonaws */
EOF
assert_accepted 'WIT ignores nested multiline and inline block comments'
printf 'interface aws-credentials {}\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_rejected 'WIT scans identifiers after block comments with source line numbers' \
    'carina-plugin-wit/wit/world.wit:7: aws-credentials' 'Total: 1 provider name / AWS identifier violation(s).'
reset_fixture
printf '@unstable(feature = "/*aws*/")\ninterface clean {}\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_rejected 'WIT keeps block comment markers inside strings' \
    'carina-plugin-wit/wit/world.wit:3: aws' 'Total: 1 provider name / AWS identifier violation(s).'
reset_fixture
printf '/* aws\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_rejected 'WIT rejects an unterminated block comment' 'unterminated block comment'

reset_fixture
printf 'interface aws-credentials {}\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_rejected 'a WIT provider identifier' 'carina-plugin-wit/wit/world.wit:3: aws-credentials'
rm -rf "$fixture/carina-plugin-wit/wit"
assert_rejected 'a missing WIT directory' 'the submodule must be checked out'
mkdir -p "$fixture/carina-plugin-wit/wit"
assert_rejected 'a WIT directory without .wit files' 'the submodule must be checked out'

reset_fixture
printf 'host/src/lib.rs | aws=1 | carina#4775 | Removed code\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'a no-longer-matching allowlist entry' 'stale allowlist entry' 'remove it'
printf 'host/src/missing.rs | aws=1 | carina#4775 | Removed file\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'an allowlist entry for a missing file' 'stale allowlist entry' 'remove it'

reset_fixture
printf 'const VALUE: &str = "aws awscc";\n' > "$fixture/host/src/lib.rs"
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
host/src/lib.rs | awscc=1 | carina#4775 | Credential wiring
host/src/lib.rs | aws=1 | carina#4775 | Credential wiring
EOF
assert_rejected 'unsorted allowlist entries' 'allowlist entries must be in sorted byte order'
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
host/src/lib.rs | aws=1,awscc=1 | carina#4775 | Credential wiring
host/src/lib.rs | aws=1,awscc=1 | carina#4775 | Credential wiring
EOF
assert_rejected 'duplicate allowlist entries' 'duplicate allowlist entry'

cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
host/src/lib.rs | aws=1,awscc=1 | carina#4775 | Credential wiring
host/src/lib.rs | awscc=1 | carina#4762 | Account guard
EOF
assert_rejected 'the same token assigned to multiple entries in a path' "duplicate allowlist token 'awscc' for host/src/lib.rs"
printf 'host/src/lib.rs | aws=1,aws=1 | carina#4775 | Credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'the same token repeated within one entry' "duplicate allowlist token 'aws' for host/src/lib.rs"

for invalid in fields empty-token padded-token missing-count empty-count padded-count negative fraction count-text owner arbitrary-issue parent-issue landed-issue landed-credentials-issue other-wit-issue reason permanent; do
    reset_fixture
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/lib.rs"
    case "$invalid" in
        fields) entry='host/src/lib.rs | aws=1 | 1 | carina#4775 | Credential wiring'; message='expected exactly 4 fields' ;;
        empty-token) entry='host/src/lib.rs | aws=1, | carina#4775 | Credential wiring'; message='non-empty literal tokens' ;;
        padded-token) entry='host/src/lib.rs | aws=1, awscc=1 | carina#4775 | Credential wiring'; message='without surrounding whitespace' ;;
        missing-count) entry='host/src/lib.rs | aws | carina#4775 | Credential wiring'; message='tokens must use token=count' ;;
        empty-count) entry='host/src/lib.rs | aws= | carina#4775 | Credential wiring'; message='must be a positive integer' ;;
        padded-count) entry='host/src/lib.rs | aws= 1 | carina#4775 | Credential wiring'; message='must be a positive integer' ;;
        negative) entry='host/src/lib.rs | aws=-1 | carina#4775 | Credential wiring'; message='must be a positive integer' ;;
        fraction) entry='host/src/lib.rs | aws=1.0 | carina#4775 | Credential wiring'; message='must be a positive integer' ;;
        count-text) entry='host/src/lib.rs | aws=one | carina#4775 | Credential wiring'; message='must be a positive integer' ;;
        owner) entry='host/src/lib.rs | aws=1 | untracked | Credential wiring'; message='invalid owner' ;;
        arbitrary-issue) entry='host/src/lib.rs | aws=1 | carina#9999 | Credential wiring'; message='invalid owner' ;;
        parent-issue) entry='host/src/lib.rs | aws=1 | carina#4768 | Tracked removal'; message="invalid owner 'carina#4768'" ;;
        landed-issue) entry='host/src/lib.rs | aws=1 | carina#4760 | Tracked removal'; message="invalid owner 'carina#4760'" ;;
        landed-credentials-issue) entry='host/src/lib.rs | aws=1 | carina#4766 | Tracked removal'; message="invalid owner 'carina#4766'" ;;
        other-wit-issue) entry='host/src/lib.rs | aws=1 | carina-plugin-wit#48 | Credential wiring'; message='invalid owner' ;;
        reason) entry='host/src/lib.rs | aws=1 | carina#4775 | '; message='reason must be non-empty' ;;
        permanent) entry='host/src/lib.rs | aws=1 | permanent | S3 state backend'; message='permanent is allowed only for the S3 state backend paths' ;;
    esac
    printf '%s\n' "$entry" > "$fixture/scripts/provider-boundary-allowlist.txt"
    assert_rejected "invalid allowlist $invalid" "$message"
done

for owner in carina#4759 carina#4762 carina#4764 carina#4765 carina#4775; do
    reset_fixture
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/lib.rs"
    printf 'host/src/lib.rs | aws=1 | %s | Tracked removal\n' "$owner" > "$fixture/scripts/provider-boundary-allowlist.txt"
    assert_accepted "the tracked owner $owner"
done

reset_fixture
printf '[workspace]\nmembers = ["host", "carina-state"]\n' > "$fixture/Cargo.toml"
mkdir -p "$fixture/carina-state/src/backends"
printf '[package]\nname = "carina-state"\nversion = "0.1.0"\n[dependencies]\naws-config = "1"\n' > "$fixture/carina-state/Cargo.toml"
printf 'mod backends;\n' > "$fixture/carina-state/src/lib.rs"
printf 'mod s3;\n' > "$fixture/carina-state/src/backends/mod.rs"
printf 'const PROVIDER: &str = "aws";\n' > "$fixture/carina-state/src/backends/s3.rs"
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
carina-state/Cargo.toml | aws-config=1 | permanent | S3 state backend
carina-state/src/backends/s3.rs | aws=1 | permanent | S3 state backend
EOF
assert_accepted 'the isolated permanent S3 state backend exception'
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
carina-state/Cargo.toml | aws-config=1 | permanent | Dependency
carina-state/src/backends/s3.rs | aws=1 | permanent | S3 state backend
EOF
assert_rejected 'a permanent entry without the required reason' 'permanent reason must mention the S3 state backend'

reset_fixture
printf '[workspace]\nmembers = ["host", "provider"]\n' > "$fixture/Cargo.toml"
mkdir -p "$fixture/provider/src"
printf '[package]\nname = "carina-provider-foo"\nversion = "0.1.0"\n[dependencies]\ncarina-core = { version = "1", features = ["provider-host"] }\n' > "$fixture/provider/Cargo.toml"
touch "$fixture/provider/src/lib.rs"
assert_rejected 'the unchanged diagnostic host feature check' 'VIOLATION (provider diagnostic authority)' 'provider enables host features'

assert_accepted 'the real repository' "$repo_root"

if [[ "$failures" -gt 0 ]]; then
    printf 'FAIL: provider boundary guard failed %s fixture(s).\n' "$failures" >&2
    exit 1
fi
printf 'OK: provider boundary guard accepted all %s valid fixtures and rejected all %s regressions.\n' "$valid_fixtures" "$regressions"
