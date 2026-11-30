#!/bin/sh
# Host preflight, then the capture compose file alone.
# This script does not start api, worker, admin, user, or postgres.
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
"$root/scripts/clob-capture-hdd-check.sh"
docker compose -f "$root/docker-compose.capture.yml" up -d --no-deps clob-capture
