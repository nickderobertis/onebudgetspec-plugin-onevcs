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
    # Two steps, so a failed report shows its own error and not a parser's traceback after it.
    if ! { summary="$(cargo llvm-cov report --summary-only --json)" && measured_lines="$(python3 -I -c \
      'import json, sys; print(format(json.load(sys.stdin)["data"][0]["totals"]["lines"]["count"], "d"))' <<<"$summary")"; }; then
      echo "coverage: could not read the measured line count; fix the error above, or rerun with --clear and remeasure" >&2
      exit 1
    fi
    # Tests-only packages measure no source, and cargo llvm-cov fails a zero-line total.
    if [ "$measured_lines" -eq 0 ]; then
      echo "coverage: the selection measured no source lines; no floor to enforce"
      exit 0
    fi
    exec cargo llvm-cov report --summary-only --fail-under-lines 95 ;;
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
