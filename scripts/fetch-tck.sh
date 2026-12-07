#!/usr/bin/env bash
# Fetch the pinned openCypher TCK feature files into tck/features (git-ignored).
set -euo pipefail

# Pinned: openCypher main on 2026-03-20.
OPENCYPHER_COMMIT="677cbafabb8c3c5eed458fd3b1ec0daec8d67d23"
SRC="third_party/openCypher"
DEST="tck/features"

mkdir -p "$SRC"
git -C "$SRC" init -q
git -C "$SRC" remote remove origin 2>/dev/null || true
git -C "$SRC" remote add origin https://github.com/opencypher/openCypher.git
git -C "$SRC" fetch -q --depth 1 origin "$OPENCYPHER_COMMIT"
git -C "$SRC" checkout -q FETCH_HEAD

rm -rf "$DEST"
mkdir -p "$DEST"
cp -R "$SRC/tck/features/." "$DEST/"
echo "TCK $(git -C "$SRC" rev-parse HEAD): $(find "$DEST" -name '*.feature' | wc -l | tr -d ' ') feature files in $DEST"
