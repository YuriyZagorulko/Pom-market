#!/usr/bin/env bash
# GitHub Actions: deploy verified release to production over SSH.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "ci-ssh-production-deploy: $*" >&2
  exit 1
}

DEPLOY_DIR="${DEPLOY_DIR:-.deploy}"
MANIFEST="${DEPLOY_DIR}/release-manifest.json"
ENV_FILE="${DEPLOY_DIR}/backend-image.env"
[[ -f "$MANIFEST" && -f "$ENV_FILE" ]] || fail "missing release artifacts in $DEPLOY_DIR"

bash scripts/deploy/verify-release-manifest.sh "$MANIFEST" "$ENV_FILE"

SSH_HOST="${PRODUCTION_SSH_HOST:-}"
SSH_USER="${PRODUCTION_SSH_USER:-}"
SSH_KEY="${PRODUCTION_SSH_PRIVATE_KEY:-}"
SSH_PORT="${PRODUCTION_SSH_PORT:-}"
REMOTE_ROOT="${PRODUCTION_DEPLOY_ROOT:-}"

[[ -n "$SSH_HOST" && -n "$SSH_USER" && -n "$SSH_KEY" && -n "$SSH_PORT" && -n "$REMOTE_ROOT" ]] \
  || fail "set PRODUCTION_SSH_HOST, PRODUCTION_SSH_USER, PRODUCTION_SSH_PRIVATE_KEY, PRODUCTION_SSH_PORT, PRODUCTION_DEPLOY_ROOT"

KEY_FILE="$(mktemp)"
trap 'rm -f "$KEY_FILE"' EXIT
printf '%s\n' "$SSH_KEY" >"$KEY_FILE"
chmod 600 "$KEY_FILE"

REMOTE_STAGE="${PRODUCTION_REMOTE_STAGE:-/tmp/pom-backend-release}"
ssh_opts=(-i "$KEY_FILE" -p "$SSH_PORT" -o StrictHostKeyChecking=accept-new -o BatchMode=yes)

ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" "mkdir -p ${REMOTE_STAGE}"
scp "${ssh_opts[@]}" "$MANIFEST" "$ENV_FILE" "${SSH_USER}@${SSH_HOST}:${REMOTE_STAGE}/"

ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" \
  "BACKEND_IMAGE_ENV=${REMOTE_STAGE}/backend-image.env \
   POM_DEPLOY_ROOT=${REMOTE_ROOT} \
   RECREATE_CAPTURE=${RECREATE_CAPTURE:-1} \
   bash -s" <<'REMOTE'
set -euo pipefail
cd "$POM_DEPLOY_ROOT"
git fetch origin main --depth=1 2>/dev/null || true
git checkout main 2>/dev/null || true
bash scripts/deploy/production-remote-cutover.sh
REMOTE

if [[ -n "${COOLIFY_DEPLOY_WEBHOOK_URL:-}" ]]; then
  code="$(curl -fsS -o /dev/null -w '%{http_code}' -X POST "$COOLIFY_DEPLOY_WEBHOOK_URL" || true)"
  [[ "$code" =~ ^2 ]] || fail "Coolify webhook HTTP $code"
  echo "ci-ssh-production-deploy: Coolify webhook invoked"
fi

echo "ci-ssh-production-deploy: production deploy finished"