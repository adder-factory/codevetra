#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SONAR_OUTPUT_ROOT="${CODEVETRA_SONAR_OUTPUT_ROOT:-$ROOT/target}"
CLIPPY_DIRECTORY="$SONAR_OUTPUT_ROOT/sonar"
CLIPPY_REPORT="$CLIPPY_DIRECTORY/clippy.json"
CLIPPY_TEMPORARY="$CLIPPY_REPORT.tmp.$$"
COVERAGE_DIRECTORY="$SONAR_OUTPUT_ROOT/llvm-cov"
COVERAGE_REPORT="$COVERAGE_DIRECTORY/lcov.info"

# Set while this run's coverage-instrumented workspace artifacts may remain
# in the shared target directory.
INSTRUMENTED=0

cleanup() {
  local status=$?
  rm -f "$CLIPPY_TEMPORARY"
  if [ "$INSTRUMENTED" = 1 ] && ! remove_instrumented_artifacts; then
    echo "sonar-rust.sh: coverage-instrumented workspace artifacts remain in $COVERAGE_BUILD_DIRECTORY; remove them with 'cargo clean' before ordinary builds" >&2
    [ "$status" -ne 0 ] || status=1
  fi
  exit "$status"
}
trap cleanup EXIT

coverage_test() {
  run_cargo test --locked --quiet --all-features "$@"
}

run_cargo() {
  python3 "$ROOT/scripts/rust-dev.py" "$@"
}

# The llvm-cov rustc wrapper adds the instrumentation flags, which Cargo does
# not fingerprint. Instrumented workspace artifacts left in the shared target
# would look fresh to the next ordinary build there, which would then reuse
# them, including the codevetra binary that process tests and soaks run.
remove_instrumented_artifacts() {
  CARGO_LLVM_COV_DENY_WARNINGS=1 run_cargo llvm-cov clean --workspace
}

cd "$ROOT"
# Keep instrumented artifacts on the same verified target volume and under
# the same admission, memory, process-ownership, and deadline guards.
mkdir -p "$CLIPPY_DIRECTORY" "$COVERAGE_DIRECTORY"
rm -f "$CLIPPY_REPORT"

run_cargo clippy --locked --workspace --all-targets --all-features \
  --message-format=json -- -D warnings >"$CLIPPY_TEMPORARY"
mv "$CLIPPY_TEMPORARY" "$CLIPPY_REPORT"
COVERAGE_BUILD_DIRECTORY="$(PYTHONPATH="$ROOT/scripts" python3 -c 'from build_tools import prepare_coverage_target; print(prepare_coverage_target())')"

# The actual native store is exercised by ordinary process/database tests.
# Keep obsolete endpoint variables absent for deterministic negative inputs.
unset CODEVETRA_DATABASE_URL CODEVETRA_DATABASE_SCHEMA CODEVETRA_TEST_DATABASE_URL

export CARGO_LLVM_COV_TARGET_DIR="$COVERAGE_BUILD_DIRECTORY"
COVERAGE_ENVIRONMENT="$(run_cargo llvm-cov show-env --sh)"
eval "$COVERAGE_ENVIRONMENT"
remove_instrumented_artifacts
INSTRUMENTED=1
run_cargo test --locked --quiet --workspace --all-features

coverage_test -p codevetra-db --test rocks_graph \
  -- --ignored --nocapture --test-threads=1
coverage_test -p codevetra-indexer --test live_supervisor \
  -- --ignored --nocapture --test-threads=1

coverage_test -p codevetra-cli --test rocks_owner \
  -- --ignored --nocapture --test-threads=1

run_cargo llvm-cov report --locked --lcov \
  --output-path "$COVERAGE_REPORT"
# The report is complete; the scanner needs no instrumented artifacts.
remove_instrumented_artifacts
INSTRUMENTED=0

sonar scan \
  -Dsonar.rust.clippyReport.reportPaths="$CLIPPY_REPORT" \
  -Dsonar.rust.lcov.reportPaths="$COVERAGE_REPORT" \
  -Dsonar.qualitygate.wait=true \
  -Dsonar.qualitygate.timeout="${SONAR_QUALITYGATE_TIMEOUT:-300}" \
  "$@"
