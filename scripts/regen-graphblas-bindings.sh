#!/usr/bin/env bash
# Regenerates sys/src/bindings.rs (the raw GraphBLAS FFI declarations of cactusdb-sys) with bindgen,
# or checks that the committed file is up to date.
#
#   scripts/regen-graphblas-bindings.sh            regenerate
#   scripts/regen-graphblas-bindings.sh --check    fail if the committed file differs (used by CI)
#   scripts/regen-graphblas-bindings.sh --update-pin   also record a new header hash (when the pin
#                                                       in scripts/fetch-graphblas.sh moved)
#
# bindgen is only a generator: the output is committed and nothing that builds CactusDB needs bindgen
# or libclang. To run this you need libclang (Debian/Ubuntu: `apt install libclang-dev`; macOS:
# `brew install llvm` and `export LIBCLANG_PATH=$(brew --prefix llvm)/lib`) and the pinned GraphBLAS
# source (`scripts/fetch-graphblas.sh`, or CACTUSDB_GRAPHBLAS_SRC).
set -euo pipefail
cd "$(dirname "$0")/.."
header="${CACTUSDB_GRAPHBLAS_SRC:-third_party/GraphBLAS}/Include/GraphBLAS.h"
[ -f "$header" ] || { echo "missing $header; run scripts/fetch-graphblas.sh" >&2; exit 2; }
exec cargo run --quiet --locked --release \
  --manifest-path tools/regen-graphblas-bindings/Cargo.toml -- \
  --header "$header" \
  --pin sys/graphblas-header.sha256 \
  --allowlist sys/bindings.allowlist \
  --out sys/src/bindings.rs \
  "$@"
