#!/usr/bin/env bash
# Post-deploy health and fleet digest checks (run on VPS or via CI with env overrides).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "post-deploy-verify: $*" >&2
  exit 1
}

retry_until() {
  local label="$1"
  local attempts="$2"
  local sleep_sec="$3"
  shift 3
  local i=1
  while (( i <= attempts )); do
    if "$@"; then
      echo "post-deploy-verify: ${label} OK (attempt ${i}/${attempts})"
      return 0
    fi
    if (( i < attempts )); then
      sleep "$sleep_sec"
    fi
    i=$((i + 1))
  done
  fail "${label} failed after ${attempts} attempts"
}

discover_compose_container() {
  local project="$1" service="$2"
  docker ps -a --filter "label=com.docker.compose.project=${project}" \
    --filter "label=com.docker.compose.service=${service}" \
    --format '{{.Names}}' | head -n 1
}

container_health_status() {
  local name="$1"
  docker inspect "$name" --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' 2>/dev/null \
    || echo "missing"
}

container_running() {
  local name="$1"
  [[ "$(docker inspect "$name" --format '{{.State.Status}}' 2>/dev/null || true)" == "running" ]]
}

container_healthy_or_running() {
  local name="$1"
  local health
  health="$(container_health_status "$name")"
  case "$health" in
    healthy) return 0 ;;
    none)
      container_running "$name"
      ;;
    starting)
      return 1
      ;;
    unhealthy)
      return 1
      ;;
    *)
      return 1
      ;;
  esac
}

verify_postgres_ready() {
  local name="$1"
  docker exec "$name" pg_isready -U pommarket -d pommarket >/dev/null
}

verify_capture_mount_readonly() {
  local name="$1"
  python3 - "$name" <<'PY'
import json, subprocess, sys
name = sys.argv[1]
raw = subprocess.check_output(["docker", "inspect", name, "--format", "{{json .Mounts}}"], text=True)
mounts = json.loads(raw or "[]")
found = False
for m in mounts:
    dest = m.get("Destination") or ""
    if dest.rstrip("/") != "/data/market_capture":
        continue
    found = True
    if m.get("RW") is True:
        raise SystemExit(f"post-deploy-verify: {name} market_capture mount is RW")
    if m.get("Type") != "bind":
        raise SystemExit(f"post-deploy-verify: {name} market_capture not a bind mount")
if not found:
    raise SystemExit(f"post-deploy-verify: {name} missing /data/market_capture mount")
print(f"post-deploy-verify: {name} capture catalog mount read-only OK")
PY
}

ENV_FILE="${1:-${ROOT}/.deploy/backend-image.env}"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE"

# shellcheck disable=SC1090
source "$ENV_FILE"

[[ -n "${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}" ]] || fail "POM_BACKEND_IMAGE_CONFIG_DIGEST unset"
[[ -n "${POM_GIT_SHA_FULL:-}" ]] && echo "post-deploy-verify: release git_sha=${POM_GIT_SHA_FULL}"

COMPOSE_PROJECT="${POM_COMPOSE_PROJECT:-${COMPOSE_PROJECT_NAME:-}}"
[[ -n "$COMPOSE_PROJECT" ]] || fail "POM_COMPOSE_PROJECT / COMPOSE_PROJECT_NAME is required for production verification"

API_HEALTH_URL="${API_HEALTH_URL:-}"
ADMIN_HEALTH_URL="${ADMIN_HEALTH_URL:-}"
USER_HEALTH_URL="${USER_HEALTH_URL:-}"
[[ -n "$API_HEALTH_URL" ]] || fail "API_HEALTH_URL is required"
[[ -n "$ADMIN_HEALTH_URL" ]] || fail "ADMIN_HEALTH_URL is required"
[[ -n "$USER_HEALTH_URL" ]] || fail "USER_HEALTH_URL is required"

POST_DEPLOY_VERIFY_ATTEMPTS="${POST_DEPLOY_VERIFY_ATTEMPTS:-24}"
POST_DEPLOY_VERIFY_INTERVAL_SEC="${POST_DEPLOY_VERIFY_INTERVAL_SEC:-10}"

# 1 (default): clob-capture must run the release digest too. 0: this deploy did not
# recreate capture (production-remote-cutover.sh proved it untouched), so its digest is
# reported, not required.
VERIFY_CAPTURE_DIGEST="${VERIFY_CAPTURE_DIGEST:-1}"

export POM_COMPOSE_PROJECT="$COMPOSE_PROJECT"
FLEET_INCLUDE_CAPTURE="$VERIFY_CAPTURE_DIGEST" \
  bash "${ROOT}/scripts/deploy/verify-backend-fleet-digest.sh" "$ENV_FILE"

if ! command -v curl >/dev/null; then
  fail "curl is required for HTTP post-deploy verification"
fi

api_curl_ok() {
  local body
  body="$(curl -fsS --max-time 15 "$API_HEALTH_URL")" || return 1
  echo "$body" | grep -q '"status"[[:space:]]*:[[:space:]]*"ok"'
}
retry_until "API HTTP health (${API_HEALTH_URL})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  api_curl_ok

api_c="$(discover_compose_container "$COMPOSE_PROJECT" api)"
worker_c="$(discover_compose_container "$COMPOSE_PROJECT" worker)"
replay_c="$(discover_compose_container "$COMPOSE_PROJECT" historical-replay-worker)"
pg_c="$(discover_compose_container "$COMPOSE_PROJECT" postgres)"
admin_c="$(discover_compose_container "$COMPOSE_PROJECT" admin)"
user_c="$(discover_compose_container "$COMPOSE_PROJECT" user)"

[[ -n "$api_c" ]] || fail "api container not found (project=${COMPOSE_PROJECT})"
[[ -n "$worker_c" ]] || fail "worker container not found (project=${COMPOSE_PROJECT})"
[[ -n "$replay_c" ]] || fail "historical-replay-worker container not found (project=${COMPOSE_PROJECT})"
[[ -n "$pg_c" ]] || fail "postgres container not found (project=${COMPOSE_PROJECT})"
[[ -n "$admin_c" ]] || fail "admin container not found (project=${COMPOSE_PROJECT})"
[[ -n "$user_c" ]] || fail "user container not found (project=${COMPOSE_PROJECT})"

echo "post-deploy-verify: containers api=${api_c} worker=${worker_c} postgres=${pg_c} admin=${admin_c} user=${user_c}"

retry_until "api compose health (${api_c})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  container_healthy_or_running "$api_c"

retry_until "worker compose health (${worker_c})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  container_healthy_or_running "$worker_c"

retry_until "historical-replay-worker health (${replay_c})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  container_healthy_or_running "$replay_c"

retry_until "postgres connectivity (${pg_c})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  verify_postgres_ready "$pg_c"

verify_capture_mount_readonly "$worker_c"

retry_until "admin compose health (${admin_c})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  container_healthy_or_running "$admin_c"

retry_until "user compose health (${user_c})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  container_healthy_or_running "$user_c"

retry_until "admin HTTP (${ADMIN_HEALTH_URL})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  curl -fsS --max-time 15 "$ADMIN_HEALTH_URL" >/dev/null

retry_until "user HTTP (${USER_HEALTH_URL})" "$POST_DEPLOY_VERIFY_ATTEMPTS" "$POST_DEPLOY_VERIFY_INTERVAL_SEC" \
  curl -fsS --max-time 15 "$USER_HEALTH_URL" >/dev/null

if [[ -n "${CAPTURE_SUPERVISOR_URL:-}" && -n "${CAPTURE_SUPERVISOR_TOKEN:-}" ]]; then
  if command -v python3 >/dev/null; then
    status="$(curl -fsS --max-time 15 \
      -H "Authorization: Bearer ${CAPTURE_SUPERVISOR_TOKEN}" \
      "${CAPTURE_SUPERVISOR_URL%/}/status")" || fail "capture supervisor /status failed"
    EXPECTED_CAPTURE_DIGEST="$POM_BACKEND_IMAGE_CONFIG_DIGEST" VERIFY_CAPTURE_DIGEST="$VERIFY_CAPTURE_DIGEST" \
      python3 -c '
import json, os, sys
expected = os.environ["EXPECTED_CAPTURE_DIGEST"]
doc = json.load(sys.stdin)
bi = doc.get("backend_image") or {}
if os.environ.get("VERIFY_CAPTURE_DIGEST") != "1":
    running = bi.get("running_container_image") or bi.get("config_digest") or "none"
    print(f"post-deploy-verify: capture not recreated by this release; running image {running}")
    raise SystemExit(0)
if bi.get("digest_mismatch") is True:
    raise SystemExit("post-deploy-verify: capture supervisor digest_mismatch=true")
running = bi.get("running_container_image") or bi.get("config_digest") or ""
if running and running != expected:
    raise SystemExit(f"post-deploy-verify: capture image {running} != expected {expected}")
print("post-deploy-verify: capture supervisor backend_image OK")
' <<<"$status"
  fi
fi

echo "post-deploy-verify: OK fleet digest ${POM_BACKEND_IMAGE_CONFIG_DIGEST}"