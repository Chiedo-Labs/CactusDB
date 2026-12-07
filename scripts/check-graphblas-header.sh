#!/usr/bin/env bash
# Cheap check that the pinned GraphBLAS.h is the one sys/src/bindings.rs was generated from.
#
# If the header changes (the pin moves), this script fails. Then run
# `scripts/regen-graphblas-bindings.sh --update-pin`, review the diff of sys/src/bindings.rs, and
# commit. The regeneration check (`scripts/regen-graphblas-bindings.sh --check`) is the
# stronger one; this needs no libclang.
set -euo pipefail
cd "$(dirname "$0")/.."
header="${CACTUSDB_GRAPHBLAS_SRC:-third_party/GraphBLAS}/Include/GraphBLAS.h"
[ -f "$header" ] || { echo "missing $header; run scripts/fetch-graphblas.sh" >&2; exit 2; }
if command -v sha256sum >/dev/null; then actual="$(sha256sum "$header" | cut -d' ' -f1)"
else actual="$(shasum -a 256 "$header" | cut -d' ' -f1)"; fi
expected="$(cut -d' ' -f1 sys/graphblas-header.sha256)"
if [ "$actual" != "$expected" ]; then
  echo "GraphBLAS.h changed (expected $expected, got $actual)." >&2
  echo "Re-check the declarations in sys/src/lib.rs against the new header, then update" >&2
  echo "sys/graphblas-header.sha256." >&2
  exit 1
fi
echo "GraphBLAS.h matches the recorded hash"
