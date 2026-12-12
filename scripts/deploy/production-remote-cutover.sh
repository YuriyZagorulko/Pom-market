#!/usr/bin/env bash
# Production cutover on the VPS/capture host. Run as a user in the docker group.
# Requires: BACKEND_IMAGE_ENV (from CI), POM_DEPLOY_ROOT (git checkout with compose files).
#
# Coolify: never recreate postgres/admin/user. Only migrate/api/worker --no-deps
# against the existing compose project. Optional host file:
#   $HOME/.config/pommarket/production-cutover.env
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

fail() {
  echo "production-remote-cutover: $*" >&2
  exit 1
}

production_remote_cutover_main() {
  # shellcheck disable=SC1091
  source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"
  pom_deploy_lock_assert_held || fail "cutover requires deployment flock on FD 9"

HOST_CUTOVER_ENV="${HOST_CUTOVER_ENV:-$HOME/.config/pommarket/production-cutover.env}"
if [[ -f "$HOST_CUTOVER_ENV" ]]; then
  # shellcheck disable=SC1090
  set -a
  source "$HOST_CUTOVER_ENV"
  set +a
  echo "production-remote-cutover: loaded $HOST_CUTOVER_ENV"
fi

BACKEND_IMAGE_ENV="${BACKEND_IMAGE_ENV:?set BACKEND_IMAGE_ENV to backend-image.env from CI}"
POM_DEPLOY_ROOT="${POM_DEPLOY_ROOT:?set POM_DEPLOY_ROOT to repo path on this host}"
COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.prod.yml}"
ENV_FILE="${ENV_FILE:-.env}"
CAPTURE_COMPOSE="${CAPTURE_COMPOSE:-docker-compose.capture.yml}"
CAPTURE_PROJECT="${CAPTURE_PROJECT:-pom-market-capture}"
SKIP_BACKUP="${SKIP_BACKUP:-0}"
SKIP_MIGRATE="${SKIP_MIGRATE:-0}"
# Capture is not part of a backend release by default. Set RECREATE_CAPTURE=1 only for an
# approved capture release; otherwise the running clob-capture container must stay untouched.
RECREATE_CAPTURE="${RECREATE_CAPTURE:-0}"
COOLIFY_APP_UUID="${COOLIFY_APP_UUID:-}"
COMPOSE_PROJECT_NAME="${COMPOSE_PROJECT_NAME:-${POM_COMPOSE_PROJECT:-}}"
API_HEALTH_URL="${API_HEALTH_URL:-https://pommarket-api.pomvix.com/health}"

[[ -f "$BACKEND_IMAGE_ENV" ]] || fail "missing $BACKEND_IMAGE_ENV"
[[ -d "$POM_DEPLOY_ROOT" ]] || fail "missing deploy root $POM_DEPLOY_ROOT"

cd "$POM_DEPLOY_ROOT"

# shellcheck disable=SC1090
source "$BACKEND_IMAGE_ENV"

EXPECTED_GIT_SHA_FULL="${EXPECTED_GIT_SHA_FULL:-${POM_GIT_SHA_FULL:-}}"
if [[ -n "$EXPECTED_GIT_SHA_FULL" ]]; then
  got_head="$(git rev-parse HEAD 2>/dev/null || true)"
  if [[ "$got_head" != "$EXPECTED_GIT_SHA_FULL" ]]; then
    fail "deploy root at ${got_head:-unknown} expected release ${EXPECTED_GIT_SHA_FULL} (run sync-production-deploy-root.sh first)"
  fi
  echo "production-remote-cutover: deploy root commit ${EXPECTED_GIT_SHA_FULL}"
fi

SNAP="${POM_DEPLOY_SNAPSHOT_DIR:-$HOME/pom-deploy-snapshots}/$(date -u +%Y%m%dT%H%MZ)"
mkdir -p "$SNAP"
{
  echo "cutover_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "git_sha=${POM_GIT_SHA_FULL:-}"
  echo "config_digest=${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}"
  echo "manifest_digest=${POM_REGISTRY_MANIFEST_DIGEST:-}"
} >"$SNAP/release.txt"

for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture' || true); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >>"$SNAP/containers-before.txt"
done

# Container id + image of clob-capture ("" when absent), to prove a deploy left it alone.
capture_identity() {
  local name
  name="$(docker ps -a --filter "label=com.docker.compose.project=${CAPTURE_PROJECT}" \
    --filter "label=com.docker.compose.service=clob-capture" --format '{{.Names}}' | head -n 1)"
  [[ -n "$name" ]] || return 0
  docker inspect "$name" --format '{{.Id}} {{.Image}}'
}
CAPTURE_BEFORE="$(capture_identity)"
echo "capture_before=${CAPTURE_BEFORE:-absent} recreate_capture=${RECREATE_CAPTURE}" >>"$SNAP/release.txt"

merge_pom_env() {
  local src="$1" dst="$2"
  [[ -f "$dst" ]] || touch "$dst"
  python3 - "$src" "$dst" <<'PY'
import pathlib, sys
src, dst = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
updates = {}
for line in src.read_text().splitlines():
    line = line.strip()
    if not line or line.startswith("#") or "=" not in line:
        continue
    k, v = line.split("=", 1)
    if k.startswith("POM_"):
        updates[k] = v
if not updates:
    raise SystemExit("production-remote-cutover: no POM_* in backend-image.env")
lines = dst.read_text().splitlines() if dst.exists() else []
out, seen = [], set()
for line in lines:
    if "=" in line and not line.strip().startswith("#"):
        k = line.split("=", 1)[0]
        if k in updates:
            out.append(f"{k}={updates[k]}")
            seen.add(k)
            continue
    out.append(line)
for k, v in updates.items():
    if k not in seen:
        out.append(f"{k}={v}")
dst.write_text("\n".join(out).rstrip() + "\n")
PY
}

merge_pom_env "$BACKEND_IMAGE_ENV" "$ENV_FILE"
echo "production-remote-cutover: merged POM_* into $ENV_FILE"

SUPERVISOR_ENV="${CAPTURE_SUPERVISOR_ENV:-$HOME/.config/pommarket/capture-supervisor.env}"
if [[ -f "$SUPERVISOR_ENV" ]]; then
  merge_pom_env "$BACKEND_IMAGE_ENV" "$SUPERVISOR_ENV"
  echo "production-remote-cutover: merged POM_* into supervisor env"
fi

command -v docker >/dev/null || fail "docker not found"

if [[ -n "${POM_REGISTRY_IMAGE:-}" && -n "${POM_REGISTRY_MANIFEST_DIGEST:-}" ]]; then
  docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" \
    "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
  docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "${POM_BACKEND_IMAGE}"
elif [[ -n "${POM_BACKEND_IMAGE:-}" ]]; then
  docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" "${POM_BACKEND_IMAGE}"
else
  fail "no image reference to pull"
fi

got="$(bash scripts/deploy/resolve-image-config-digest.sh "${POM_BACKEND_IMAGE}")"
if [[ "$got" != "${POM_BACKEND_IMAGE_CONFIG_DIGEST}" ]]; then
  fail "pulled image config $got != expected ${POM_BACKEND_IMAGE_CONFIG_DIGEST}"
fi
echo "production-remote-cutover: image pull OK ${POM_BACKEND_IMAGE} config=${got}"

backup_postgres() {
  local pg
  pg="$(docker ps --filter label=com.docker.compose.service=postgres \
    --filter "label=com.docker.compose.project=${COMPOSE_PROJECT_NAME:-ana3vk9g3iwfgwd9ydvxngan}" \
    --format '{{.Names}}' | head -n 1)"
  [[ -n "$pg" ]] || pg="$(docker ps --format '{{.Names}}' | grep -E '^postgres-ana3vk9g3iwfgwd9ydvxngan-' | head -n 1 || true)"
  [[ -n "$pg" ]] || fail "postgres container not found for backup"
  docker exec "$pg" pg_isready -U pommarket -d pommarket >/dev/null
  docker exec "$pg" pg_dump -U pommarket -d pommarket -Fc --no-owner -f /tmp/pommarket-cutover.dump
  docker cp "$pg:/tmp/pommarket-cutover.dump" "$SNAP/pommarket.dump"
  docker exec "$pg" rm -f /tmp/pommarket-cutover.dump
  docker run --rm -v "$SNAP:/backup:ro" postgres:16-alpine pg_restore -l /backup/pommarket.dump >/dev/null
  echo "production-remote-cutover: postgres backup $SNAP/pommarket.dump"
}

if [[ "$SKIP_BACKUP" != "1" ]]; then
  backup_postgres
fi

compose_backend() {
  local args=()
  if [[ -n "${COMPOSE_PROJECT_NAME:-}" ]]; then
    args+=(-p "$COMPOSE_PROJECT_NAME")
  fi
  args+=(-f "$COMPOSE_FILE" --env-file "$ENV_FILE")
  docker compose "${args[@]}" "$@"
}

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/compose-backend-recovery.sh"

if [[ -n "$COOLIFY_APP_UUID" ]]; then
  COOLIFY_COMPOSE_DIR="${COOLIFY_COMPOSE_DIR:-$SNAP/coolify-compose}"
  mkdir -p "$COOLIFY_COMPOSE_DIR"
  docker cp "coolify:/var/www/html/storage/app/applications/${COOLIFY_APP_UUID}/docker-compose.yaml" \
    "$COOLIFY_COMPOSE_DIR/docker-compose.yaml"
  docker cp "coolify:/var/www/html/storage/app/applications/${COOLIFY_APP_UUID}/.env" \
    "$COOLIFY_COMPOSE_DIR/.env"
  merge_pom_env "$BACKEND_IMAGE_ENV" "$COOLIFY_COMPOSE_DIR/.env"
  COMPOSE_FILE="$COOLIFY_COMPOSE_DIR/docker-compose.yaml"
  ENV_FILE="$COOLIFY_COMPOSE_DIR/.env"
  COMPOSE_PROJECT_NAME="${COMPOSE_PROJECT_NAME:-$COOLIFY_APP_UUID}"
  echo "production-remote-cutover: using Coolify compose project ${COMPOSE_PROJECT_NAME}"
fi

if [[ "$SKIP_MIGRATE" != "1" ]]; then
  run_migrate_with_recovery || fail "migrate failed"
  echo "production-remote-cutover: migrate OK"
fi

recreate_backend_service api
recreate_backend_service worker
recreate_backend_service historical-replay-worker

compose_capture() {
  docker compose -p "$CAPTURE_PROJECT" -f "$CAPTURE_COMPOSE" --env-file "$ENV_FILE" "$@"
}

if [[ "$RECREATE_CAPTURE" == "1" && -f "$CAPTURE_COMPOSE" ]]; then
  recreate_compose_service compose_capture clob-capture || fail "clob-capture recreate failed"
else
  CAPTURE_AFTER="$(capture_identity)"
  if [[ "$CAPTURE_AFTER" != "$CAPTURE_BEFORE" ]]; then
    fail "clob-capture changed during a deploy that does not recreate it (before=${CAPTURE_BEFORE:-absent} after=${CAPTURE_AFTER:-absent})"
  fi
  echo "production-remote-cutover: clob-capture left untouched (${CAPTURE_BEFORE:-absent})"
fi

for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture' || true); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >>"$SNAP/containers-after.txt"
done

export POM_COMPOSE_PROJECT="${COMPOSE_PROJECT_NAME:-}"
export CAPTURE_PROJECT
export API_HEALTH_URL
export ADMIN_HEALTH_URL="${ADMIN_HEALTH_URL:-https://pommarket-admin.pomvix.com/}"
export USER_HEALTH_URL="${USER_HEALTH_URL:-https://pommarket.pomvix.com/health}"
[[ -n "${POM_COMPOSE_PROJECT:-${COMPOSE_PROJECT_NAME:-}}" ]] \
  || fail "COMPOSE_PROJECT_NAME / POM_COMPOSE_PROJECT required for post-deploy verification"
# Capture is only expected on the release digest when this deploy recreated it.
BACKEND_IMAGE_ENV="$BACKEND_IMAGE_ENV" VERIFY_CAPTURE_DIGEST="$RECREATE_CAPTURE" \
  bash scripts/deploy/post-deploy-verify.sh "$BACKEND_IMAGE_ENV"

echo "production-remote-cutover: OK snapshot=$SNAP"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  # shellcheck disable=SC1091
  source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"
  pom_deploy_lock_assert_held || fail "direct cutover requires with-production-deploy-lock.sh exec"
  production_remote_cutover_main
fi
