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
bash "${SCRIPT_DIR}/sync-production-deploy-root.sh"

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/production-remote-cutover.sh"
production_remote_cutover_main

echo "production-deploy-entry: complete"