#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# An optional checker path supports mutation checks against temporary copies.
checker=${1:-$repo_root/scripts/check-artifact-hash-once.sh}
fixtures=$(mktemp -d "${TMPDIR:-/tmp}/carina-artifact-hash-once.XXXXXX")
trap 'find "$fixtures" -depth -delete' EXIT
mkdir -p "$fixtures/carina-plugin-host/src/nested" "$fixtures/carina-provider-resolver/src"
host="$fixtures/carina-plugin-host/src/nested/hash.rs"
resolver="$fixtures/carina-provider-resolver/src/verified_artifact.rs"
provider_resolver="$fixtures/carina-provider-resolver/src/provider_resolver.rs"
diagnostic='Provider wasm is hashed once in the resolver; reuse ArtifactSha256 (carina#4719).'
accepted=0
rejected=0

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
        printf 'checker rejected valid artifact hashing:\n%s\n' "$output" >&2
        exit 1
    fi
    if [[ "$output" != 'OK: provider artifact hashing is confined to the resolver (carina#4719).' ]]; then
        printf 'checker did not report success:\n%s\n' "$output" >&2
        exit 1
    fi
    accepted=$((accepted + 1))
}

reject() {
    local output
    if output=$(bash "$checker" "$fixtures" 2>&1); then
        printf 'checker unexpectedly accepted %s\n' "$1" >&2
        exit 1
    fi
    if [[ "$output" != *"$diagnostic"* || "$output" != *"$2"* ]]; then
        printf 'checker did not explain %s:\n%s\n' "$1" "$output" >&2
        exit 1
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
accept "$repo_root"
printf 'OK: artifact hash-once checker fixtures passed (%s rejected, %s accepted, including the real tree).\n' \
    "$rejected" "$accepted"
