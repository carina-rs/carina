#!/usr/bin/env bash

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/pre-commit"

assert_equals() {
    local expected="$1"
    local actual="$2"
    local message="$3"

    if [ "$expected" != "$actual" ]; then
        echo "Assertion failed: $message"
        echo "Expected: $expected"
        echo "Actual:   $actual"
        exit 1
    fi
}

assert_array_equals() {
    local expected="$1"
    shift

    local actual="$*"
    if [ "$expected" != "$actual" ]; then
        echo "Assertion failed: unexpected scope arguments"
        echo "Expected: $expected"
        echo "Actual:   $actual"
        exit 1
    fi
}

assert_scope() {
    local staged_files="$1"
    local expected_mode="$2"
    local expected_fmt="$3"
    local expected_clippy="$4"

    set_check_scopes "$staged_files"

    assert_equals "$expected_mode" "$check_mode" "unexpected check mode for staged files: $staged_files"
    assert_array_equals "$expected_fmt" "${fmt_scope[@]-}"
    assert_array_equals "$expected_clippy" "${clippy_scope[@]-}"
}

assert_scope $'README.md\nAGENTS.md\nsite/package.json' "skip" "" ""
assert_scope "Cargo.toml" "workspace" "--all" "--all-targets --all-features"
assert_scope "scripts/pre-commit" "workspace" "--all" "--all-targets --all-features"
assert_scope "carina-cli/src/main.rs" "crate" "-p carina-cli" "-p carina-cli --all-targets --all-features"
assert_scope "carina-core/src/foo.rs" "crate" "-p carina-core" "-p carina-core --all-targets --all-features"
assert_scope $'carina-cli/src/main.rs\ncarina-state/src/lib.rs' "crate" "-p carina-cli -p carina-state" "-p carina-cli -p carina-state --all-targets --all-features"
assert_scope $'README.md\nCargo.lock' "workspace" "--all" "--all-targets --all-features"

echo "pre-commit scope tests passed"

assert_equals 15 "${#hook_static_checks[@]}" 'the hook must run the fifteen approved static checks'
case " ${excluded_static_checks[*]} " in
    *' check-pinned-toolchain '*) ;;
    *) echo 'Assertion failed: check-pinned-toolchain requires Python 3.11+ and must stay excluded'; exit 1 ;;
esac

for script_path in "$SCRIPT_DIR"/check-*.sh; do
    script="${script_path##*/}"
    script="${script%.sh}"
    count=0
    for entry in "${hook_static_checks[@]}" "${excluded_static_checks[@]}"; do
        if [ "$entry" = "$script" ]; then
            count=$((count + 1))
        fi
    done
    assert_equals "1" "$count" "$script must appear in exactly one static-check array"
done

for script in "${hook_static_checks[@]}" "${excluded_static_checks[@]}"; do
    if [ ! -f "$SCRIPT_DIR/$script.sh" ]; then
        echo "Assertion failed: static-check array entry does not exist: $script"
        exit 1
    fi
done

echo "pre-commit static-check classification tests passed"

assert_output_line() {
    local expected="$1"
    if ! printf '%s\n' "$output" | grep -Fxq "$expected"; then
        echo "Assertion failed: missing output line: $expected"
        echo "$output"
        exit 1
    fi
}

mock_staged_git() {
    if [ "$1" = symbolic-ref ]; then echo test-branch; return; fi
    if [ "$1" != diff ]; then return 99; fi
    local argument
    for argument in "$@"; do
        case "$argument" in
            --quiet) return 1 ;;
            --diff-filter=*)
                case "${argument#--diff-filter=}" in
                    *"$staged_status"*) ;;
                    *) return 0 ;;
                esac
                ;;
        esac
    done
    printf '%s\n' "$staged_paths"
}

# Static failures must survive the Rust skip, including deletion-only commits.
staged_paths=README.md
for staged_status in M D; do
    for mock_static_exit in 0 7; do
        hook_exit=0
        output=$(
            git() { mock_staged_git "$@"; }
            run_static_checks() { echo "static checks ran"; return "$mock_static_exit"; }
            cargo() { echo "Unexpected cargo invocation"; return 99; }
            main
        ) || hook_exit=$?
        assert_equals "$mock_static_exit" "$hook_exit" "commits without Rust changes must preserve the static-check status"
        assert_output_line "static checks ran"
    done
done

scratch_dir=$(mktemp -d "${TMPDIR:-/tmp}/carina-pre-commit.XXXXXX")
trap 'rm -rf "$scratch_dir"' EXIT
wait_for_marker() {
    local marker="$1"
    local attempts=0
    while [ ! -f "$marker" ]; do
        if [ "$attempts" -ge 100 ]; then return 1; fi
        sleep 0.05
        attempts=$((attempts + 1))
    done
}

# Exercise success and each failure for modified and deleted Rust paths.
# Shell functions replace Cargo, so no Rust tools run.
for staged_status in M D; do
    if [ "$staged_status" = D ]; then
        staged_paths=carina-core/src/foo.rs
        expected_crate=carina-core
    else
        staged_paths=carina-cli/src/main.rs
        expected_crate=carina-cli
    fi
    for failing_check in none static fmt clippy; do
        concurrency_dir="$scratch_dir/$staged_status-$failing_check"
        mkdir "$concurrency_dir"
        hook_exit=0
        output=$(
            git() { mock_staged_git "$@"; }
            run_static_checks() {
                touch "$concurrency_dir/static-started"
                if ! wait_for_marker "$concurrency_dir/fmt-started" || \
                    ! wait_for_marker "$concurrency_dir/clippy-started"; then
                    echo "Static checks did not overlap both Cargo jobs"
                    return 99
                fi
                echo "static checks ran"
                if [ "$failing_check" = static ]; then return 1; fi
            }
            cargo() {
                local cargo_check="$1"
                shift
                if [ "$cargo_check" = fmt ]; then
                    assert_array_equals "-p $expected_crate -- --check" "$@"
                elif [ "$cargo_check" = clippy ]; then
                    assert_array_equals "-p $expected_crate --all-targets --all-features --no-deps -- -D warnings" "$@"
                else
                    return 99
                fi
                touch "$concurrency_dir/$cargo_check-started"
                if ! wait_for_marker "$concurrency_dir/static-started"; then
                    echo "Cargo $cargo_check did not overlap static checks"
                    return 99
                fi
                echo "mock cargo $cargo_check ran"
                if [ "$failing_check" = "$cargo_check" ]; then return 1; fi
            }
            SKIP_CLIPPY=0
            main
        ) || hook_exit=$?

        expected_exit=1
        if [ "$failing_check" = none ]; then expected_exit=0; fi
        assert_equals "$expected_exit" "$hook_exit" "unexpected hook status for $staged_status $staged_paths when $failing_check fails"

        # Results stay in this order regardless of which job fails first.
        if [ "$failing_check" = fmt ]; then fmt_result=FAILED; else fmt_result=passed; fi
        if [ "$failing_check" = clippy ]; then clippy_result=FAILED; else clippy_result=passed; fi
        reports=$(printf '%s\n' "$output" | sed -E 's/ \([0-9]+s\):?$//' | \
            grep -E '^(static checks ran|Formatting check |Clippy check )')
        assert_equals "$(printf 'static checks ran\nFormatting check %s\nClippy check %s' "$fmt_result" "$clippy_result")" \
            "$reports" "results must report static checks, fmt, then clippy"
    done
done

echo "pre-commit hook result tests passed"

# Run the real hook outside Cargo crates, with unrelated checks stubbed out.
(
    for git_variable in ${!GIT_@}; do unset "$git_variable"; done
    hook_repo="$scratch_dir/wall-clock-repo"
    stub_bin="$scratch_dir/bin"
    mkdir -p "$hook_repo/scripts" "$stub_bin"
    cp "$SCRIPT_DIR/pre-commit" "$SCRIPT_DIR/check-no-wall-clock-test-assertions.sh" "$hook_repo/scripts/"
    for script in "${hook_static_checks[@]}"; do
        if [ "$script" != check-no-wall-clock-test-assertions ]; then
            printf 'exit 0\n' >"$hook_repo/scripts/$script.sh"
        fi
    done
    cat >"$stub_bin/cargo" <<'SH'
#!/bin/sh
echo "Unexpected cargo invocation" >&2
exit 99
SH
    chmod +x "$stub_bin/cargo"
    export PATH="$stub_bin:$PATH"
    cd "$hook_repo"
    hook_repo=$(pwd)
    git init -q
    git config user.name "Hook Test"
    git config user.email "hook-test@example.invalid"
    git config core.hooksPath /dev/null
    git config commit.gpgSign false
    git checkout -qb test/wall-clock-hook
    printf 'Hook test\n' >README.md
    printf 'fn check() { assert_eq!(1, 1); }\n' >unstaged_tests.rs
    git add .
    git commit -qm "Initialize hook test"
    initial_commit=$(git rev-parse HEAD)

    assert_output_contains() {
        case "$output" in
            *"$1"*) ;;
            *) echo "Assertion failed: missing output: $1"; echo "$output"; exit 1 ;;
        esac
    }

    assert_no_finding() {
        case "$output" in
            *"$hook_repo/$1:"*) echo "Assertion failed: unexpected finding for $1"; echo "$output"; exit 1 ;;
        esac
    }

    run_hook() {
        local hook_exit=0
        output=$(bash scripts/pre-commit 2>&1) || hook_exit=$?
        if [ "$hook_exit" != "$1" ]; then echo "$output"; fi
        assert_equals "$1" "$hook_exit" "$2"
        assert_output_line "No Rust-affecting changes detected, skipping Rust checks."
    }

    cat >"$scratch_dir/violation.rs" <<'RS'
fn check() {
    let start = std::time::Instant::now();
    assert!(start.elapsed() < Duration::from_secs(1));
}
RS
    cp "$scratch_dir/violation.rs" timing_tests.rs
    git add timing_tests.rs
    scan_exit=0
    full_scan=$(bash scripts/check-no-wall-clock-test-assertions.sh 2>&1) || scan_exit=$?
    assert_equals 1 "$scan_exit" "the full scan must reject the test fixture"
    output="$full_scan"
    assert_output_contains "$hook_repo/timing_tests.rs:3: wall-clock test assertion:"
    run_hook 1 "the hook must reject a staged wall-clock assertion"
    while IFS= read -r line; do assert_output_line "$line"; done <<<"$full_scan"

    git commit -qm "Record an existing violation"
    printf '// Modified file.\n' >>timing_tests.rs
    git add timing_tests.rs
    run_hook 1 "the hook must scan modified files"
    assert_output_contains "$hook_repo/timing_tests.rs:3: wall-clock test assertion:"
    git reset --hard -q HEAD

    cp "$scratch_dir/violation.rs" unstaged_tests.rs
    printf 'fn check() { assert_eq!(1, 1); }\n' >clean_tests.rs
    git add clean_tests.rs
    run_hook 0 "a staged clean file must pass despite committed and unstaged violations"
    assert_no_finding timing_tests.rs
    assert_no_finding unstaged_tests.rs
    cp "$scratch_dir/violation.rs" clean_tests.rs
    run_hook 1 "the hook must check working-tree contents of staged paths"
    assert_output_contains "$hook_repo/clean_tests.rs:3: wall-clock test assertion:"
    printf 'fn check() { assert_eq!(1, 1); }\n' >clean_tests.rs

    git reset -q -- clean_tests.rs
    printf 'Changed\n' >>README.md
    git add README.md
    mkdir "$scratch_dir/awk-bin"
    cat >"$scratch_dir/awk-bin/awk" <<'SH'
#!/bin/sh
: >"$WALL_CLOCK_AWK_MARKER"
exit 99
SH
    chmod +x "$scratch_dir/awk-bin/awk"
    export WALL_CLOCK_AWK_MARKER="$scratch_dir/awk-called"
    PATH="$scratch_dir/awk-bin:$PATH" run_hook 0 "non-Rust changes must pass without scanning committed violations"
    assert_no_finding timing_tests.rs
    assert_no_finding unstaged_tests.rs
    scan_exit=0
    output=$(PATH="$scratch_dir/awk-bin:$PATH" bash scripts/check-no-wall-clock-test-assertions.sh --staged 2>&1) || scan_exit=$?
    assert_equals 0 "$scan_exit" "the staged checker must pass without staged Rust files"
    assert_equals "OK: no unannotated wall-clock test assertions." "$output" "an empty staged Rust file list must report only success"
    if [ -e "$WALL_CLOCK_AWK_MARKER" ]; then
        echo "Assertion failed: awk ran without staged Rust files"
        exit 1
    fi

    git reset --hard -q "$initial_commit"
    for fixture_path in \
        vendor/check_tests.rs nested/vendor/check_tests.rs \
        target/check_tests.rs nested/target/check_tests.rs \
        node_modules/check_tests.rs nested/node_modules/check_tests.rs \
        .worktrees/check_tests.rs nested/.worktrees/check_tests.rs \
        scripts/tests/check_tests.rs nested/scripts/tests/check_tests.rs; do
        mkdir -p "$(dirname "$fixture_path")"
        cp "$scratch_dir/violation.rs" "$fixture_path"
        git add -f -- "$fixture_path"
    done
    run_hook 0 "the hook must exclude generated and fixture directories at every depth"
    scan_exit=0
    output=$(bash scripts/check-no-wall-clock-test-assertions.sh 2>&1) || scan_exit=$?
    assert_equals 0 "$scan_exit" "the full scan must use the same exclusions"
    assert_output_line "OK: no unannotated wall-clock test assertions."
    scan_exit=0
    output=$(bash scripts/check-no-wall-clock-test-assertions.sh scripts/tests/check_tests.rs 2>&1) || scan_exit=$?
    assert_equals 1 "$scan_exit" "explicit file arguments must remain unfiltered"

    for fixture_path in "path with spaces/check_tests.rs" "日本語/check_tests.rs"; do
        mkdir -p "$(dirname "$fixture_path")"
        cp "$scratch_dir/violation.rs" "$fixture_path"
        git add -- "$fixture_path"
    done
    run_hook 1 "the hook must handle spaces and non-ASCII paths"
    assert_output_contains "$hook_repo/path with spaces/check_tests.rs:3: wall-clock test assertion:"
    assert_output_contains "$hook_repo/日本語/check_tests.rs:3: wall-clock test assertion:"

    git commit -qm "Record paths for deletion and rename"
    git rm -q -- "path with spaces/check_tests.rs"
    run_hook 0 "deleting a violating file must pass"
    git commit -qm "Delete a violating file"
    git mv -- "日本語/check_tests.rs" renamed_tests.rs
    run_hook 1 "renaming a violating file must report its new path"
    assert_output_contains "$hook_repo/renamed_tests.rs:3: wall-clock test assertion:"
    assert_no_finding "日本語/check_tests.rs"

    git reset --hard -q HEAD
    ln -s "$scratch_dir/violation.rs" symlink_tests.rs
    cp "$scratch_dir/violation.rs" missing_tests.rs
    git add symlink_tests.rs missing_tests.rs
    rm missing_tests.rs
    run_hook 0 "staged paths must exist as regular non-symlink files"

    mkdir "$scratch_dir/git-fail-bin"
    printf '#!/bin/sh\nexit 42\n' >"$scratch_dir/git-fail-bin/git"
    chmod +x "$scratch_dir/git-fail-bin/git"
    if output=$(PATH="$scratch_dir/git-fail-bin:$PATH" bash scripts/check-no-wall-clock-test-assertions.sh --staged 2>&1); then
        echo "Assertion failed: a failed git diff must fail the checker"
        exit 1
    fi
)

echo "pre-commit staged wall-clock end-to-end tests passed"

cat >"$scratch_dir/check-pass.sh" <<'SH'
echo "passing stub output"
SH
cp "$scratch_dir/check-pass.sh" "$scratch_dir/check-also-pass.sh"
cat >"$scratch_dir/check-fail.sh" <<'SH'
printf 'failing stub output' >&2
exit 7
SH

hook_static_checks=(check-fail check-pass)
static_exit=0
output=$(run_static_checks "$scratch_dir") || static_exit=$?
assert_equals "1" "$static_exit" "a failing static check must fail the runner"
assert_output_line "failing stub output"
assert_output_line "this static check also runs in CI; fix it now instead of spending a CI round"
if ! printf '%s\n' "$output" | grep -Eq '^check-pass passed \([0-9]+s\)$'; then
    echo "Assertion failed: the passing static check was not reported after a failure"
    echo "$output"
    exit 1
fi

hook_static_checks=(check-pass check-also-pass)
static_exit=0
output=$(run_static_checks "$scratch_dir") || static_exit=$?
assert_equals "0" "$static_exit" "passing static checks must succeed"

echo "pre-commit static-check runner tests passed"
