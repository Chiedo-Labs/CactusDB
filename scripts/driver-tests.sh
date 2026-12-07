#!/usr/bin/env bash
# Runs the official Neo4j drivers against a freshly started CactusDB server (plain and TLS).
#
#   scripts/driver-tests.sh [path/to/cactusdb]      (default: target/debug/cactusdb)
#
# Needs python3 (with venv + pip), node/npm and openssl. Java and Go drivers are covered by the
# CI matrix (.github/workflows/drivers.yml). Set DRIVERS="python js" to choose.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="${1:-target/debug/cactusdb}"
DRIVERS="${DRIVERS:-python js}"
WORK="$(mktemp -d)"
trap 'kill "${PIDS[@]:-}" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$WORK"' EXIT
PIDS=()

echo "admin-password" | "$BIN" user add admin --role admin --password-stdin --data-dir "$WORK/data" >/dev/null
echo "reader-password" | "$BIN" user add reader --role read-only --password-stdin --data-dir "$WORK/data" >/dev/null

# a private CA and a server certificate for localhost
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=cactusdb-test-ca" \
  -keyout "$WORK/ca.key" -out "$WORK/ca.pem" -addext "basicConstraints=critical,CA:TRUE" >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout "$WORK/server.key" -out "$WORK/server.csr" >/dev/null 2>&1
printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n' > "$WORK/ext.cnf"
openssl x509 -req -in "$WORK/server.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" -CAcreateserial \
  -days 2 -extfile "$WORK/ext.cnf" -out "$WORK/server.pem" >/dev/null 2>&1

RUST_LOG=warn "$BIN" serve --data-dir "$WORK/data" \
  --set 'server.bolt_listen="127.0.0.1:17687"' --set 'ops.listen=""' &
PIDS+=($!)
RUST_LOG=warn "$BIN" serve --data-dir "$WORK/data-tls" --set "auth.users_file=\"$WORK/data/users.json\"" \
  --set 'server.bolt_listen="127.0.0.1:17688"' --set 'ops.listen=""' \
  --set 'tls.mode="required"' --set "tls.cert_file=\"$WORK/server.pem\"" --set "tls.key_file=\"$WORK/server.key\"" &
PIDS+=($!)
for p in 17687 17688; do
  for _ in $(seq 100); do (echo > "/dev/tcp/127.0.0.1/$p") 2>/dev/null && break; sleep 0.1; done
done

for d in $DRIVERS; do
  case "$d" in
    python)
      python3 -m venv "$WORK/venv" && "$WORK/venv/bin/pip" install -q -r server/tests/drivers/python/requirements.txt
      echo "== python driver, plain Bolt"; "$WORK/venv/bin/python" server/tests/drivers/python/driver_check.py 127.0.0.1:17687 admin-password
      echo "== python driver, TLS";        "$WORK/venv/bin/python" server/tests/drivers/python/driver_check.py localhost:17688 admin-password --ca-file "$WORK/ca.pem"
      ;;
    js)
      (cd server/tests/drivers/js && npm install --silent --no-audit --no-fund)
      echo "== javascript driver"; node server/tests/drivers/js/driver_check.mjs 127.0.0.1:17687 admin-password
      ;;
    *) echo "unknown driver $d" >&2; exit 2 ;;
  esac
done
echo "driver tests passed"
