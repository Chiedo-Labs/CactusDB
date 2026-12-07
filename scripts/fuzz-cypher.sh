#!/usr/bin/env bash
# Fuzz the Cypher front end with cargo-fuzz (nightly Rust).
#
#   scripts/fuzz-cypher.sh [parse|roundtrip|analyze] [seconds]
#
# Seeds the corpus from the openCypher TCK queries (fetching the TCK if needed) and from
# cypher/fuzz/seeds, then runs libFuzzer for the given time (default 600 seconds).
set -euo pipefail
cd "$(dirname "$0")/.."

target="${1:-parse}"
seconds="${2:-600}"
corpus="cypher/fuzz/corpus/$target"

[ -d tck/features ] || scripts/fetch-tck.sh
mkdir -p "$corpus"
cargo run --quiet -p cactusdb-tck -- export-corpus "$corpus"
cp cypher/fuzz/seeds/* "$corpus"/

cd cypher
cargo +nightly fuzz run "$target" "fuzz/corpus/$target" -- \
  -max_total_time="$seconds" -dict=fuzz/cypher.dict -max_len=4096
