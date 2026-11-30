#!/bin/sh
# Host preflight, then the capture compose file alone.
# This script does not start api, worker, admin, user, or postgres.
# Capture does not auto-start with docker-compose.prod.yml (restart: no on capture compose).
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
"$root/scripts/clob-capture-preflight.sh"
echo "== starting clob-capture container =="
docker compose -f "$root/docker-compose.capture.yml" up -d --no-deps clob-capture