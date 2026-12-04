#!/usr/bin/env bash
# Post-deploy health and fleet digest checks (run on VPS or via CI with env overrides).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "post-deploy-verify: $*" >&2
  exit 1
}

ENV_FILE="${1:-${ROOT}/.deploy/backend-image.env}"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE"

# shellcheck disable=SC1090
source "$ENV_FILE"

[[ -n "${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}" ]] || fail "POM_BACKEND_IMAGE_CONFIG_DIGEST unset"

CONTAINER_PREFIX="${CONTAINER_PREFIX:-pom-market}"
bash "${ROOT}/scripts/deploy/verify-backend-fleet-digest.sh" "$ENV_FILE"

API_HEALTH_URL="${API_HEALTH_URL:-http://127.0.0.1:4321/health}"
if command -v curl >/dev/null; then
  body="$(curl -fsS --max-time 15 "$API_HEALTH_URL")" || fail "API health curl failed: $API_HEALTH_URL"
  echo "$body" | grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' \
    || fail "API health body unexpected: $body"
  echo "post-deploy-verify: API health OK ($API_HEALTH_URL)"
else
  echo "post-deploy-verify: skip API curl (curl not installed)"
fi

if [[ -n "${CAPTURE_SUPERVISOR_URL:-}" && -n "${CAPTURE_SUPERVISOR_TOKEN:-}" ]]; then
  if command -v curl >/dev/null && command -v python3 >/dev/null; then
    status="$(curl -fsS --max-time 15 \
      -H "Authorization: Bearer ${CAPTURE_SUPERVISOR_TOKEN}" \
      "${CAPTURE_SUPERVISOR_URL%/}/status")" || fail "capture supervisor /status failed"
    EXPECTED_CAPTURE_DIGEST="$POM_BACKEND_IMAGE_CONFIG_DIGEST" \
      python3 -c '
import json, os, sys
expected = os.environ["EXPECTED_CAPTURE_DIGEST"]
doc = json.load(sys.stdin)
bi = doc.get("backend_image") or {}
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