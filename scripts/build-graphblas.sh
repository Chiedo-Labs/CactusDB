#!/usr/bin/env bash
# Builds SuiteSparse:GraphBLAS once and installs it into a prefix, the way `sys/build.rs` would build
# it (the same CMake flags), so that everything that links it can skip the compile:
#
#   scripts/fetch-graphblas.sh
#   scripts/build-graphblas.sh third_party/GraphBLAS /opt/graphblas            # full kernels, OpenMP
#   CACTUSDB_GRAPHBLAS_PREFIX=/opt/graphblas cargo build --release -p cactusdb-server --features vendored,openmp
#
# `sys/build.rs` links a prebuilt installation in preference to building from source whenever
# CACTUSDB_GRAPHBLAS_PREFIX is set. The container image uses this: GraphBLAS compiles in its own
# Docker layer (which only changes when this script or the pinned GraphBLAS commit does), so a change
# to the Rust sources no longer recompiles it.
#
# Options (after SRC and PREFIX):
#   --compact      the smoke-test kernel set (fast to build, slow to run; never for release)
#   --no-openmp    build without OpenMP
#   --jobs N       parallel compile jobs (default: all CPUs)
# Environment: BUILD_DIR (default: a temporary directory) to keep or reuse the CMake build tree; CC.
#
# The flags below must stay identical to those in sys/build.rs: sys/tests/flags_in_sync.rs fails if
# they drift apart.
set -euo pipefail

src="${1:?usage: build-graphblas.sh SRC PREFIX [--compact] [--no-openmp] [--jobs N]}"
prefix="${2:?usage: build-graphblas.sh SRC PREFIX [--compact] [--no-openmp] [--jobs N]}"
shift 2
compact=OFF
openmp=ON
jobs="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 2)"
while [ $# -gt 0 ]; do
  case "$1" in
    --compact) compact=ON ;;
    --no-openmp) openmp=OFF ;;
    --jobs) shift; jobs="${1:?--jobs needs a number}" ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
[ -f "$src/CMakeLists.txt" ] || { echo "$src is not a GraphBLAS checkout (run scripts/fetch-graphblas.sh)" >&2; exit 1; }

build="${BUILD_DIR:-$(mktemp -d)}"
cc_flag=()
[ -n "${CC:-}" ] && cc_flag=("-DCMAKE_C_COMPILER=$CC")

cmake -S "$src" -B "$build" \
  -DCMAKE_BUILD_TYPE=Release \
  -DBUILD_SHARED_LIBS=OFF \
  -DBUILD_STATIC_LIBS=ON \
  -DGRAPHBLAS_BUILD_STATIC_LIBS=ON \
  -DGRAPHBLAS_USE_JIT=OFF \
  -DGRAPHBLAS_COMPACT="$compact" \
  -DGRAPHBLAS_USE_OPENMP="$openmp" \
  -DCMAKE_INSTALL_PREFIX="$prefix" \
  "${cc_flag[@]}"
cmake --build "$build" --parallel "$jobs"
cmake --install "$build"

# Record what this installation is, so that a binary linked against it can be checked
# (`cactusdb build-info`, the Dockerfile and scripts/image-smoke.sh read the build's own answer).
{
  echo "graphblas_kernels: $([ "$compact" = ON ] && echo compact || echo full)"
  echo "openmp: $([ "$openmp" = ON ] && echo on || echo off)"
  echo "graphblas_commit: $(git -C "$src" rev-parse HEAD 2>/dev/null || echo unknown)"
} > "$prefix/cactusdb-graphblas-build.txt"
cat "$prefix/cactusdb-graphblas-build.txt"
[ -z "${BUILD_DIR:-}" ] && rm -rf "$build"
exit 0
