#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# An optional checker path supports mutation checks against temporary copies.
checker=${1:-$repo_root/scripts/check-artifact-hash-once.sh}
fixtures=$(mktemp -d "${TMPDIR:-/tmp}/carina-artifact-hash-once.XXXXXX")
host="$fixtures/carina-plugin-host/src/nested/hash.rs"
resolver="$fixtures/carina-provider-resolver/src/verified_artifact.rs"
provider_resolver="$fixtures/carina-provider-resolver/src/provider_resolver.rs"
trap 'rm -f "$host" "$resolver" "$provider_resolver"
    rmdir "$fixtures/carina-plugin-host/src/nested" "$fixtures/carina-plugin-host/src" \
        "$fixtures/carina-plugin-host" "$fixtures/carina-provider-resolver/src" \
        "$fixtures/carina-provider-resolver" "$fixtures"' EXIT
mkdir -p "$fixtures/carina-plugin-host/src/nested" "$fixtures/carina-provider-resolver/src"
diagnostic='Provider wasm is hashed once in the resolver; reuse ArtifactSha256 (carina#4719).'
accepted=0
rejected=0
failed=0

write_resolver() {
    cat >"$resolver" <<'RS'
#[cfg(any(test, feature = "test-utils"))]
mod artifact_hash_test_support {}
RS
    printf '%s\n' "$@" >>"$resolver"
    cat >>"$resolver" <<'RS'
#[cfg(test)]
mod tests {
    fn expected() { Sha256::digest(b"test"); Sha256::new(); }
}
RS
}

write_provider_resolver() {
    cat >"$provider_resolver" <<'RS'
#[cfg(test)]
fn test_support() {}
RS
    printf '%s\n' "$@" >>"$provider_resolver"
    cat >>"$provider_resolver" <<'RS'
#[cfg(test)]
mod tests {
    fn expected() { Sha256::digest(b"test"); <Sha256 as Digest>::digest(b"test"); }
}
RS
}

accept() {
    local output
    if ! output=$(bash "$checker" "${1:-$fixtures}" 2>&1); then
        printf 'checker rejected %s:\n%s\n' "${2:-valid artifact hashing}" "$output" >&2
        failed=$((failed + 1))
        return
    fi
    if [[ "$output" != 'OK: provider artifact hashing is confined to the resolver (carina#4719).' ]]; then
        printf 'checker did not report success:\n%s\n' "$output" >&2
        failed=$((failed + 1))
        return
    fi
    accepted=$((accepted + 1))
}

reject() {
    local output
    if output=$(bash "$checker" "$fixtures" 2>&1); then
        printf 'checker unexpectedly accepted %s\n' "$1" >&2
        failed=$((failed + 1))
        return
    fi
    if [[ "$output" != *"$diagnostic"* || "$output" != *"$2"* ]]; then
        printf 'checker did not explain %s:\n%s\n' "$1" "$output" >&2
        failed=$((failed + 1))
        return
    fi
    rejected=$((rejected + 1))
}

artifact_hash='fn hash_artifact(bytes: &[u8]) { Sha256::digest(bytes); }'
cache_file_name='fn compiled_cache_file_name() { let mut hasher = Sha256::default(); }'
reader_hash='fn sha256_reader_digest(mut reader: impl Read) {
    let mut hasher = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 { break; }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher)
}'
write_resolver "$artifact_hash" "$cache_file_name"
write_provider_resolver "$reader_hash"
cat >"$host" <<'RS'
use sha2::Sha256;
type ValidationFingerprintHasher = Hmac<Sha256>;
fn compile(load: VerifiedLoad) { wasmtime(load.bytes().as_bytes()); }
RS
accept

# Every prohibited form must fail on its own, including grouped/multiline imports
# and calls in nested source files or test-only host modules.
for forbidden in \
    'Sha256::digest(load.bytes().as_bytes());' \
    'Sha256::new();' \
    'Sha256::default();' \
    'Digest::digest(load.bytes().as_bytes());' \
    '<Sha256 as Digest>::digest(b);' \
    '<Sha256 as sha2::digest::Digest>::digest(b);' \
    'use sha2::Sha512;' \
    'use sha2::Digest;' \
    'use sha2::Digest as _;' \
    'use sha2::digest::Digest;' \
    'use sha2::digest::Digest as _;' \
    'use sha2::digest::core_api::Digest;' \
    'use sha2::digest::{Digest as _};' \
    'use sha2::{digest::{Digest}, Sha256};' \
    'use ::sha2::digest::Digest;' \
    'use {sha2::digest::Digest};' \
    'use sha2::{Digest, Sha256};' \
    $'use sha2::{\n    Sha256,\n    Digest,\n};' \
    $'Sha256\n    :: new();' \
    '#[cfg(test)] mod tests { Sha256::digest(bytes); }'
do
    printf '%s\n' "$forbidden" >"$host"
    reject "$forbidden" 'carina-plugin-host/src/nested/hash.rs:'
done
printf 'use sha2::Sha256;\ntype ValidationFingerprintHasher = Hmac<Sha256>;\n' >"$host"

# Generic HMAC constructors must not be mistaken for Sha256 constructors.
cat >"$host" <<'RS'
use sha2::Sha256;
type ValidationFingerprintHasher = Hmac<Sha256>;
fn authenticate(key: &[u8]) {
    Hmac::<Sha256>::new(key);
    <Hmac<Sha256>>::new(key);
    hmac::Hmac::<sha2::Sha256>::new(key);
    Hmac :: <
        Sha256
    > :: default();
}
RS
accept "$fixtures" 'Hmac<Sha256> and Hmac::<Sha256> constructors'
printf 'Hmac::<Sha256>::new(key); Sha256::new();\n' >"$host"
reject 'SHA constructor following an HMAC constructor' 'carina-plugin-host/src/nested/hash.rs:1:'
printf 'use sha2::Sha256;\ntype ValidationFingerprintHasher = Hmac<Sha256>;\n' >"$host"

# Aliases can hide SHA calls from every file's identifier checks. Cover leaf,
# crate, module, grouped, and nested imports, including anonymous trait aliases.
for aliased_import in \
    'use sha2::Sha256 as Hasher; fn extra(b: &str) { Hasher::digest(b.as_bytes()); }' \
    'use sha2::{Sha256 as Hasher}; fn extra(b: &str) { Hasher::digest(b.as_bytes()); }' \
    'use crate::Sha256 as Hasher;' \
    'use sha2::Digest as Hash; fn extra(b: &str) { Hash::digest(b.as_bytes()); }' \
    'use sha2::Digest as _;' \
    'use sha2 as hashes;' \
    'use sha2::digest as hash_api;' \
    $'use sha2::{\n    digest::{self as hash_api},\n    Sha256,\n};' \
    'use {other::Item, sha2::{self as hashes}};'
do
    printf '%s\n' "$aliased_import" >"$host"
    reject "host alias: $aliased_import" 'forbidden SHA import alias'
    printf 'use sha2::Sha256;\ntype ValidationFingerprintHasher = Hmac<Sha256>;\n' >"$host"

    write_resolver "$artifact_hash" "$cache_file_name" "$aliased_import"
    reject "verified artifact alias: $aliased_import" 'forbidden SHA import alias'
    write_resolver "$artifact_hash" "$cache_file_name"

    write_provider_resolver "$reader_hash" "$aliased_import"
    reject "provider resolver alias: $aliased_import" 'forbidden SHA import alias'
    write_provider_resolver "$reader_hash"
done

# An unrelated alias in the same use tree is allowed, even after nested SHA
# imports: closing braces and commas must restore the parent import path.
unrelated_alias='use {sha2::{Sha256}, other::{Item as Renamed, Digest}, hmac::Mac as KeyedMac};'
# Digest imports remain forbidden in the host, so use its harmless counterpart.
printf '%s\n' 'use {sha2::{Sha256}, other::Item as Renamed, hmac::Mac as KeyedMac};' >"$host"
write_resolver "$artifact_hash" "$cache_file_name" "$unrelated_alias"
write_provider_resolver "$reader_hash" "$unrelated_alias"
accept "$fixtures" 'unrelated aliases alongside SHA imports'
printf 'use sha2::Sha256;\ntype ValidationFingerprintHasher = Hmac<Sha256>;\n' >"$host"
write_resolver "$artifact_hash" "$cache_file_name"
write_provider_resolver "$reader_hash"

# No SHA identifiers outside the two hashing bodies, even with default(),
# qualified trait calls, type annotations, or multiline paths.
for extra_hash in \
    'Sha256::digest(bytes);' \
    'Sha256::new();' \
    'Sha256::default();' \
    'Digest::digest(bytes);' \
    '<Sha256 as sha2::digest::Digest>::digest(bytes);' \
    'let hash: sha2::Sha256 = Default::default();' \
    $'sha2::Sha256\n    :: default();'
do
    write_resolver "$artifact_hash" "$cache_file_name" "fn extra() { $extra_hash }"
    reject "extra artifact hash $extra_hash" 'is only allowed in use statements or the bodies'
done
# Each allowed function must exist, and two calls on one line still fail.
write_resolver 'fn hashes(bytes: &[u8]) { Sha256::digest(bytes); Sha256::new(); }'
reject 'two resolver hashes on one line' 'is only allowed in use statements or the bodies'
write_resolver "$cache_file_name"
reject 'missing resolver artifact hash' 'expected exactly one production fn hash_artifact, found 0'
write_resolver "$artifact_hash"
reject 'missing resolver cache filename' 'expected exactly one production fn compiled_cache_file_name, found 0'

# Comments and literals must neither trigger SHA matches nor alter body spans.
write_resolver \
    '/// Sha256::digest is reserved for artifact hashing.' \
    '/* outer { /* nested } Sha256::default() */ Digest::digest */' \
    'const EXAMPLE: &str = r##"fn hash_artifact() { Sha256::default(); }"##;' \
    "$artifact_hash" "$cache_file_name"
accept
write_resolver \
    'use sha2::{Digest, Sha256};' \
    'fn hash_artifact(bytes: &[u8]) {
        let example = "} Sha256::digest {";
        if !bytes.is_empty() { Sha256::digest(bytes); }
    }' \
    "$cache_file_name"
accept
write_resolver \
    'fn hash_artifact(bytes: &[u8]) { let brace = b'\''}'\''; Sha256::digest(bytes); }' \
    "$cache_file_name" 'fn extra() { Sha256::default(); }'
reject 'hash after nested body and brace literal' 'is only allowed in use statements or the bodies'

write_resolver "$artifact_hash" "$cache_file_name"
for forbidden in \
    'Sha256::digest(x.as_bytes());' \
    'sha2::Sha256::digest(x.as_bytes());' \
    'Digest::digest(b);' \
    '<Sha256 as Digest>::digest(b);' \
    '<Sha256 as sha2::digest::Digest>::digest(b);' \
    '<sha2::Sha256 as sha2::Digest>::digest(b);' \
    $'<Sha256 as sha2::digest::Digest>\n    :: digest(b);'
do
    write_provider_resolver "$reader_hash" "fn local_provider_trust() { $forbidden }"
    reject "provider resolver $forbidden" 'provider_resolver.rs:'
done

# Reader streaming remains allowed, including its name, and test-only digests
# must not make the production scan fail.
write_provider_resolver "$reader_hash"
accept

# An inner tests module must not hide the production code that follows it.
# Check the original line number as well as rejection.
inner_tests='mod inner {
    #[cfg(test)] mod tests { }
}'
write_provider_resolver "$inner_tests" \
    'fn after_tests(b: &str) { Sha256::digest(b.as_bytes()); }'
reject 'production digest after inner tests in provider resolver' 'provider_resolver.rs:6:'
write_provider_resolver "$reader_hash"
write_resolver "$artifact_hash" "$cache_file_name" "$inner_tests" \
    'fn after_tests(b: &str) { Sha256::digest(b.as_bytes()); }'
reject 'production digest after inner tests in verified artifact' 'verified_artifact.rs:8:'

# Every cfg(test) module body is ignored, regardless of name, indentation, or
# nesting. Comments and literals containing braces cannot end a module early.
nested_test_modules='mod inner {
    #[cfg(test)]
    mod fixtures {
        fn sample() {
            let example = r##"} #[cfg(test)] mod fake {"##;
            let brace = '\''}'\'';
            /* } outer /* { nested */ } */
            Sha256::digest(b"test");
        }
        #[cfg(test)]
        mod deeper {
            fn sample() { Sha256::digest(b"nested"); }
        }
    }
    #[cfg(test)]
    #[allow(dead_code)]
    pub(super) mod more_fixtures {
        use sha2::Sha256 as Hasher;
        fn sample() { Hasher::digest(b"test"); }
    }
}
#[cfg(test)]
mod other_vectors { fn sample() { Sha256::digest(b"test"); } }'
write_resolver "$nested_test_modules" "$artifact_hash" "$cache_file_name"
write_provider_resolver "$nested_test_modules" "$reader_hash"
accept "$fixtures" 'nested cfg(test) modules and production functions after them'

write_resolver "$nested_test_modules" "$artifact_hash" "$cache_file_name" \
    'fn after_tests(b: &str) { Sha256::digest(b.as_bytes()); }'
reject 'production digest after several named test modules' 'is only allowed in use statements or the bodies'
write_resolver "$artifact_hash" "$cache_file_name"
write_provider_resolver "$nested_test_modules" "$reader_hash" \
    'fn after_tests(b: &str) { Sha256::digest(b.as_bytes()); }'
reject 'provider digest after several named test modules' 'forbidden one-shot digest'

accept "$repo_root"
if [ "$failed" -ne 0 ]; then
    printf 'FAIL: artifact hash-once checker fixtures (%s failed, %s rejected, %s accepted).\n' \
        "$failed" "$rejected" "$accepted" >&2
    exit 1
fi
printf 'OK: artifact hash-once checker fixtures passed (%s rejected, %s accepted, including the real tree).\n' \
    "$rejected" "$accepted"
