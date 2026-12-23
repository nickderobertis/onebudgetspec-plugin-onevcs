#!/usr/bin/env bash
# One profile directory per clone; measure per project and enforce the union once.
set -euo pipefail
case "${1:-}" in
  --clear)
    cargo llvm-cov clean --workspace
    rm -f target/coverage-ran
    exit 0 ;;
  --report)
    [ -f target/coverage-ran ] || exit 0
    if ! summary="$(cargo llvm-cov report --summary-only --json)"; then
      echo "coverage: could not summarize the measured union; fix cargo llvm-cov's error above, or rerun with --clear and remeasure" >&2
      exit 1
    fi
    # Tests-only packages measure no source; a selection of only those has nothing to floor.
    verdict="$(python3 -I -c '
import json, sys
lines = json.load(sys.stdin)["data"][0]["totals"]["lines"]
count, covered = lines["count"], lines["covered"]
if not all(type(n) is int for n in (count, covered)) or not 0 <= covered <= count:
    sys.exit(f"line totals must be integers with 0 <= covered <= count, got {covered}/{count}")
if count == 0:
    print("none")
elif covered * 100 >= 95 * count:
    print(f"pass {covered}/{count}")
else:
    print(f"fail {covered}/{count} ({covered * 100 / count:.2f}%)")
' <<<"$summary")" || {
      echo "coverage: could not read cargo llvm-cov's JSON summary; fix the error above and retry" >&2
      exit 1
    }
    case "$verdict" in
      none) echo "coverage: the selection measured no source lines; no floor to enforce" ;;
      pass*) ;;
      *)
        if ! cargo llvm-cov report --summary-only >&2; then
          echo "coverage: could not print the uncovered-lines table; fix cargo llvm-cov's error above and rerun --report" >&2
        fi
        echo "coverage: ${verdict#fail } of lines covered is below the 95% floor; add tests for the uncovered lines above" >&2
        exit 1 ;;
    esac
    exit 0 ;;
  ""|-*|*[!A-Za-z0-9_-]*) echo "coverage: pass a Cargo package, --clear or --report" >&2; exit 2 ;;
esac
export CARGO_TARGET_DIR="$PWD/target/llvm-cov-target"
if ! coverage_env="$(cargo llvm-cov show-env --sh)"; then
  echo "coverage: could not read instrumentation environment; fix cargo llvm-cov's error above and retry" >&2
  exit 1
fi
eval "$coverage_env"
if [ -n "${2:-}" ]; then
  cargo build --locked -p "$2"
  export PLUGIN_BIN="$CARGO_LLVM_COV_TARGET_DIR/debug/$2"
  # The package's second binary, the history provider, built by the same command.
  export PROVIDER_BIN="$CARGO_LLVM_COV_TARGET_DIR/debug/onebudgetspec-provider"
fi
cargo test --locked -p "$1"
touch target/coverage-ran
