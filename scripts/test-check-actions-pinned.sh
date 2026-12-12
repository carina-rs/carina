#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# An optional checker path supports mutation checks against temporary copies.
checker=${1:-$repo_root/scripts/check-actions-pinned.sh}
fixtures=$(mktemp -d "${TMPDIR:-/tmp}/carina-actions-pinned.XXXXXX")
workflow="$fixtures/.github/workflows/nested/ci.yaml"
action="$fixtures/.github/actions/x/action.yml"
trap 'rm -rf "$fixtures"' EXIT
mkdir -p "$(dirname "$workflow")" "$(dirname "$action")"
diagnostic='Actions require a 40-character lowercase commit SHA; local refs and Docker sha256 digests are allowed.'
success='OK: All GitHub Actions are pinned to commit SHAs or Docker digests.'
accepted=0
rejected=0
failed=0

accept() {
    local output
    if ! output=$(bash "$checker" "${1:-$fixtures}" 2>"$fixtures/stderr"); then
        printf 'checker rejected %s:\n%s\n' "${2:-valid action refs}" "$output" >&2
        cat "$fixtures/stderr" >&2
        failed=$((failed + 1))
        return
    fi
    if [[ "$output" != "$success" || -s "$fixtures/stderr" ]]; then
        printf 'checker did not report success:\n%s\n' "$output" >&2
        cat "$fixtures/stderr" >&2
        failed=$((failed + 1))
        return
    fi
    accepted=$((accepted + 1))
}

reject() {
    local output
    if output=$(bash "$checker" "$fixtures" 2>"$fixtures/stderr"); then
        printf 'checker unexpectedly accepted %s\n' "$1" >&2
        failed=$((failed + 1))
        return
    fi
    if [[ -n "$output" ]] || ! grep -Fq "$diagnostic" "$fixtures/stderr" ||
        ! grep -Fxq "$2" "$fixtures/stderr"; then
        printf 'checker did not explain %s on stderr:\n%s\n' "$1" "$output" >&2
        cat "$fixtures/stderr" >&2
        failed=$((failed + 1))
        return
    fi
    rejected=$((rejected + 1))
}

sha=11d5960a326750d5838078e36cf38b85af677262
digest=${sha}${sha:0:24}
for forbidden in \
    '      - uses: actions/checkout@v4' \
    '      - uses: actions/checkout@main' \
    "      - uses: actions/checkout@${sha%?}" \
    '    uses: org/repo/.github/workflows/x.yml@v1' \
    '      - uses: "actions/checkout@v4"' \
    "      - uses: 'actions/checkout@v4'" \
    "      - uses: actions/checkout@${sha}0" \
    "      - uses: actions/checkout@A${sha:1}" \
    "      - uses: actions/checkout@$sha trailing-content" \
    '      - uses: docker://alpine:latest' \
    "      - uses: docker://alpine@sha256:${digest%?}"
do
    printf '# Fixture\n%s\n' "$forbidden" >"$workflow"
    reject "$forbidden" ".github/workflows/nested/ci.yaml:2: $forbidden"
done

for allowed in \
    "      - uses: actions/checkout@$sha # v4.4.0" \
    '      - uses: ./.github/actions/x' \
    "    uses: org/repo/.github/workflows/x.yml@$sha" \
    "      - uses: \"actions/checkout@$sha\" # v4.4.0" \
    "      - uses: 'actions/checkout@$sha' # v4.4.0" \
    "      - uses: docker://alpine@sha256:$digest" \
    '      # - uses: actions/checkout@v4'
do
    printf '%s\n' "$allowed" >"$workflow"
    accept "$fixtures" "$allowed"
done

# Composite actions and nested workflows must both be scanned for either extension.
for extension in yml yaml; do
    action="$fixtures/.github/actions/x/action.$extension"
    printf 'runs:\n  using: composite\n  steps:\n    - uses: foo/bar@v2\n' >"$action"
    reject 'unpinned composite action' ".github/actions/x/action.$extension:4:     - uses: foo/bar@v2"
    printf '    - uses: foo/bar@%s\n' "$sha" >"$action"
    accept
done
printf '    uses: org/repo/.github/workflows/x.yml@v1\n' >"${workflow%.yaml}.yml"
reject 'unpinned .yml workflow' '.github/workflows/nested/ci.yml:1:     uses: org/repo/.github/workflows/x.yml@v1'
printf '    uses: org/repo/.github/workflows/x.yml@%s\n' "$sha" >"${workflow%.yaml}.yml"
accept

accept "$repo_root" 'the real tree'
if [[ "$failed" -ne 0 ]]; then
    printf '%s action pinning fixture checks failed.\n' "$failed" >&2
    exit 1
fi
printf 'OK: action pinning checker fixtures passed (%s rejected, %s accepted, including the real tree).\n' \
    "$rejected" "$accepted"
