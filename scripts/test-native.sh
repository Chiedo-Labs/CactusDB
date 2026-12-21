#!/usr/bin/env bash
# Build and test everything that links SuiteSparse:GraphBLAS: the matrix backend, the engine, and
# the benchmark harness. Fetches and builds the pinned GraphBLAS on first use (several minutes).
#
# Environment:
#   CACTUSDB_COMPACT=1|0   1 (default) builds GraphBLAS without FactoryKernels: fast to build,
#                          slow kernels. Use 0 for performance measurements.
#   CACTUSDB_OPENMP=1|0    1 (default) links OpenMP into GraphBLAS.
#   CACTUSDB_SYSTEM=1      link an installed GraphBLAS instead of building the pinned one
#                          (set CACTUSDB_GRAPHBLAS_PREFIX if it is not on the default path).
#   CARGO_EXTRA_ARGS       extra arguments for every cargo invocation.
#   RUN_BENCH_SMOKE=1      also run `cactusdb-bench micro --smoke` (verifies the workloads).
set -euo pipefail
cd "$(dirname "$0")/.."

compact="${CACTUSDB_COMPACT:-1}"
openmp="${CACTUSDB_OPENMP:-1}"
features=()
if [ "${CACTUSDB_SYSTEM:-0}" = "1" ]; then
  features+=("cactusdb-matrix/system")
else
  features+=("cactusdb-matrix/vendored")
  [ "$compact" = "1" ] && features+=("cactusdb-matrix/compact")
  export CACTUSDB_GRAPHBLAS_SRC="${CACTUSDB_GRAPHBLAS_SRC:-$PWD/third_party/GraphBLAS}"
  export CACTUSDB_GRAPHBLAS_BUILD_DIR="${CACTUSDB_GRAPHBLAS_BUILD_DIR:-$PWD/.native-build/graphblas}"
  [ -f "$CACTUSDB_GRAPHBLAS_SRC/CMakeLists.txt" ] || scripts/fetch-graphblas.sh
fi
[ "$openmp" = "1" ] && features+=("cactusdb-matrix/openmp")
feature_arg="$(IFS=,; echo "${features[*]}")"

# shellcheck disable=SC2086
cargo test ${CARGO_EXTRA_ARGS:-} -p cactusdb-matrix -p cactusdb-graph -p cactusdb-server -p cactusdb-cli -p cactusdb-bench --features "$feature_arg"

if [ "${RUN_BENCH_SMOKE:-0}" = "1" ]; then
  # shellcheck disable=SC2086
  cargo run ${CARGO_EXTRA_ARGS:-} --release -p cactusdb-bench --features "$feature_arg" -- micro --smoke ${BENCH_ARGS:-}
fi
echo "native tests passed"
