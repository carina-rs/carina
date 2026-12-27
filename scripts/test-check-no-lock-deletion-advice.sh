#!/usr/bin/env bash
# Self-test the lock advice guard in an isolated tracked-file fixture.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
checker="$script_dir/check-no-lock-deletion-advice.py"
fixture_dir="$(mktemp -d "${TMPDIR:-/tmp}/carina-lock-advice.XXXXXX")"
trap 'rm -rf "$fixture_dir"' EXIT
git -C "$fixture_dir" init -q
mkdir -p "$fixture_dir/scripts" "$fixture_dir/carina-example/src"
allowlist="$fixture_dir/scripts/lock-deletion-advice-allowlist.txt"
touch "$allowlist"

checks=0
failures=0
assert_result() {
  local expected="$1" message="$2" output status=0
  checks=$((checks + 1))
  output="$(python3 "$checker" --root "$fixture_dir" 2>&1)" || status=$?
  if [[ "$status" -ne "$expected" || "$output" != *"$message"* ]]; then
    printf 'FAIL: expected status %s and %s; got status %s:\n%s\n' \
      "$expected" "$message" "$status" "$output" >&2
    failures=$((failures + 1))
  fi
}
track() { git -C "$fixture_dir" add -- "$@"; }

cat > "$fixture_dir/guide.md" <<'EOF'
Keep the verification records.

Remove the provider's entry from
`carina-providers.lock` and retry.
EOF
track guide.md
assert_result 1 'guide.md:3: new hit:'
printf '%s\t1\t%s\n' guide.md \
  "Remove the provider's entry from \`carina-providers.lock\` and retry." > "$allowlist"
assert_result 0 'OK:'
cat >> "$fixture_dir/guide.md" <<'EOF'

Remove the provider's entry from `carina-providers.lock` and retry.
EOF
assert_result 1 'changed count: expected 1, found 2'

cat > "$fixture_dir/guide.md" <<'EOF'
If a freshly downloaded artifact does not match the pin, the origin changed the
artifact after it was pinned; confirm the change is legitimate before removing
that provider's entry from the lock file and running `carina init` again.
EOF
assert_result 1 'guide.md:1: new hit:'
printf 'Retain the records.\n' > "$fixture_dir/guide.md"
assert_result 1 'stale entry:'
printf 'guide.md\t1\tDelete the lock file.\nguide.md\t1\tDelete the lock file.\n' > "$allowlist"
assert_result 1 'duplicate allowlist entry'
printf 'guide.md\t0\tDelete the lock file.\n' > "$allowlist"
assert_result 1 'invalid allowlist entry'
: > "$allowlist"

for advice in \
  'In `carina-providers.lock`, delete the `aws` entry.' \
  "Remove the provider's entry and run \`carina init\` again." \
  'Delete the lockfile' \
  'The lock file can be safely deleted.' \
  'The lock file is stale. Delete it.' \
  'Move the lock file aside.' \
  'rm carina-providers.lock' \
  '```sh\nrm -f carina-providers.lock\n```' \
  '> Delete the lock\n> file' \
  "remove the '{}' entry from {}" \
  'Recreate the lockfile.' \
  'Regenerate the lock file.' \
  'Clear the lock entries.' \
  'Rename the provider lock.' \
  'The lock entry needs to be removed from carina-providers.lock.' \
  'The lock file should never be regenerated.' \
  'Delete the lock file.' \
  'Delete the lock and run `carina init` again.' \
  'Delete the lock and run `{init}` again.' \
  'Delete the lock for the aws provider.' \
  'Remove the pinned aws provider block from the lock file.' \
  'Delete the aws section from the lock file.' \
  'Deleting lock entries loses records.' \
  'Remove the lock entry.' \
  'Removing an entry from the provider lock loses records.' \
  'Discard carina-providers.lock.' \
  'Erase the lock file.' \
  'Unlink carina-providers.lock.' \
  'Drop the lock entries.' \
  'Move aside the lock file.' \
  'Do not delete the old entries, or the lock file, to tidy up.' \
  'The lock file must not be deleted.' \
  'If the lock file is obsolete, delete it.' \
  'If carina-providers.lock is obsolete, remove it.' \
  'If the file contains nothing but its `version` line, delete it.' \
  'If it contains nothing but the `version` line, you can delete it.' \
  'A file with nothing but the `version` line may be deleted.'; do
  printf '%b\n' "$advice" > "$fixture_dir/guide.md"
  assert_result 1 'new hit:'
done
for prose in \
  'Deleting a resource never touches the lock file.' \
  'Remove the provider block; the lock file keeps its entry.' \
  'Remove the `provider` block, then run `carina init` to update `carina-providers.lock`.' \
  'Dropping the constraint does not change the lock file.' \
  'Remove a resource entry.' \
  'The resource entry can be safely deleted.' \
  'The lock file is retained. Remove the cached copy.' \
  'The lock file is stale. Inspect the project. Delete it.' \
  'Recreate the provider block; keep the lock file.' \
  'Regenerate the provider block, then run `carina init` to update the lock file.' \
  'Clear the cache; retain the lock file.' \
  'The lock file records discovery. The recovery clears it.' \
  'Removing the entry is not a yank; it breaks lock-pinned resolutions.' \
  'Release the lock.' \
  'Release the lock and run `carina init`.' \
  'remove the state lock' \
  'Remove the state lock and run `carina init`.' \
  'Delete the lock.' \
  'Delete the lock and run `{}` again.' \
  'Delete the lock and run `{other}` again.' \
  'Remove the lock-pinned aws provider block.' \
  'Remove the resource entry and run `{init}`.' \
  'Remove the provider block from the configuration; the lock file keeps its entry.' \
  'Remove the provider block from the configuration, then update the lock file.' \
  'Remove the provider block from the configuration: the lock file keeps its entry.' \
  'Remove the `version` attribute so that `init` takes the version from the lock file.' \
  'Delete `.carina/` and run `carina init` to reinstall everything from the lock file.' \
  'Remove the lock held by another carina process before running `carina init`.' \
  'Remove `version` then reinstall from carina-providers.lock.' \
  'Remove `version` and reinstall from carina-providers.lock.' \
  'Remove `version` to reinstall from carina-providers.lock.' \
  'Rename the provider block; keep the lock file.'; do
  printf '%s\n' "$prose" > "$fixture_dir/guide.md"
  assert_result 0 'OK:'
done
printf 'Remove a cached copy. Keep the lock file.\n' > "$fixture_dir/guide.md"
assert_result 0 'OK:'
printf 'If a cached copy does not match, stop without changing the lock file, remove the mismatched copy, and retry.\n' > "$fixture_dir/guide.md"
assert_result 0 'OK:'
printf 'Remove the backend lock file carina-backend.lock.\n' > "$fixture_dir/guide.md"
assert_result 0 'OK:'
printf 'Delete the state lock file.\n' > "$fixture_dir/guide.md"
assert_result 0 'OK:'
printf 'If the backend lock file is obsolete, delete it.\n' > "$fixture_dir/guide.md"
assert_result 0 'OK:'
printf 'If the state lock file is obsolete, delete it.\n' > "$fixture_dir/guide.md"
assert_result 0 'OK:'
printf 'Retain the records.\n' > "$fixture_dir/guide.md"

cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = "Remove the provider's entry from \
             carina-providers.lock and retry.";
}
EOF
track carina-example/src/lib.rs
assert_result 1 'carina-example/src/lib.rs:2: new hit:'
for advice in \
  "Remove this provider's entry and run \`{init}\`." \
  "If the change is legitimate, remove the '{}' entry and re-run \`{}\`." \
  "Removing the entry also removes the consent to the provider's egress hosts and credential variables, so \`{}\` asks for it again."; do
  printf 'fn hint() { let _ = "%s"; }\n' "$advice" > "$fixture_dir/carina-example/src/lib.rs"
  assert_result 1 'carina-example/src/lib.rs:1: new hit:'
done
for prose in \
  'Remove the resource entry.' \
  'Remove the resource entry. Run `{init}`.' \
  'Failed to remove the incomplete cache entry: {cleanup_error}.' \
  'Remove the cached entry for {name}.' \
  'Remove the resource entry for {name}.' \
  'Remove the state entry for {name}.' \
  'Failed to remove entry {name}: {error}' \
  "Failed to remove directory entry '{}': {}" \
  'Dropping duplicate entry {key}' \
  'removed {count} entries' \
  'Remove the `version` attribute so that `init` takes the version from the lock file.' \
  'Delete `.carina/` and run `carina init` to reinstall everything from the lock file.' \
  'Remove the lock held by another carina process before running `carina init`.' \
  'Release the lock and run `{init}`.' \
  'Remove the state lock and run `{init}`.'; do
  printf 'fn hint() { let _ = "%s"; }\n' "$prose" > "$fixture_dir/carina-example/src/lib.rs"
  assert_result 0 'OK:'
done
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = r##"
#[cfg(test)]
mod example {
    Delete the lock file.
}
"##;
}
EOF
assert_result 1 'new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = r##"Delete the lock file."##;
}
EOF
assert_result 1 'carina-example/src/lib.rs:2: new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = b"Discard carina-providers.lock.";
}
EOF
assert_result 1 'new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
// "Delete the lock file."
/// Delete the lock file.
/* "Delete the lock file." /* nested comment */ */
fn hint() {
    let _ = '"';
    let _ = "https://example.test/"; // "Delete the lock file."
    let _ = "Keep carina-providers.lock.";
}
#[cfg(test)]
mod checks {
    let _ = "Delete the lock file.";
}
let _ = "Delete the lock file.";
EOF
assert_result 1 'carina-example/src/lib.rs:13: new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
mod production {
    #[cfg(test)]
    mod checks {
        fn nested() {
            let _ = "Delete the lock file. } \" {";
            let _ = r##"} Delete the lock file. {
#[cfg(test)]
mod fake {"##;
            let _ = br#"} Delete the lock file. {"#;
            let _ = b"} Delete the lock file. {";
            let _ = '}';
            let _ = '{';
            let _ = '\u{7d}';
            let _ = '\x7b';
            // } "Delete the lock file."
            /* } /* { */ "Delete the lock file." */
        }
        #[cfg(test)]
        mod nested_checks {
            fn nested() { let _ = "Delete the lock file."; }
        }
    }
    fn retained() { let _ = "Keep the lock file."; }
    #[cfg(test)]
    mod other_checks {
        fn other() { let _ = "Delete the lock file."; }
    }
}
EOF
assert_result 0 'OK:'
cat >> "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn after_nested_tests() { let _ = "Delete the lock file."; }
EOF
assert_result 1 'carina-example/src/lib.rs:29: new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
mod production {
    #[cfg(test)]
    mod checks {
        fn test() { let _ = "Delete the lock file."; }
    }
    fn hint() { let _ = "Delete the lockfile."; }
}
EOF
assert_result 1 'carina-example/src/lib.rs:6: new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
mod production {
    #[cfg(test)] mod inline { fn test() { let _ = "Delete the lock file."; } }
    #[cfg(test)] pub(crate) mod visible { fn test() { let _ = "Delete the lock file."; } }
    fn retained() { let _ = "Keep the lock file."; }
}
EOF
assert_result 0 'OK:'
cat >> "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn after_inline_tests() { let _ = "Delete the lock file."; }
EOF
assert_result 1 'carina-example/src/lib.rs:6: new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
#[cfg(test)]
fn some_test() {}
fn hint() { let _ = "Delete the lock file."; }
EOF
assert_result 1 'carina-example/src/lib.rs:3: new hit:'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = "Keep the lock file. Remove the cached copy.";
    let _ = "Remove carina-backend.lock.";
}
EOF
assert_result 0 'OK:'

cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = "Push a new commit (or point `revision` at one) and run `{}`, or remove this provider's entry from carina-providers.lock and run `{}` to accept the current build. {consent_notice}";
}
EOF
cat > "$allowlist" <<'EOF'
carina-example/src/lib.rs	1	Push a new commit (or point `revision` at one) and run `{}`, or remove this provider's entry from carina-providers.lock and run `{}` to accept the current build.
EOF
assert_result 0 'OK:'
cat >> "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn duplicate_hint() {
    let _ = "Push a new commit (or point `revision` at one) and run `{}`, or remove this provider's entry from carina-providers.lock and run `{}` to accept the current build. {consent_notice}";
}
EOF
assert_result 1 'changed count: expected 1, found 2'
cat > "$fixture_dir/carina-example/src/lib.rs" <<'EOF'
fn hint() {
    let _ = "Push a new commit (or point `revision` at one) and run `{}`, or remove this provider's entry from carina-providers.lock and run `{}` to accept the current build. {consent_notice}";
    let _ = "The origin artifact changed after it was pinned; if the change is legitimate, remove the '{}' entry from carina-providers.lock and re-run `{}`.";
}
EOF
assert_result 1 'new hit: The origin artifact changed after it was pinned; if the change is legitimate, remove'
printf 'fn hint() {}\n' > "$fixture_dir/carina-example/src/lib.rs"
: > "$allowlist"

for path in notes/old.md docs/specs/old.md CLAUDE.md nested/CLAUDE.md \
  carina-example/src/old_tests.rs carina-example/src/tests/helper.rs \
  carina-state/src/lib.rs unrelated/src/lib.rs; do
  mkdir -p "$fixture_dir/$(dirname "$path")"
  printf '"Delete the lock file."\n' > "$fixture_dir/$path"
  track "$path"
done
printf 'Delete the lock file.\n' > "$fixture_dir/untracked.md"
assert_result 0 'OK:'
mkdir -p "$fixture_dir/site/src/content/reference"
printf 'Delete the lock file.\n' > "$fixture_dir/site/src/content/reference/page.md"
track site/src/content/reference/page.md
assert_result 1 'site/src/content/reference/page.md:1: new hit:'
printf 'Keep the lock file.\n' > "$fixture_dir/site/src/content/reference/page.md"
printf 'Delete the lock file.\n' > "$fixture_dir/nested/guide.md"
track nested/guide.md
assert_result 1 'nested/guide.md:1: new hit:'

if [[ "$failures" -ne 0 ]]; then
  printf 'Lock deletion advice checker self-test failed: %d of %d checks failed.\n' \
    "$failures" "$checks" >&2
  exit 1
fi
printf 'Lock deletion advice checker self-test OK: %d checks passed.\n' "$checks"
