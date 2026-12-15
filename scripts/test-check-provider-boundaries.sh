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
    local output
    valid_fixtures=$((valid_fixtures + 1))
    if ! output=$(bash "$checker" "${2:-$fixture}" 2>&1); then
        printf 'FAIL: rejected %s:\n%s\n' "$1" "$output" >&2
        failures=$((failures + 1))
    else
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

reset_fixture
assert_accepted 'a clean tree'

printf 'const PROVIDER: &str = "aws";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'a new production literal' \
    'VIOLATION (provider name / AWS identifier): host/src/lib.rs:1: aws' \
    'const PROVIDER: &str = "aws";'

printf 'host/src/lib.rs | aws | carina#4766 | Move credential wiring\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_accepted 'an allowlisted occurrence'

printf 'const PROVIDER: &str = "awscc";\n' > "$fixture/host/src/lib.rs"
assert_rejected 'fullmatch rather than a token prefix' 'host/src/lib.rs:1: awscc' 'stale allowlist entry' 'remove it'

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

for root in src/main.rs src/bin/tool.rs build.rs; do
    reset_fixture
    mkdir -p "$(dirname "$fixture/host/$root")"
    printf 'fn main() { let _ = "aws"; }\n' > "$fixture/host/$root"
    assert_rejected "the $root crate root" "host/$root:1: aws"
done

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
assert_rejected 'comment markers inside a string' 'service.amazonaws.com'

for token in Region AWS_ACCESS_KEY_ID Aws AwsCredentials awscc amazonaws; do
    reset_fixture
    printf 'struct %s;\n' "$token" > "$fixture/host/src/lib.rs"
    assert_rejected "the $token identifier" "host/src/lib.rs:1: $token"
done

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

reset_fixture
printf 'interface aws-credentials {}\n' >> "$fixture/carina-plugin-wit/wit/world.wit"
assert_rejected 'a WIT provider identifier' 'carina-plugin-wit/wit/world.wit:3: aws-credentials'
rm -rf "$fixture/carina-plugin-wit/wit"
assert_rejected 'a missing WIT directory' 'the submodule must be checked out'
mkdir -p "$fixture/carina-plugin-wit/wit"
assert_rejected 'a WIT directory without .wit files' 'the submodule must be checked out'

reset_fixture
printf 'host/src/lib.rs | aws | carina#4766 | Removed code\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'a no-longer-matching allowlist entry' 'stale allowlist entry' 'remove it'
printf 'host/src/missing.rs | aws | carina#4766 | Removed file\n' > "$fixture/scripts/provider-boundary-allowlist.txt"
assert_rejected 'an allowlist entry for a missing file' 'stale allowlist entry' 'remove it'

reset_fixture
printf 'const VALUE: &str = "aws awscc";\n' > "$fixture/host/src/lib.rs"
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
host/src/lib.rs | awscc | carina#4766 | Credential wiring
host/src/lib.rs | aws | carina#4766 | Credential wiring
EOF
assert_rejected 'unsorted allowlist entries' 'allowlist entries must be in sorted byte order'
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
host/src/lib.rs | aws|awscc | carina#4766 | Credential wiring
host/src/lib.rs | aws|awscc | carina#4766 | Credential wiring
EOF
assert_rejected 'duplicate allowlist entries' 'duplicate allowlist entry'

for invalid in fields regex owner reason permanent; do
    reset_fixture
    printf 'const VALUE: &str = "aws";\n' > "$fixture/host/src/lib.rs"
    case "$invalid" in
        fields) entry='host/src/lib.rs | aws | carina#4766'; message='expected exactly 4 fields' ;;
        regex) entry='host/src/lib.rs | [ | carina#4766 | Credential wiring'; message='invalid token-regex' ;;
        owner) entry='host/src/lib.rs | aws | untracked | Credential wiring'; message='invalid owner' ;;
        reason) entry='host/src/lib.rs | aws | carina#4766 | '; message='reason must be non-empty' ;;
        permanent) entry='host/src/lib.rs | aws | permanent | S3 state backend'; message='permanent is allowed only for the S3 state backend paths' ;;
    esac
    printf '%s\n' "$entry" > "$fixture/scripts/provider-boundary-allowlist.txt"
    assert_rejected "invalid allowlist $invalid" "$message"
done

reset_fixture
printf '[workspace]\nmembers = ["host", "carina-state"]\n' > "$fixture/Cargo.toml"
mkdir -p "$fixture/carina-state/src/backends"
printf '[package]\nname = "carina-state"\nversion = "0.1.0"\n[dependencies]\naws-config = "1"\n' > "$fixture/carina-state/Cargo.toml"
printf 'mod backends;\n' > "$fixture/carina-state/src/lib.rs"
printf 'mod s3;\n' > "$fixture/carina-state/src/backends/mod.rs"
printf 'const PROVIDER: &str = "aws";\n' > "$fixture/carina-state/src/backends/s3.rs"
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
carina-state/Cargo.toml | aws-config | permanent | S3 state backend
carina-state/src/backends/s3.rs | aws | permanent | S3 state backend
EOF
assert_accepted 'the isolated permanent S3 state backend exception'
cat > "$fixture/scripts/provider-boundary-allowlist.txt" <<'EOF'
carina-state/Cargo.toml | aws-config | permanent | Dependency
carina-state/src/backends/s3.rs | aws | permanent | S3 state backend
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
