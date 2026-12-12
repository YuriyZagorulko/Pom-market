#!/usr/bin/env bash
# Gate for the manually dispatched production deploy (.github/workflows/production-deploy.yml).
# Runs on the CI runner before any SSH. Refuses unless the operator's inputs name exactly the
# published release in .deploy/:
#   RELEASE_RUN_ID   numeric backend-image run id whose published artifact was downloaded
#   CONFIRM_GIT_SHA  full 40-hex commit SHA typed by the operator; must equal the release
#   RECREATE_CAPTURE 0 or 1 (anything else refused)
# It does not contact the registry or the host. Prints only release identity (no secrets).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DEPLOY_DIR="${DEPLOY_DIR:-${ROOT}/.deploy}"
ENV_FILE="${DEPLOY_DIR}/backend-image.env"
MANIFEST="${DEPLOY_DIR}/release-manifest.json"

fail() {
  echo "verify-deploy-authorization: refused: $*" >&2
  exit 1
}

RELEASE_RUN_ID="${RELEASE_RUN_ID:-}"
CONFIRM_GIT_SHA="${CONFIRM_GIT_SHA:-}"
RECREATE_CAPTURE="${RECREATE_CAPTURE:-0}"

[[ "$RELEASE_RUN_ID" =~ ^[0-9]+$ ]] || fail "release_run_id must be a numeric workflow run id"
[[ "$CONFIRM_GIT_SHA" =~ ^[0-9a-f]{40}$ ]] \
  || fail "confirm_git_sha must be the full 40-character lowercase commit SHA of the release"
[[ "$RECREATE_CAPTURE" == "0" || "$RECREATE_CAPTURE" == "1" ]] \
  || fail "RECREATE_CAPTURE must be 0 or 1"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE (published artifact not downloaded)"
[[ -f "$MANIFEST" ]] || fail "missing $MANIFEST (published artifact not downloaded)"

REQUIRE_PUBLISHED=1 bash "${ROOT}/scripts/deploy/verify-release-manifest.sh" "$MANIFEST" "$ENV_FILE" \
  || fail "release manifest is not a complete published release"

python3 - "$MANIFEST" "$ENV_FILE" "$CONFIRM_GIT_SHA" "$RELEASE_RUN_ID" <<'PY'
import json
import sys

manifest_path, env_path, confirm, run_id = sys.argv[1:5]
doc = json.load(open(manifest_path))
env = {}
for line in open(env_path):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        env[k] = v

def refuse(msg):
    print(f"verify-deploy-authorization: refused: {msg}", file=sys.stderr)
    sys.exit(1)

if doc["git"]["sha_full"] != confirm:
    refuse("confirm_git_sha does not match the release in release_run_id")
if env.get("POM_GIT_SHA_FULL") != confirm:
    refuse("confirm_git_sha does not match backend-image.env POM_GIT_SHA_FULL")
manifest_run = (doc.get("ci") or {}).get("workflow_run_id") or ""
if manifest_run and manifest_run != run_id:
    refuse(f"manifest was published by run {manifest_run}, not release_run_id {run_id}")
print(
    "verify-deploy-authorization: OK"
    f" git={confirm}"
    f" image={env['POM_BACKEND_IMAGE']}"
    f" manifest_digest={env['POM_REGISTRY_MANIFEST_DIGEST']}"
    f" config_digest={env['POM_BACKEND_IMAGE_CONFIG_DIGEST']}"
)
PY
echo "verify-deploy-authorization: release_run_id=${RELEASE_RUN_ID} recreate_capture=${RECREATE_CAPTURE}"
