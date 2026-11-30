#!/bin/sh
# Read-only capture status. This script does not start capture and does not create directories.
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
"$root/scripts/clob-capture-hdd-check.sh"
echo "--- container ---"
docker compose -f "$root/docker-compose.capture.yml" ps clob-capture || true
echo "--- health ---"
curl -sS http://127.0.0.1:4321/health || true
echo
