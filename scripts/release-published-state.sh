#!/usr/bin/env bash
# Verify published assets before skipping an immutable release on re-runs.
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo '::error::Expected a release tag and an asset directory' >&2
    exit 1
fi

tag=$1
asset_dir=$2
shopt -s nullglob
files=("$asset_dir"/*.tar.gz "$asset_dir"/*.sha256)
if [[ -f "$asset_dir/checksums-sha256.txt" ]]; then
    files+=("$asset_dir/checksums-sha256.txt")
fi
if [[ ${#files[@]} -eq 0 ]]; then
    printf "::error::No release assets found in '%s'\n" "$asset_dir" >&2
    exit 1
fi

error_file=$(mktemp)
trap 'rm -f "$error_file"' EXIT
if ! release=$(gh api "repos/$GITHUB_REPOSITORY/releases/tags/$tag" 2>"$error_file"); then
    if grep -Fq '(HTTP 404)' "$error_file"; then
        echo published=false
        exit 0
    fi
    cat "$error_file" >&2
    printf "::error::Could not check for a published release for '%s'\n" "$tag" >&2
    exit 1
fi

if jq -e '.draft == true' <<< "$release" >/dev/null; then
    echo published=false
    exit 0
fi

failed=0
for file in "${files[@]}"; do
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum "$file")
    else
        digest=$(shasum -a 256 "$file")
    fi
    digest="sha256:${digest%% *}"
    name=${file##*/}
    if ! jq -e --arg name "$name" --arg digest "$digest" \
        'any(.assets[]; .name == $name and .digest == $digest)' <<< "$release" >/dev/null; then
        printf "::error::Asset '%s' is missing from the published release or has a different digest.\n" "$name" >&2
        failed=1
    fi
done
if [[ $failed -ne 0 ]]; then
    echo '::error::The published release was left untouched. "Re-run all jobs" rebuilt the archives, so re-running this workflow run again cannot succeed. If the published assets are complete, only the Homebrew tap may need a manual update; otherwise tag a new version.' >&2
    exit 1
fi
echo published=true
