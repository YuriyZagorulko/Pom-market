#!/bin/sh
# Host preflight, then the capture compose file alone.
# This script does not start api, worker, admin, user, or postgres.
# Capture does not auto-start with docker-compose.prod.yml (restart: no on capture compose).
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
"$root/scripts/clob-capture-preflight.sh"
env_image() {
  [ -f "$root/.env" ] || return 0
  grep -E "^[[:space:]]*$1=" "$root/.env" | tail -n 1 | cut -d= -f2- | tr -d '"' | tr -d "'" |
    sed 's/^[[:space:]]*//;s/[[:space:]]*$//'
}
# The capture pin (POM_CAPTURE_IMAGE) wins; without one capture follows POM_BACKEND_IMAGE.
image=$(env_image POM_CAPTURE_IMAGE)
[ -n "$image" ] || image=${POM_CAPTURE_IMAGE:-}
[ -n "$image" ] || image=$(env_image POM_BACKEND_IMAGE)
[ -n "$image" ] || image=${POM_BACKEND_IMAGE:-}
if [ -z "$image" ]; then
  echo "POM_CAPTURE_IMAGE or POM_BACKEND_IMAGE is required in $root/.env or the environment" >&2
  echo "capture is started with --no-build --pull never and will not build or pull an image" >&2
  exit 1
fi
POM_CAPTURE_IMAGE=$image
POM_BACKEND_IMAGE=${POM_BACKEND_IMAGE:-$image}
export POM_CAPTURE_IMAGE POM_BACKEND_IMAGE
echo "== starting clob-capture container ($POM_CAPTURE_IMAGE) =="
docker compose --project-directory "$root" --env-file "$root/.env" \
  -f "$root/docker-compose.capture.yml" \
  up -d --no-deps --no-build --pull never clob-capture