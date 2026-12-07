#!/usr/bin/env bash
# Fetch the pinned SuiteSparse:GraphBLAS source into third_party/GraphBLAS.
# Then build cactusdb-sys with:
#   CACTUSDB_GRAPHBLAS_SRC=$PWD/third_party/GraphBLAS cargo build --features "vendored compact"
set -euo pipefail

# Pinned: tip of the `stable` branch on 2026-11-18 (user guide version 10.5.4).
GRAPHBLAS_COMMIT="6354c96afd60aea20aa2d803f5ba0673079180fb"
DEST="${1:-third_party/GraphBLAS}"

if [ -f "$DEST/CMakeLists.txt" ] && [ "$(git -C "$DEST" rev-parse HEAD 2>/dev/null || true)" = "$GRAPHBLAS_COMMIT" ]; then
  echo "GraphBLAS already at $GRAPHBLAS_COMMIT in $DEST"
  exit 0
fi

mkdir -p "$DEST"
git -C "$DEST" init -q
git -C "$DEST" remote remove origin 2>/dev/null || true
git -C "$DEST" remote add origin https://github.com/DrTimothyAldenDavis/GraphBLAS.git
git -C "$DEST" fetch -q --depth 1 origin "$GRAPHBLAS_COMMIT"
git -C "$DEST" checkout -q FETCH_HEAD
echo "GraphBLAS $(git -C "$DEST" rev-parse HEAD) is ready in $DEST"
