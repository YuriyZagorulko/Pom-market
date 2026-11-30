#!/bin/sh
# Stop only the capture container. This does not stop api, worker, postgres, or GDSM.
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
docker compose -f "$root/docker-compose.capture.yml" stop clob-capture
