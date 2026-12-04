#!/bin/sh
# Host preflight, then the capture compose file alone.
# This script does not start api, worker, admin, user, or postgres.
# Capture does not auto-start with docker-compose.prod.yml (restart: no on capture compose).
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
"$root/scripts/clob-capture-preflight.sh"
if [ -z "${POM_BACKEND_IMAGE:-}" ] && [ -f "$root/.env" ]; then
  image=$(grep -E '^[[:space:]]*POM_BACKEND_IMAGE=' "$root/.env" | tail -n 1 | cut -d= -f2- | tr -d '"' | tr -d "'")
  image=$(printf '%s' "$image" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
  if [ -n "$image" ]; then
    POM_BACKEND_IMAGE=$image
    export POM_BACKEND_IMAGE
  fi
fi
if [ -z "${POM_BACKEND_IMAGE:-}" ]; then
  echo "POM_BACKEND_IMAGE is required in the environment or $root/.env" >&2
  echo "capture is started with --no-build --pull never and will not build or pull an image" >&2
  exit 1
fi
echo "== starting clob-capture container ($POM_BACKEND_IMAGE) =="
docker compose --project-directory "$root" --env-file "$root/.env" \
  -f "$root/docker-compose.capture.yml" \
  up -d --no-deps --no-build --pull never clob-capture