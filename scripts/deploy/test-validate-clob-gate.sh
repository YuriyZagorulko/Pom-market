#!/usr/bin/env bash
# Gate tests for validate-clob-compose.sh (valid prod + synthetic invalid configs). Read-only.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

ENV_FILE="${ENV_FILE:-.env.production.example}"
export ENV_FILE

failures=0

expect_ok() {
  local file=$1
  if ! COMPOSE_FILE="$file" bash "$ROOT/scripts/deploy/validate-clob-compose.sh"; then
    echo "test-validate-clob-gate: expected OK for $file" >&2
    failures=$((failures + 1))
  fi
}

expect_fail() {
  local file=$1
  local label=$2
  if COMPOSE_FILE="$file" bash "$ROOT/scripts/deploy/validate-clob-compose.sh" 2>/dev/null; then
    echo "test-validate-clob-gate: expected FAIL for $label ($file)" >&2
    failures=$((failures + 1))
  else
    echo "test-validate-clob-gate: rejected $label (expected)"
  fi
}

tmpdir=$(mktemp -d)
trap 'rm -rf "$tmpdir"' EXIT

expect_ok "docker-compose.prod.yml"

# Invalid: mount guard disabled
sed 's/CLOB_CAPTURE_MOUNT_GUARD: "1"/CLOB_CAPTURE_MOUNT_GUARD: "0"/' docker-compose.prod.yml >"$tmpdir/no-guard.yml"
expect_fail "$tmpdir/no-guard.yml" "mount guard off"

# Invalid: writable parquet bind
sed '0,/read_only: true/s/read_only: true/read_only: false/' docker-compose.prod.yml >"$tmpdir/rw-data.yml"
expect_fail "$tmpdir/rw-data.yml" "writable market_capture"

# Invalid: capture service in trading stack (minimal stub)
cat >"$tmpdir/capture-in-prod.yml" <<'EOF'
name: pom-market-bad
services:
  api:
    image: nginx:alpine
    environment:
      CLOB_CAPTURE_DATA_DIR: /data/market_capture
      CLOB_CAPTURE_MOUNT_GUARD: "1"
      CLOB_CAPTURE_CATALOG_READ_ONLY: "1"
      CLOB_CAPTURE_DISK_UUID: 2074496e-f50e-431a-a74d-1abe609ee656
    volumes:
      - type: bind
        source: /mnt/pommarket-clob/market_capture
        target: /data/market_capture
        read_only: true
        bind:
          create_host_path: false
      - type: bind
        source: /dev/disk/by-uuid
        target: /dev/disk/by-uuid
        read_only: true
  clob-capture:
    image: nginx:alpine
EOF
expect_fail "$tmpdir/capture-in-prod.yml" "clob-capture in prod compose"

# Invalid: catalog not read-only mode
sed 's/CLOB_CAPTURE_CATALOG_READ_ONLY: "1"/CLOB_CAPTURE_CATALOG_READ_ONLY: "0"/' docker-compose.prod.yml >"$tmpdir/no-catalog-ro.yml"
expect_fail "$tmpdir/no-catalog-ro.yml" "catalog read-only off"

# Invalid: worker missing capture RO mount (strip worker volumes only)
awk '
  /^  worker:/ { in_worker=1 }
  in_worker && /^  [a-z]/ && !/^  worker:/ { in_worker=0 }
  in_worker && /^    volumes:/ { skip=1; next }
  skip && /^    [a-z]/ { skip=0 }
  skip { next }
  { print }
' docker-compose.prod.yml >"$tmpdir/worker-no-capture.yml"
expect_fail "$tmpdir/worker-no-capture.yml" "worker missing capture mount"

if [[ "$failures" -gt 0 ]]; then
  echo "test-validate-clob-gate: $failures failure(s)" >&2
  exit 1
fi

echo "test-validate-clob-gate: OK"