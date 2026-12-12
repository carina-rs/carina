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
diagnostic='Provider wasm is hashed once in ProviderArtifactBytes; take ArtifactSha256 (carina#4719).'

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

accept() {
    local output
    if ! output=$(bash "$checker" "$fixtures" 2>&1); then
        printf 'checker rejected valid artifact hashing:\n%s\n' "$output" >&2
        exit 1
    fi
    if [[ "$output" != 'OK: provider artifact hashing is confined to ProviderArtifactBytes (carina#4719).' ]]; then
        printf 'checker did not report success:\n%s\n' "$output" >&2
        exit 1
    fi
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
}

artifact_hash='fn hash_artifact(bytes: &[u8]) { Sha256::digest(bytes); }'
cache_key='fn derive_cache_key() { let mut hasher = Sha256::default(); }'
write_resolver "$artifact_hash" "$cache_key"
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
    'use sha2::Sha512;' \
    'use sha2::Digest;' \
    'use sha2::Digest as _;' \
    'use sha2::{Digest, Sha256};' \
    $'use sha2::{\n    Sha256,\n    Digest,\n};' \
    $'Sha256\n    :: new();' \
    '#[cfg(test)] mod tests { Sha256::digest(bytes); }'
do
    printf '%s\n' "$forbidden" >"$host"
    reject "$forbidden" 'carina-plugin-host/src/nested/hash.rs:'
done
printf 'use sha2::Sha256;\ntype ValidationFingerprintHasher = Hmac<Sha256>;\n' >"$host"

for extra_hash in 'Sha256::digest(bytes);' 'Sha256::new();'; do
    write_resolver "$artifact_hash" "$cache_key" "fn extra() { $extra_hash }"
    reject "extra resolver $extra_hash" 'found 2'
done
# Count occurrences rather than lines, and reject removal of the sole hash too.
write_resolver 'fn hashes(bytes: &[u8]) { Sha256::digest(bytes); Sha256::new(); }'
reject 'two resolver hashes on one line' 'found 2'
write_resolver "$cache_key"
reject 'missing resolver artifact hash' 'found 0'

write_resolver "$artifact_hash" "$cache_key"
accept
echo 'OK: artifact hash-once checker fixtures passed.'
