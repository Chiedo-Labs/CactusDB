#!/usr/bin/env bash
# Runs the openCypher TCK against the engine (needs scripts/fetch-tck.sh and a GraphBLAS build).
# Usage: scripts/tck-engine.sh [--report FILE] [--update-allowlist]
set -euo pipefail
cd "$(dirname "$0")/.."
export CACTUSDB_GRAPHBLAS_SRC="${CACTUSDB_GRAPHBLAS_SRC:-$PWD/third_party/GraphBLAS}"
export CACTUSDB_GRAPHBLAS_BUILD_DIR="${CACTUSDB_GRAPHBLAS_BUILD_DIR:-$PWD/.native-build/graphblas}"
[ -f "$CACTUSDB_GRAPHBLAS_SRC/CMakeLists.txt" ] || scripts/fetch-graphblas.sh
[ -d tck/features ] || scripts/fetch-tck.sh
features="vendored"
[ "${CACTUSDB_COMPACT:-1}" = "1" ] && features="$features,compact"
[ "${CACTUSDB_OPENMP:-1}" = "1" ] && features="$features,openmp"
# shellcheck disable=SC2086
cargo run ${CARGO_EXTRA_ARGS:-} --release -p cactusdb-tck --features "$features" -- engine "$@"
