#!/usr/bin/env bash
# Model-checks the version-publish protocol (graph/src/publish.rs) with loom: every interleaving of
# the small scenarios, not a sample. Uses its own target directory because `--cfg loom` changes the
# build flags of every crate.
#
#   scripts/loom.sh            # run the models
#
# Needs GraphBLAS like every test of the engine crate (see docs/howto/building-graphblas.md).
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
export CACTUSDB_GRAPHBLAS_SRC="${CACTUSDB_GRAPHBLAS_SRC:-$root/third_party/GraphBLAS}"
export CACTUSDB_GRAPHBLAS_BUILD_DIR="${CACTUSDB_GRAPHBLAS_BUILD_DIR:-$root/.native-build/graphblas}"
if [ ! -f "$CACTUSDB_GRAPHBLAS_SRC/CMakeLists.txt" ]; then scripts/fetch-graphblas.sh; fi
export RUSTFLAGS="${RUSTFLAGS:-} --cfg loom"
export CARGO_TARGET_DIR="$root/target/loom"
export LOOM_MAX_PREEMPTIONS="${LOOM_MAX_PREEMPTIONS:-3}"
exec cargo test ${CARGO_FLAGS:-} --release -p cactusdb-graph --lib --features vendored,compact,openmp \
  "${@:-publish::loom_models}"
