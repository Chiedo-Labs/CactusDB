#!/usr/bin/env bash
# Fuzz the Bolt decoders with cargo-fuzz (nightly Rust).
#
#   scripts/fuzz-server.sh [packstream|message|framing] [seconds]
set -euo pipefail
cd "$(dirname "$0")/../server"
target="${1:-packstream}"
seconds="${2:-600}"
mkdir -p "fuzz/corpus/$target"
cargo +nightly fuzz run "$target" "fuzz/corpus/$target" -- -max_total_time="$seconds" -max_len=4096
