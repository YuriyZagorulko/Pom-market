#!/usr/bin/env bash
# Keep the Coolify application's stored compose release-ready.
#
# The production compose project is a Coolify application. Coolify regenerates its
# docker-compose.yaml from docker_compose_raw on every Deploy; that raw still carries build:
# blocks and the mutable pom-market-<app>:prod frontend tags from 2026-12-12. A Coolify
# Deploy would therefore rebuild services from Git. This script removes the build blocks,
# points admin/user at the release CI images through ${POM_ADMIN_IMAGE}/${POM_USER_IMAGE},
# adds pull_policy: never, and (when configured) adds the extra public hostname labels.
#
# Usage: coolify-compose-sync.sh check|apply BACKEND_IMAGE_ENV
#   check  read-only: reads the application and reports whether the stored compose needs sync.
#   apply  PATCHes docker_compose_raw, then reads it back and fails unless it matches.
#
# Required env: COOLIFY_APP_UUID, COOLIFY_API_URL, COOLIFY_API_TOKEN_FILE (as coolify-env-sync).
# Optional: COOLIFY_COMPOSE_BACKUP_DIR (defaults to a temp dir), COOLIFY_COMPOSE_ENV_FILE and
# COOLIFY_COMPOSE_DIR to validate the patched compose before PATCH, POM_MARKET_DOMAIN.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fail() {
  echo "coolify-compose-sync: $*" >&2
  exit 1
}

MODE="${1:-}"
RELEASE_ENV="${2:-}"
[[ "$MODE" == check || "$MODE" == apply ]] || fail "usage: coolify-compose-sync.sh check|apply BACKEND_IMAGE_ENV"
[[ -f "$RELEASE_ENV" ]] || fail "missing release env ${RELEASE_ENV:-<unset>}"

COOLIFY_APP_UUID="${COOLIFY_APP_UUID:-}"
COOLIFY_API_URL="${COOLIFY_API_URL:-}"
COOLIFY_API_TOKEN_FILE="${COOLIFY_API_TOKEN_FILE:-}"
CURL_BIN="${COOLIFY_CURL:-curl}"
[[ "$COOLIFY_APP_UUID" =~ ^[A-Za-z0-9_-]+$ ]] || fail "COOLIFY_APP_UUID missing or invalid"
[[ "$COOLIFY_API_URL" =~ ^https?://[^[:space:]]+$ ]] || fail "COOLIFY_API_URL missing"
COOLIFY_API_URL="${COOLIFY_API_URL%/}"
[[ -n "$COOLIFY_API_TOKEN_FILE" && -f "$COOLIFY_API_TOKEN_FILE" && -r "$COOLIFY_API_TOKEN_FILE" && -s "$COOLIFY_API_TOKEN_FILE" ]] \
  || fail "COOLIFY_API_TOKEN_FILE missing, unreadable or empty"
perm="$(stat -c '%a' "$COOLIFY_API_TOKEN_FILE")"
[[ "$perm" == 600 || $perm == 400 ]] || fail "COOLIFY_API_TOKEN_FILE must be mode 0600 or 0400"
[[ "$(stat -c '%u' "$COOLIFY_API_TOKEN_FILE")" == "$(id -u)" ]] || fail "COOLIFY_API_TOKEN_FILE must be owned by $(id -un)"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
chmod 700 "$WORK"

coolify_curl() {
  local out="$1"
  shift
  {
    printf 'header = "Authorization: Bearer '
    tr -d '\r\n"\\' <"$COOLIFY_API_TOKEN_FILE"
    printf '"\n'
  } | "$CURL_BIN" --config - -sS --max-time 30 -o "$out" -w '%{http_code}' \
    -H 'Accept: application/json' "$@"
}

APP_URL="${COOLIFY_API_URL}/api/v1/applications/${COOLIFY_APP_UUID}"

# Read one field of the application without storing the application record: that record
# carries webhook secrets (manual_webhook_secret_*). Only the compose raw or the domains
# field is written, and neither contains a credential.
get_field() {
  local field="$1" out="$2" code
  code="$({
    printf 'header = "Authorization: Bearer '
    tr -d '\r\n"\\' <"$COOLIFY_API_TOKEN_FILE"
    printf '"\n'
  } | "$CURL_BIN" --config - -sS --max-time 30 -H 'Accept: application/json' \
      -w '\n%{http_code}' "$APP_URL" \
    | python3 "${HERE}/coolify-field.py" "$field" "$out"
  )"
  echo "$code"
}

code="$(get_field docker_compose_raw "$WORK/raw.yaml")" || fail "Coolify API not reachable at ${COOLIFY_API_URL}"
[[ "$code" == "200" ]] || fail "GET applications/${COOLIFY_APP_UUID} returned HTTP ${code}"
[[ -s "$WORK/raw.yaml" ]] || fail "Coolify returned an empty docker_compose_raw"
python3 "${HERE}/release-compose-patch.py" "$WORK/raw.yaml" "$WORK/patched.yaml" \
  --app-uuid "$COOLIFY_APP_UUID" --market-domain "${POM_MARKET_DOMAIN:-}" \
  || fail "cannot patch the stored compose"

if cmp -s "$WORK/raw.yaml" "$WORK/patched.yaml"; then
  echo "coolify-compose-sync: stored compose is already release-ready (no build:, CI frontend images, pull_policy never)"
  exit 0
fi

if [[ "$MODE" == check ]]; then
  echo "coolify-compose-sync: stored compose needs sync (build: blocks and/or mutable frontend tags); apply runs after verification"
  exit 0
fi

# Validate before PATCH: a broken compose must not be stored.
if [[ -n "${COOLIFY_COMPOSE_ENV_FILE:-}" ]]; then
  [[ -f "$COOLIFY_COMPOSE_ENV_FILE" ]] || fail "COOLIFY_COMPOSE_ENV_FILE not readable"
  project_dir="${COOLIFY_COMPOSE_DIR:-$(dirname "$COOLIFY_COMPOSE_ENV_FILE")}"
  docker compose --project-directory "$project_dir" -f "$WORK/patched.yaml" \
    --env-file "$COOLIFY_COMPOSE_ENV_FILE" config -q \
    || fail "patched compose does not validate with docker compose config"
fi

BACKUP_DIR="${COOLIFY_COMPOSE_BACKUP_DIR:-$WORK}"
mkdir -p "$BACKUP_DIR"
cp "$WORK/raw.yaml" "$BACKUP_DIR/coolify-compose.raw.before.yaml"
chmod 600 "$BACKUP_DIR/coolify-compose.raw.before.yaml"
echo "coolify-compose-sync: previous docker_compose_raw saved to ${BACKUP_DIR}/coolify-compose.raw.before.yaml"

# The Coolify API's PATCH /applications/{uuid} does not accept docker_compose_raw (only
# docker_compose_domains and settings fields). The application model does; use Coolify's own
# code through tinker, with the patched file copied into its container, then read back through
# the API. The previous raw is in the snapshot for restore.
COOLIFY_CONTAINER="${COOLIFY_CONTAINER:-coolify}"
docker cp "$WORK/patched.yaml" "${COOLIFY_CONTAINER}:/tmp/pom-compose-release.yaml" \
  || fail "cannot copy the patched compose into the ${COOLIFY_CONTAINER} container"
tinker_rc=0
docker exec "$COOLIFY_CONTAINER" php artisan tinker --execute="\$app=App\\Models\\Application::where('uuid','${COOLIFY_APP_UUID}')->firstOrFail(); \$app->docker_compose_raw=file_get_contents('/tmp/pom-compose-release.yaml'); \$app->save(); echo 'compose-updated';" \
  || tinker_rc=$?
docker exec "$COOLIFY_CONTAINER" rm -f /tmp/pom-compose-release.yaml >/dev/null 2>&1 || true
[[ "$tinker_rc" == "0" ]] || fail "Coolify model update failed (exit ${tinker_rc})"

code="$(get_field docker_compose_raw "$WORK/after.yaml")" || fail "Coolify API not reachable after the model update"
[[ "$code" == "200" ]] || fail "GET applications/${COOLIFY_APP_UUID} after the model update returned HTTP ${code}"
[[ -s "$WORK/after.yaml" ]] || fail "Coolify returned an empty docker_compose_raw after the model update"
if ! python3 - "$WORK/patched.yaml" "$WORK/after.yaml" <<'PY'
import sys
a = open(sys.argv[1], encoding="utf-8").read().rstrip() + "\n"
b = open(sys.argv[2], encoding="utf-8").read().rstrip() + "\n"
sys.exit(0 if a == b else 1)
PY
then
  diff -u "$WORK/patched.yaml" "$WORK/after.yaml" | head -n 40 >&2 || true
  fail "Coolify stored compose still differs after the model update"
fi
echo "coolify-compose-sync: apply OK (applications/${COOLIFY_APP_UUID} compose is release-ready, no build:)"
