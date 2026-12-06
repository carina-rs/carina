#!/usr/bin/env bash
# Check that every successful fixture under plan_display/ has a corresponding
# Makefile target. Load-error fixtures have plan_fixture_*_fails_at_load tests.
set -euo pipefail

FIXTURES_DIR="carina-cli/tests/fixtures/plan_display"
MAKEFILE="Makefile"

missing=0

for dir in "$FIXTURES_DIR"/*/; do
    name="$(basename "$dir")"
    case "$name" in
        upstream_state_unresolved | upstream_state_empty_exports | import_deferred_interpolation)
            # Strict upstream admission rejects these before displaying a plan.
            # Covered by plan_fixture_*_fails_at_load in plan_snapshot_tests.rs.
            continue
            ;;
    esac
    # Match `$(PLAN_FIXTURE) <name>` (current invocation format) or legacy
    # path-based invocations like `.../$name ` or `.../$name && `.
    if ! grep -qE "\\\$\\(PLAN_FIXTURE\\) $name(\$|[[:space:]])" "$MAKEFILE" 2>/dev/null \
        && ! grep -q "/$name " "$MAKEFILE" 2>/dev/null \
        && ! grep -q "/$name && " "$MAKEFILE" 2>/dev/null; then
        echo "MISSING: fixture directory '$name' has no corresponding Makefile target"
        missing=$((missing + 1))
    fi
done

echo ""
if [ "$missing" -gt 0 ]; then
    echo "ERROR: Found $missing fixture directory(ies) without Makefile targets."
    echo "Add a 'plan-*' target in Makefile for each fixture directory."
    exit 1
fi

echo "OK: All plan_display fixture directories have Makefile targets."
