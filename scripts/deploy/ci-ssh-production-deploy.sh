#!/usr/bin/env bash
# GitHub Actions: deploy verified release to production over SSH.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "::error::ci-ssh-production-deploy: $*"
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
# Public mapping is 22602→22. Never default to 22 (filtered on the WAN).
SSH_PORT="${PRODUCTION_SSH_PORT:-22602}"
REMOTE_ROOT="${PRODUCTION_DEPLOY_ROOT:-}"

[[ -n "$SSH_HOST" && -n "$SSH_USER" && -n "$SSH_KEY" && -n "$SSH_PORT" && -n "$REMOTE_ROOT" ]] \
  || fail "set PRODUCTION_SSH_HOST, PRODUCTION_SSH_USER, PRODUCTION_SSH_PRIVATE_KEY, PRODUCTION_DEPLOY_ROOT (PRODUCTION_SSH_PORT defaults to 22602)"

KEY_FILE="$(mktemp)"
trap 'rm -f "$KEY_FILE"' EXIT
# Normalize GitHub secret paste (CRLF or literal \n) without printing the key.
python3 - "$KEY_FILE" <<'PY'
import os, pathlib, sys
raw = os.environ.get("PRODUCTION_SSH_PRIVATE_KEY", "")
raw = raw.replace("\r\n", "\n").replace("\r", "\n")
if "BEGIN" in raw and "\n" not in raw.strip()[20:]:
    raw = raw.replace("\\n", "\n")
if not raw.endswith("\n"):
    raw += "\n"
pathlib.Path(sys.argv[1]).write_text(raw)
PY
chmod 600 "$KEY_FILE"
[[ -s "$KEY_FILE" ]] || fail "PRODUCTION_SSH_PRIVATE_KEY wrote empty key file"
if ! grep -q "BEGIN OPENSSH PRIVATE KEY\|BEGIN RSA PRIVATE KEY\|BEGIN PRIVATE KEY" "$KEY_FILE"; then
  fail "PRODUCTION_SSH_PRIVATE_KEY is not an OpenSSH/PEM private key (check GitHub secret newlines)"
fi
echo "ci-ssh-production-deploy: host=${SSH_HOST} user=${SSH_USER} port=${SSH_PORT} root=${REMOTE_ROOT} key_file_bytes=$(wc -c <"$KEY_FILE")"

REMOTE_STAGE="${PRODUCTION_REMOTE_STAGE:-/tmp/pom-backend-release}"
# ssh uses -p; scp uses -P. Sharing -p with scp would preserve times and hit port 22.
ssh_opts=(-i "$KEY_FILE" -p "$SSH_PORT" -o IdentitiesOnly=yes -o ConnectTimeout=20 -o StrictHostKeyChecking=accept-new -o BatchMode=yes)
scp_opts=(-i "$KEY_FILE" -P "$SSH_PORT" -o IdentitiesOnly=yes -o ConnectTimeout=20 -o StrictHostKeyChecking=accept-new -o BatchMode=yes)

if ! ssh_err="$(ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" "mkdir -p ${REMOTE_STAGE}" 2>&1)"; then
  fail "ssh mkdir failed (port ${SSH_PORT}): ${ssh_err}"
fi
if ! scp_err="$(scp "${scp_opts[@]}" "$MANIFEST" "$ENV_FILE" "${SSH_USER}@${SSH_HOST}:${REMOTE_STAGE}/" 2>&1)"; then
  fail "scp release artifacts failed (port ${SSH_PORT}): ${scp_err}"
fi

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