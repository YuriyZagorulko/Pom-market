#!/usr/bin/env bash
# GitHub Actions: deploy a verified release to production over SSH.
#
# Transport rules for this script:
#   * the SSH private key is loaded into an ephemeral ssh-agent from stdin; it is never
#     written to a file and never appears in argv;
#   * every connection uses keepalives, so a NAT/firewall idle reset does not silently
#     leave a half-open session;
#   * the remote deployment runs under a small wrapper that writes exit_code/finished, so
#     a lost CI connection does not lose the result: this script reconnects and waits for
#     the remote cutover to finish (the host flock still guarantees a single cutover);
#   * the remote staging directory is removed only after a confirmed success or skip. On a
#     failure it is kept for diagnosis (and the remote cutover is never running by then).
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

# The release env is an artifact: read only POM_* identity keys with plain values, never
# source it (a crafted value would run on the runner, next to the SSH key).
while IFS= read -r line || [[ -n "$line" ]]; do
  [[ -z "$line" || "$line" == \#* ]] && continue
  [[ "$line" =~ ^(POM_[A-Z0-9_]+)=([A-Za-z0-9:/@._+-]*)$ ]] || fail "unexpected line in ${ENV_FILE}"
  printf -v "${BASH_REMATCH[1]}" '%s' "${BASH_REMATCH[2]}"
done <"$ENV_FILE"
DEPLOY_MODE="${DEPLOY_MODE:-manual}"
DEPLOY_ORDER_AT="${DEPLOY_ORDER_AT:-}"
[[ "$DEPLOY_MODE" == automatic || "$DEPLOY_MODE" == manual ]] || fail "DEPLOY_MODE must be automatic or manual"
[[ -z "$DEPLOY_ORDER_AT" || "$DEPLOY_ORDER_AT" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] \
  || fail "DEPLOY_ORDER_AT must be UTC YYYY-MM-DDTHH:MM:SSZ"
[[ "$DEPLOY_MODE" == manual || -n "$DEPLOY_ORDER_AT" ]] || fail "automatic deploy needs DEPLOY_ORDER_AT"
# There is no capture switch: every deploy updates every component (RECREATE_CAPTURE from an
# older workflow definition is not passed on).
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
case "$REMOTE_ROOT" in *"'"*) fail "PRODUCTION_DEPLOY_ROOT may not contain a single quote" ;; esac

REMOTE_STAGE="${PRODUCTION_REMOTE_STAGE:-/tmp/pom-backend-release-${DEPLOY_RUN_ID}}"
case "$REMOTE_STAGE" in *"'"*) fail "PRODUCTION_REMOTE_STAGE may not contain a single quote" ;; esac
REMOTE_DEPLOY_BIN="${REMOTE_STAGE}/deploy-bin"

# The key goes from the environment into an ephemeral agent over stdin. No key file exists.
AGENT_DIR="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
AGENT_SOCK="${AGENT_DIR}/pom-ssh-agent-${DEPLOY_RUN_ID//[^A-Za-z0-9_.-]/_}.sock"
eval "$(ssh-agent -s -a "$AGENT_SOCK")" >/dev/null
cleanup_agent() { ssh-agent -k >/dev/null 2>&1 || true; rm -f "$AGENT_SOCK"; }
trap cleanup_agent EXIT
if ! python3 - <<'PY' | ssh-add - >/dev/null 2>&1
import os, sys
raw = os.environ.get("PRODUCTION_SSH_PRIVATE_KEY", "")
raw = raw.replace("\r\n", "\n").replace("\r", "\n")
if "BEGIN" in raw and "\n" not in raw.strip()[20:]:
    raw = raw.replace("\\n", "\n")
if not raw.endswith("\n"):
    raw += "\n"
sys.stdout.write(raw)
PY
then
  fail "ssh-add rejected PRODUCTION_SSH_PRIVATE_KEY (format/newlines)"
fi

SSH_NET_OPTS=(-o IdentitiesOnly=no -o ConnectTimeout=20 -o StrictHostKeyChecking=accept-new \
  -o BatchMode=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=8 \
  -o TCPKeepAlive=yes -o ConnectionAttempts=3)
ssh_opts=("${SSH_NET_OPTS[@]}" -p "$SSH_PORT")
scp_opts=("${SSH_NET_OPTS[@]}" -P "$SSH_PORT")

ssh_do() { ssh "${ssh_opts[@]}" "${SSH_USER}@${SSH_HOST}" "$@"; }
scp_do() { scp "${scp_opts[@]}" "$@"; }

remote_cleanup() {
  ssh_do "rm -rf '${REMOTE_STAGE}'" 2>/dev/null || true
}

if ! ssh_err="$(ssh_do "mkdir -p '${REMOTE_STAGE}' '${REMOTE_DEPLOY_BIN}'" 2>&1)"; then
  fail "ssh mkdir failed: ${ssh_err}"
fi

if ! scp_err="$(scp_do "$MANIFEST" "$ENV_FILE" "${SSH_USER}@${SSH_HOST}:${REMOTE_STAGE}/" 2>&1)"; then
  fail "scp release artifacts failed: ${scp_err}"
fi

DEPLOY_BIN_FILES=(
  production-deploy-lock-lib.sh
  flock-probe-free.sh
  with-production-deploy-lock.sh
  verify-deployment-handoff.sh
  verify-release-manifest.sh
  sync-production-deploy-root.sh
  production-deploy-entry.sh
  production-deploy-order-gate.sh
  production-remote-cutover.sh
  compose-backend-recovery.sh
  post-deploy-verify.sh
  verify-capture-supervisor-image.sh
  capture-release-lib.sh
  supervisor-status.py
  verify-release-components.py
  resolve-image-config-digest.sh
  verify-backend-fleet-digest.sh
  check-production-env.sh
  coolify-env-sync.sh
  coolify-compose-sync.sh
  coolify-domain-sync.sh
  release-compose-patch.py
  coolify-field.py
  coolify-env-compare.py
  production-required-env.list
)

bin_scp=()
for f in "${DEPLOY_BIN_FILES[@]}"; do
  src="${ROOT}/scripts/deploy/${f}"
  [[ -f "$src" ]] || fail "missing ${src}"
  bin_scp+=("$src")
 done
if ! scp_err="$(scp_do "${bin_scp[@]}" "${SSH_USER}@${SSH_HOST}:${REMOTE_DEPLOY_BIN}/" 2>&1)"; then
  fail "scp deploy-bin failed: ${scp_err}"
fi

ssh_do "chmod +x '${REMOTE_DEPLOY_BIN}'/*.sh" 2>/dev/null || true

# Remote wrapper: records the real exit code even when the CI connection is gone.
RUN_WRAPPER="${AGENT_DIR}/pom-run-deploy-${DEPLOY_RUN_ID//[^A-Za-z0-9_.-]/_}.sh"
cat >"$RUN_WRAPPER" <<EOF
#!/usr/bin/env bash
set -u
export POM_DEPLOY_ROOT='${REMOTE_ROOT}'
export EXPECTED_GIT_SHA_FULL='${EXPECTED_GIT_SHA_FULL}'
export BACKEND_IMAGE_ENV='${REMOTE_STAGE}/backend-image.env'
export RELEASE_MANIFEST='${REMOTE_STAGE}/release-manifest.json'
export POM_DEPLOY_STAGING_DIR='${REMOTE_STAGE}'
export DEPLOY_RUN_ID='${DEPLOY_RUN_ID}'
export DEPLOY_MODE='${DEPLOY_MODE}'
export DEPLOY_ORDER_AT='${DEPLOY_ORDER_AT}'
rc=0
bash '${REMOTE_DEPLOY_BIN}/with-production-deploy-lock.sh' '${REMOTE_DEPLOY_BIN}/production-deploy-entry.sh' || rc=\$?
echo "\$rc" > '${REMOTE_STAGE}/exit_code'
: > '${REMOTE_STAGE}/finished'
exit "\$rc"
EOF
if ! scp_err="$(scp_do "$RUN_WRAPPER" "${SSH_USER}@${SSH_HOST}:${REMOTE_STAGE}/run-deploy.sh" 2>&1)"; then
  fail "scp run wrapper failed: ${scp_err}"
fi
rm -f "$RUN_WRAPPER"
ssh_do "chmod +x '${REMOTE_STAGE}/run-deploy.sh'" || fail "cannot make the remote run wrapper executable"

# Run it attached so the CI log streams. If the connection is reset, the wrapper keeps
# running on the host (sshd does not reap a session it never noticed closing) and writes the
# result; reconnect and wait for it instead of depending on one TCP connection.
ssh_rc=0
ssh_do "bash '${REMOTE_STAGE}/run-deploy.sh'" || ssh_rc=$?

if [[ "$ssh_rc" == "255" ]]; then
  echo "ci-ssh-production-deploy: SSH connection lost; waiting for the remote cutover to finish"
  deadline=$((SECONDS + ${DEPLOY_RECONNECT_TIMEOUT_SEC:-3600}))
  poll_secs="${DEPLOY_RECONNECT_POLL_SEC:-20}"
  while (( SECONDS < deadline )); do
    probe_rc=0
    ssh_do "test -f '${REMOTE_STAGE}/run-deploy.sh'" >/dev/null 2>&1 || probe_rc=$?
    if [[ "$probe_rc" == "0" ]]; then
      if ssh_do "test -f '${REMOTE_STAGE}/finished'" >/dev/null 2>&1; then
        code="$(ssh_do "cat '${REMOTE_STAGE}/exit_code'" 2>/dev/null | tr -dc '0-9' || true)"
        [[ -n "$code" ]] && ssh_rc="$code"
        echo "ci-ssh-production-deploy: remote cutover finished with exit ${ssh_rc}"
        break
      fi
    elif [[ "$probe_rc" != "255" ]]; then
      fail "remote staging ${REMOTE_STAGE} is gone and no result exists; the deploy did not start"
    fi
    sleep "$poll_secs"
  done
  if [[ "$ssh_rc" == "255" ]]; then
    fail "SSH connection lost and the remote cutover did not report a result within ${DEPLOY_RECONNECT_TIMEOUT_SEC:-3600}s; staging kept at ${REMOTE_STAGE}"
  fi
fi

result_out() {
  if [[ -n "${GITHUB_OUTPUT:-}" ]]; then printf '%s=%s\n' "$1" "$2" >>"$GITHUB_OUTPUT"; fi
}

if [[ "$ssh_rc" == "75" ]]; then
  # The host order rule skipped an automatic release: older than the last manual or automatic
  # deploy, or no longer the tip of main.
  if [[ "${POM_DEPLOY_STAGING_KEEP:-0}" != "1" ]]; then remote_cleanup; fi
  result_out result skipped
  result_out reason "skipped on host: a newer release (later push or manual deploy) is already current, or this commit is no longer the tip of main"
  echo "ci-ssh-production-deploy: skipped by the host deploy order rule; production unchanged"
  exit 0
fi

if [[ "$ssh_rc" != "0" ]]; then
  echo "ci-ssh-production-deploy: remote deployment failed (exit ${ssh_rc}); staging kept at ${REMOTE_STAGE}" >&2
  # Show the host's own result record (identity only, no credentials).
  snap="$(ssh_do "ls -1dt \"\$HOME\"/pom-deploy-snapshots/*/ 2>/dev/null | head -n 1" 2>/dev/null || true)"
  if [[ -n "$snap" ]]; then
    ssh_do "cat '${snap}deployment-result.json' 2>/dev/null" 2>/dev/null | head -n 60 || true
  fi
  fail "remote deployment failed (exit ${ssh_rc})"
fi

if [[ "${POM_DEPLOY_STAGING_KEEP:-0}" != "1" ]]; then
  remote_cleanup
else
  echo "ci-ssh-production-deploy: kept staging ${REMOTE_STAGE} (POM_DEPLOY_STAGING_KEEP=1)"
fi
result_out result deployed

if [[ -n "${COOLIFY_DEPLOY_WEBHOOK_URL:-}" ]]; then
  echo "ci-ssh-production-deploy: COOLIFY_DEPLOY_WEBHOOK_URL set but auto-invoke disabled"
fi

echo "ci-ssh-production-deploy: OK run_id=${DEPLOY_RUN_ID}"
