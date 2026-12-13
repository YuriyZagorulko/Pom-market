#!/usr/bin/env bash
# Single production deployment entry under host flock (FD 9). Invoked via:
#   with-production-deploy-lock.sh /path/to/production-deploy-entry.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

fail() {
  echo "production-deploy-entry: $*" >&2
  exit 1
}

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"
pom_deploy_lock_assert_held || fail "deployment flock not held on FD 9"

: "${POM_DEPLOY_ROOT:?}"
: "${EXPECTED_GIT_SHA_FULL:?}"
: "${BACKEND_IMAGE_ENV:?}"
: "${POM_DEPLOY_STAGING_DIR:?}"

export POM_DEPLOY_ROOT EXPECTED_GIT_SHA_FULL BACKEND_IMAGE_ENV
export RELEASE_MANIFEST="${RELEASE_MANIFEST:-${POM_DEPLOY_STAGING_DIR}/release-manifest.json}"

echo "production-deploy-entry: staging=${POM_DEPLOY_STAGING_DIR} git=${EXPECTED_GIT_SHA_FULL} pid=$$"

bash "${SCRIPT_DIR}/verify-deployment-handoff.sh"
# Order rule before anything on the host changes (the deploy root is not moved yet). Exit 75
# = an automatic release older than the last manual deploy: skipped, nothing changed.
gate_rc=0
bash "${SCRIPT_DIR}/production-deploy-order-gate.sh" || gate_rc=$?
if [[ "$gate_rc" == 75 ]]; then
  echo "production-deploy-entry: skipped by the deploy order rule; production unchanged"
  exit 75
fi
[[ "$gate_rc" == 0 ]] || fail "deploy order gate refused (exit ${gate_rc})"
bash "${SCRIPT_DIR}/sync-production-deploy-root.sh"

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/production-remote-cutover.sh"
production_remote_cutover_main

echo "production-deploy-entry: complete"