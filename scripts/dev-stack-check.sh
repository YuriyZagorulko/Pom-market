#!/usr/bin/env bash
# Verifies the running compose project uses dev overlay (not stale production images).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

fail=0

check_svc() {
  local svc="$1"
  local want_image_substr="$2"
  local want_cmd_substr="$3"
  local cid
  cid="$(docker compose -f docker-compose.yml -f docker-compose.dev.yml ps -q "$svc" 2>/dev/null || true)"
  if [ -z "$cid" ]; then
    echo "CHECK $svc: not running"
    fail=1
    return
  fi
  local image cmd
  image="$(docker inspect "$cid" --format '{{.Config.Image}}')"
  cmd="$(docker inspect "$cid" --format '{{json .Config.Cmd}}')"
  if [[ "$image" != *"$want_image_substr"* ]]; then
    echo "CHECK $svc: image '$image' (expected *$want_image_substr*)"
    fail=1
  elif [[ "$cmd" != *"$want_cmd_substr"* ]]; then
    echo "CHECK $svc: cmd $cmd (expected *$want_cmd_substr*)"
    fail=1
  else
    echo "CHECK $svc: ok ($image)"
  fi
}

check_svc api pom-market-api-dev dev-api-watch
check_svc worker pom-market-worker-dev dev-worker-watch
check_svc admin pom-market-admin-dev dev
check_svc user pom-market-user-dev dev

admin_mounts="$(docker compose -f docker-compose.yml -f docker-compose.dev.yml ps -q admin 2>/dev/null | xargs -r docker inspect --format '{{range .Mounts}}{{.Source}} {{end}}' 2>/dev/null || true)"
if [ -n "$admin_mounts" ] && [[ "$admin_mounts" != *"apps/admin"* ]]; then
  echo "CHECK admin: missing bind mount for apps/admin (running production image without source mount?)"
  fail=1
fi

if [ "$fail" -eq 0 ]; then
  echo "Dev stack checks passed."
else
  echo "Dev stack checks FAILED — run: make dev"
  exit 1
fi