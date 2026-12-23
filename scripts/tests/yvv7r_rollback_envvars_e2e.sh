#!/usr/bin/env bash
# yvv7r_rollback_envvars_e2e.sh — vector search switches as cass health shows them.
#
# Per coding_agent_session_search-yvv7r. Runs `cass health --json` under each
# combination of (CASS_SIMD_DOT, CASS_PARALLEL_SEARCH, CASS_F16_PRECONVERT)
# and asserts that runtime_optimizations shows what the search does. Only
# CASS_PARALLEL_SEARCH switches anything; the other two are constants.
#
# Output: structured one-line-per-scenario log + a final summary.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

# Locate the cass binary. Prefer rch target, fall back to local.
RCH_TARGET_DIR="${RCH_TARGET_DIR:-/tmp/cass-yvv7r-target}"
LOG="$RCH_TARGET_DIR/yvv7r-e2e.log"
mkdir -p "$RCH_TARGET_DIR"
exec > >(tee -a "$LOG") 2>&1

cleanup() {
    local rc=$?
    if [ "$rc" -ne 0 ]; then
        echo ""
        echo "[yvv7r_e2e] FAILURE — last 50 log lines:" >&2
        tail -n 50 "$LOG" | sed 's/^/[yvv7r_e2e]   /' >&2
    fi
    exit "$rc"
}
trap cleanup EXIT

CASS_BIN=""
for candidate in \
    "$RCH_TARGET_DIR/release/cass" \
    "$RCH_TARGET_DIR/debug/cass" \
    "$PROJECT_ROOT/target/release/cass" \
    "$PROJECT_ROOT/target/debug/cass" \
    "$(command -v cass 2>/dev/null || true)"; do
    if [ -x "$candidate" ]; then
        CASS_BIN="$candidate"
        break
    fi
done

if [ -z "$CASS_BIN" ]; then
    echo "[yvv7r_e2e] cass binary not found; building via rch..."
    rch exec -- env CARGO_TARGET_DIR="$RCH_TARGET_DIR" cargo build --bin cass
    CASS_BIN="$RCH_TARGET_DIR/debug/cass"
    [ -x "$CASS_BIN" ] || {
        echo "[yvv7r_e2e] FAIL: build did not produce $CASS_BIN" >&2
        exit 1
    }
fi
echo "[yvv7r_e2e] using cass binary: $CASS_BIN"

scenario() {
    local name="$1"
    shift
    local env_pairs=("$@")
    local data_dir
    data_dir="$(mktemp -d -t yvv7r-data-XXXXXX)"
    local out
    # shellcheck disable=SC2068
    out="$(env -i HOME="$HOME" PATH="$PATH" CASS_DATA_DIR="$data_dir" ${env_pairs[@]} \
        "$CASS_BIN" health --json 2>&1 || true)"
    rm -rf "$data_dir"
    if ! echo "$out" | head -c 1 | grep -q "{"; then
        # Health may exit 1 on fresh data dir but still emit valid JSON.
        # If output isn't JSON-shaped, surface the failure.
        echo "[yvv7r_e2e] scenario=$name FAIL: output not JSON-shaped: $(echo "$out" | head -c 200)"
        return 1
    fi
    local simd parallel preconvert source
    simd="$(echo "$out" | jq -r '.runtime_optimizations.simd_dot | tostring')"
    parallel="$(echo "$out" | jq -r '.runtime_optimizations.parallel_search | tostring')"
    preconvert="$(echo "$out" | jq -r '.runtime_optimizations.preconvert_f16 | tostring')"
    source="$(echo "$out" | jq -r '.runtime_optimizations.config_source // "missing"')"
    echo "[yvv7r_e2e] scenario=$name env=${env_pairs[*]} simd=$simd parallel=$parallel preconvert=$preconvert source=$source"
    # Caller asserts via grep over the log.
}

PASS=0
FAIL=0
expect_grep() {
    local description="$1"
    local pattern="$2"
    if grep -q "$pattern" "$LOG"; then
        echo "[yvv7r_e2e] OK: $description"
        PASS=$((PASS + 1))
    else
        echo "[yvv7r_e2e] FAIL: $description (pattern not found: $pattern)"
        FAIL=$((FAIL + 1))
    fi
}

scenario "default_no_env"
expect_grep "defaults" "scenario=default_no_env env= simd=true parallel=true preconvert=false source=default"

scenario "simd_off" "CASS_SIMD_DOT=0"
expect_grep "CASS_SIMD_DOT changes nothing" "scenario=simd_off .*simd=true parallel=true preconvert=false source=default"

scenario "parallel_off" "CASS_PARALLEL_SEARCH=false"
expect_grep "CASS_PARALLEL_SEARCH turns parallel scans off" "scenario=parallel_off .*simd=true parallel=false preconvert=false source=env"

scenario "preconvert_on" "CASS_F16_PRECONVERT=yes"
expect_grep "CASS_F16_PRECONVERT changes nothing" "scenario=preconvert_on .*simd=true parallel=true preconvert=false source=default"

scenario "invalid_value" "CASS_PARALLEL_SEARCH=banana"
expect_grep "an unknown value is ignored" "scenario=invalid_value .*parallel=true .*source=default"

scenario "case_insensitive" "CASS_PARALLEL_SEARCH=OFF"
expect_grep "values are read in any case" "scenario=case_insensitive .*parallel=false .*source=env"

echo ""
echo "[yvv7r_e2e] SUMMARY: PASS=$PASS FAIL=$FAIL"
echo "[yvv7r_e2e] log written to: $LOG"

if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
echo "[yvv7r_e2e] ALL PASS"
