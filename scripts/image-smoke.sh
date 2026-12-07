#!/usr/bin/env bash
# Smoke-tests the container images the way a user meets them. Needs Docker.
#
#   scripts/image-smoke.sh cactusdb/cactusdb            # the production image
#   scripts/image-smoke.sh cactusdb/cactusdb:dev dev    # the development image
#
# Production profile: the binary is the full-speed build; the bare `docker run -p 7687:7687`
# starts; it prints a fingerprint and a generated admin password; plain-text and unauthenticated
# clients are refused; the credentials from the log work over TLS; a graph can be created.
# Dev profile: no credentials needed, plain text works, a graph is created on first use.
set -euo pipefail
image="${1:?usage: image-smoke.sh IMAGE [dev]}"
profile="${2:-production}"
name="cactusdb-smoke-$$"
cleanup() { docker rm -f "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

fail() { echo "image smoke test FAILED: $*" >&2; docker logs "$name" 2>&1 | tail -40 >&2 || true; exit 1; }
shell() { docker exec -i "$name" cactusdb shell "$@"; }
# with the generated admin password, passed through the environment (stdin carries the statements)
shell_pw() { docker exec -i -e CACTUSDB_PASSWORD="$pw" "$name" cactusdb shell --password-env CACTUSDB_PASSWORD "$@"; }

echo "== build info"
info="$(docker run --rm --entrypoint cactusdb "$image" build-info)"
echo "$info"
grep -qx 'graphblas_kernels: full' <<<"$info" || fail "the image binary does not use the full GraphBLAS kernels"
grep -qx 'openmp: on' <<<"$info" || fail "the image binary was built without OpenMP"

echo "== the documented command: docker run --rm -p 7687:7687 $image"
docker run -d --rm --name "$name" -p 127.0.0.1:7687:7687 "$image" >/dev/null
for _ in $(seq 1 60); do
  [ "$(docker inspect -f '{{.State.Health.Status}}' "$name" 2>/dev/null || true)" = healthy ] && break
  sleep 1
done
[ "$(docker inspect -f '{{.State.Health.Status}}' "$name")" = healthy ] || fail "the container never became healthy"

if [ "$profile" = dev ]; then
  docker logs "$name" 2>&1 | grep -q 'DEVELOPMENT MODE' || fail "no development-mode warning in the log"
  out="$(printf 'CREATE GRAPH scratch;\nRETURN 1 AS one;\n' | shell --uri bolt://127.0.0.1:7687)" \
    || fail "unauthenticated plain-text access should work in dev mode"
  grep -q one <<<"$out" || fail "unexpected output: $out"
  # auto-create: naming a graph is enough
  printf 'CREATE (:N);\nMATCH (n) RETURN count(n) AS c;\n' | shell --uri bolt://127.0.0.1:7687 --graph fresh >/dev/null \
    || fail "a graph should be created on first use in dev mode"
  echo "dev image OK"
  exit 0
fi

logs="$(docker logs "$name" 2>&1 | sed 's/\x1b\[[0-9;]*m//g')"
fp="$(grep -Eo '([0-9A-F]{2}:){31}[0-9A-F]{2}' <<<"$logs" | head -1)"
# the banner: "Created the administrator `admin` with the generated password:", a blank line, the password
pw="$(sed -n '/^Created the administrator/{n;n;s/^ *//;p;q;}' <<<"$logs")"
[ -n "$fp" ] || fail "no certificate fingerprint in the log"
[ -n "$pw" ] || fail "no generated admin password in the log"

echo "== secure by default"
if shell --uri bolt://127.0.0.1:7687 </dev/null >/dev/null 2>&1; then fail "plain-text access must be refused"; fi
if printf 'RETURN 1;\n' | shell --uri bolt+ssc://127.0.0.1:7687 >/dev/null 2>&1; then fail "unauthenticated access must be refused"; fi
bad="$(printf '0000000000000000000000000000000000000000000000000000000000000000' | sed 's/../&:/g;s/:$//')"
if printf 'RETURN 1;\n' | shell_pw --uri bolt+s://127.0.0.1:7687 --tls-fingerprint "$bad" -u admin >/dev/null 2>&1; then
  fail "a wrong certificate fingerprint must be refused"
fi

echo "== the log's credentials work over TLS, pinned to the logged fingerprint"
out="$(printf 'CREATE GRAPH social;\nSHOW GRAPHS;\n' | shell_pw --uri bolt+s://127.0.0.1:7687 --tls-fingerprint "$fp" -u admin)" \
  || fail "the credentials from the log did not work"
grep -q social <<<"$out" || fail "CREATE GRAPH / SHOW GRAPHS output: $out"
echo "production image OK"
