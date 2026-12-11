#!/usr/bin/env bash
# Compare running backend containers' OCI config digest to POM_BACKEND_IMAGE_CONFIG_DIGEST.
#
# On containerd image store, docker inspect .Image is the registry manifest digest.
# Always resolve the OCI config digest via resolve-image-config-digest.sh.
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

EXPECTED="${POM_BACKEND_IMAGE_CONFIG_DIGEST:-${POM_BACKEND_IMAGE_DIGEST:-}}"
[[ -n "$EXPECTED" ]] || fail "POM_BACKEND_IMAGE_CONFIG_DIGEST (or POM_BACKEND_IMAGE_DIGEST) unset in $ENV_FILE"

command -v docker >/dev/null || fail "docker not found"
RESOLVE="${ROOT}/scripts/deploy/resolve-image-config-digest.sh"
[[ -x "$RESOLVE" || -f "$RESOLVE" ]] || fail "missing $RESOLVE"

config_digest_of() {
  local ref="$1"
  bash "$RESOLVE" "$ref"
}

check_container() {
  local name="$1"
  if ! docker ps -a --format '{{.Names}}' | grep -qx "$name"; then
    echo "verify-backend-fleet-digest: skip $name (not present)"
    return 0
  fi
  local image_id got
  image_id="$(docker inspect "$name" --format '{{.Image}}')"
  got="$(config_digest_of "$image_id")"
  if [[ "$got" != "$EXPECTED" ]]; then
    fail "container $name config digest $got (image id $image_id) != expected $EXPECTED"
  fi
  echo "verify-backend-fleet-digest: OK $name $got"
}

discover_service() {
  local project="$1" service="$2"
  docker ps -a --filter "label=com.docker.compose.project=${project}" \
    --filter "label=com.docker.compose.service=${service}" \
    --format '{{.Names}}' | head -n 1
}

NAMES=()
if [[ -n "${FLEET_CONTAINERS:-}" ]]; then
  IFS=',' read -r -a NAMES <<<"$FLEET_CONTAINERS"
else
  PROJECT="${POM_COMPOSE_PROJECT:-${COMPOSE_PROJECT_NAME:-}}"
  PREFIX="${CONTAINER_PREFIX:-pom-market}"
  if [[ -n "$PROJECT" ]]; then
    for svc in api worker historical-replay-worker migrate; do
      n="$(discover_service "$PROJECT" "$svc" || true)"
      [[ -n "$n" ]] && NAMES+=("$n")
    done
  else
    NAMES+=("${PREFIX}-api-1" "${PREFIX}-worker-1" "${PREFIX}-migrate-1")
  fi
  # FLEET_INCLUDE_CAPTURE=0: the deploy did not recreate clob-capture, so it may still run
  # the previous digest until its next supervised start.
  if [[ "${FLEET_INCLUDE_CAPTURE:-1}" == "1" ]]; then
    cap="$(discover_service "${CAPTURE_PROJECT:-pom-market-capture}" "clob-capture" || true)"
    if [[ -z "$cap" ]]; then
      cap="pom-market-capture-clob-capture-1"
    fi
    NAMES+=("$cap")
  else
    echo "verify-backend-fleet-digest: clob-capture excluded (not recreated by this deploy)"
  fi
fi

found=0
for name in "${NAMES[@]}"; do
  name="${name#"${name%%[![:space:]]*}"}"
  name="${name%"${name##*[![:space:]]}"}"
  [[ -n "$name" ]] || continue
  check_container "$name"
  found=$((found + 1))
done

[[ "$found" -ge 3 ]] || fail "expected at least 3 backend containers (api/worker/replay-worker/migrate/capture), found $found"
echo "verify-backend-fleet-digest: fleet config digest matches ${EXPECTED}"
