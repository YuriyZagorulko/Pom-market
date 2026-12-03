#!/usr/bin/env bash
# Compare running container .Image (config digest) to POM_BACKEND_IMAGE_CONFIG_DIGEST in backend-image.env.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "verify-backend-fleet-digest: $*" >&2
  exit 1
}

ENV_FILE="${1:-${ROOT}/.deploy/backend-image.env}"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE (run build-backend-image.sh)"

# shellcheck disable=SC1090
source "$ENV_FILE"

# Running containers expose image config digest (.Image), not registry manifest digest.
EXPECTED="${POM_BACKEND_IMAGE_CONFIG_DIGEST:-${POM_BACKEND_IMAGE_DIGEST:-}}"
[[ -n "$EXPECTED" ]] || fail "POM_BACKEND_IMAGE_CONFIG_DIGEST (or POM_BACKEND_IMAGE_DIGEST) unset in $ENV_FILE"

command -v docker >/dev/null || fail "docker not found"

check_container() {
  local name="$1"
  if ! docker ps -a --format '{{.Names}}' | grep -qx "$name"; then
    echo "verify-backend-fleet-digest: skip $name (not present)"
    return 0
  fi
  local got
  got="$(docker inspect "$name" --format '{{.Image}}')"
  if [[ "$got" != "$EXPECTED" ]]; then
    fail "container $name image $got != expected $EXPECTED"
  fi
  echo "verify-backend-fleet-digest: OK $name"
}

# Default Compose project names (override with CONTAINER_PREFIX).
PREFIX="${CONTAINER_PREFIX:-pom-market}"
check_container "${PREFIX}-api-1"
check_container "${PREFIX}-worker-1"
check_container "${PREFIX}-migrate-1"
check_container "pom-market-capture-clob-capture-1"

echo "verify-backend-fleet-digest: fleet digest matches ${EXPECTED}"