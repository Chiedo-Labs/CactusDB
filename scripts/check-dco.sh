#!/usr/bin/env bash
# Verify that every non-merge commit in a range carries a "Signed-off-by:" trailer (the DCO).
# Usage: scripts/check-dco.sh <base-ref> [head-ref]   (head defaults to HEAD)
set -euo pipefail

base="${1:?usage: check-dco.sh <base-ref> [head-ref]}"
head="${2:-HEAD}"
missing=0

for sha in $(git rev-list --no-merges "$base..$head"); do
  if ! git show -s --format=%B "$sha" | grep -qE '^Signed-off-by: .+ <.+@.+>$'; then
    echo "missing Signed-off-by: $(git show -s --format='%h %s' "$sha")"
    missing=1
  fi
done

if [ "$missing" -ne 0 ]; then
  echo
  echo "Every commit needs a DCO sign-off. Add it with 'git commit -s'"
  echo "or fix existing commits with 'git rebase --signoff $base'. See CONTRIBUTING.md."
  exit 1
fi
echo "DCO sign-off present on all commits in $base..$head"
