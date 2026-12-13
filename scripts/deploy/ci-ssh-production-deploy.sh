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

# shellcheck disable=SC1090
source "$ENV_FILE"
EXPECTED_GIT_SHA_FULL="${POM_GIT_SHA_FULL:-}"
[[ -n "$EXPECTED_GIT_SHA_FULL" ]] || fail "POM_GIT_SHA_FULL missing in $ENV_FILE"

DEPLOY_RUN_ID="${GITHUB_RUN_ID:-manual-$$-$(date -u +%Y%m%dT%H%M%SZ)}"
echo "ci-ssh-production-deploy: run_id=${DEPLOY_RUN_ID} git_sha=${EXPECTED_GIT_SHA_FULL} image=${POM_BACKEND_IMAGE:-}"

SSH_HOST="${PRODUCTION_SSH_HOST:-}"
SSH_USER="${PRODUCTION_SSH_USER:-}"
SSH_KEY="${PRODUCTION_SSH_PRIVATE_KEY:-}"
SSH_PORT="${PRODUCTION_SSH_PORT:-22602}"
REMOTE_ROOT="${PRODUCTION_DEPLOY_ROOT:-}"

[[ -n "$SSH_HOST" && -n "$SSH_USER" && -n "$SSH_KEY" && -n "$SSH_PORT" && -n "$REMOTE_ROOT" ]] \
  || fail "set PRODUCTION_SSH_HOST, PRODUCTION_SSH_USER, PRODUCTION_SSH_PRIVATE_KEY, PRODUCTION_DEPLOY_ROOT"

KEY_FILE="$(mktemp)"
cleanup_local() {
  rm -f "$KEY_FILE"
}
trap cleanup_local EXIT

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

REMOTE_STAGE="${PRODUCTION_REMOTE_STAGE:-/tmp/pom-backend-release-${DEPLOY_RUN_ID}}"
REMOTE_DEPLOY_BIN="${REMOTE_STAGE}/deploy-bin"

DEPLOY_BIN_FILES=(
  production-deploy-lock-lib.sh
  flock-probe-free.sh
  with-production-deploy-lock.sh
  verify-deployment-handoff.sh
  verify-release-manifest.sh
  sync-production-deploy-root.sh
  production-deploy-entry.sh
  production-remote-cutover.sh
  compose-backend-recovery.sh
  post-deploy-verify.sh
  verify-capture-supervisor-image.sh
  resolve-image-config-digest.sh
  verify-backend-fleet-digest.sh
  check-production-env.sh
  coolify-env-sync.sh
  production-required-env.list
)

ssh_opts=(-i "$KEY_FILE" -p "$SSH_PORT" -o IdentitiesOnly=yes -o ConnectTimeout=20 -o StrictHostKeyChecking=accept-new -o BatchMode=yes)
scp_opts=(-i "$KEY_FILE" -P "$SSH_PORT" -o IdentitiesOnly=yes -o ConnectTimeout=20 -o StrictHostKeyChecking=accept-new -o BatchMode=yes)

remote_cleanup() {
  ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" "rm -rf '${REMOTE_STAGE}'" 2>/dev/null || true
}

if ! ssh_err="$(ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" "mkdir -p '${REMOTE_STAGE}' '${REMOTE_DEPLOY_BIN}'" 2>&1)"; then
  fail "ssh mkdir failed: ${ssh_err}"
fi

if ! scp_err="$(scp "${scp_opts[@]}" "$MANIFEST" "$ENV_FILE" "${SSH_USER}@${SSH_HOST}:${REMOTE_STAGE}/" 2>&1)"; then
  fail "scp release artifacts failed: ${scp_err}"
fi

bin_scp=()
for f in "${DEPLOY_BIN_FILES[@]}"; do
  src="${ROOT}/scripts/deploy/${f}"
  [[ -f "$src" ]] || fail "missing ${src}"
  bin_scp+=("$src")
done
if ! scp_err="$(scp "${scp_opts[@]}" "${bin_scp[@]}" "${SSH_USER}@${SSH_HOST}:${REMOTE_DEPLOY_BIN}/" 2>&1)"; then
  fail "scp deploy-bin failed: ${scp_err}"
fi

ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" "chmod +x '${REMOTE_DEPLOY_BIN}'/*.sh" 2>/dev/null || true

# shellcheck disable=SC2086
ssh_rc=0
ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" \
  "POM_DEPLOY_ROOT='${REMOTE_ROOT}' \
   EXPECTED_GIT_SHA_FULL='${EXPECTED_GIT_SHA_FULL}' \
   BACKEND_IMAGE_ENV='${REMOTE_STAGE}/backend-image.env' \
   RELEASE_MANIFEST='${REMOTE_STAGE}/release-manifest.json' \
   POM_DEPLOY_STAGING_DIR='${REMOTE_STAGE}' \
   RECREATE_CAPTURE='${RECREATE_CAPTURE:-0}' \
   DEPLOY_RUN_ID='${DEPLOY_RUN_ID}' \
   '${REMOTE_DEPLOY_BIN}/with-production-deploy-lock.sh' \
   '${REMOTE_DEPLOY_BIN}/production-deploy-entry.sh'" \
  || ssh_rc=$?

if [[ "${POM_DEPLOY_STAGING_KEEP:-0}" != "1" ]]; then
  remote_cleanup
else
  echo "ci-ssh-production-deploy: kept staging ${REMOTE_STAGE} (POM_DEPLOY_STAGING_KEEP=1)"
fi

[[ "$ssh_rc" == "0" ]] || fail "remote deployment failed (exit ${ssh_rc})"

if [[ -n "${COOLIFY_DEPLOY_WEBHOOK_URL:-}" ]]; then
  echo "ci-ssh-production-deploy: COOLIFY_DEPLOY_WEBHOOK_URL set but auto-invoke disabled"
fi

echo "ci-ssh-production-deploy: OK run_id=${DEPLOY_RUN_ID}"