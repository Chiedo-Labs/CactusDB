#!/usr/bin/env bash
# Run the same checks as CI (without the TCK). Set CACTUSDB_NATIVE=1 to also build GraphBLAS and run
# the engine, matrix, and benchmark tests (several minutes the first time).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
# These crates link SuiteSparse:GraphBLAS; scripts/test-native.sh covers them.
cargo test --workspace \
  --exclude cactusdb-server --exclude cactusdb-cli --exclude cactusdb-matrix --exclude cactusdb-graph --exclude cactusdb-bench
# cargo deny check
# Front-end conformance needs the TCK (scripts/fetch-tck.sh); skipped when it is not fetched.
if [ -d tck/features ]; then
  cargo run -q -p cactusdb-tck -- frontend
fi
if [ "${CACTUSDB_NATIVE:-0}" = "1" ]; then
  RUN_BENCH_SMOKE=1 scripts/test-native.sh
fi
echo "all local checks passed"
