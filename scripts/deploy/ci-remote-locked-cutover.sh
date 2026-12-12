#!/usr/bin/env bash
# Legacy manual SSH helper — forwards to production-deploy-entry under flock (exec, FD 9).
set -euo pipefail

fail() {
  echo "ci-remote-locked-cutover: $*" >&2
  exit 1
}

POM_DEPLOY_ROOT="${POM_DEPLOY_ROOT:?}"
EXPECTED_GIT_SHA_FULL="${EXPECTED_GIT_SHA_FULL:?}"
BACKEND_IMAGE_ENV="${BACKEND_IMAGE_ENV:?}"
REMOTE_DEPLOY_BIN="${REMOTE_DEPLOY_BIN:?}"

export POM_DEPLOY_STAGING_DIR="${POM_DEPLOY_STAGING_DIR:-$(dirname "$BACKEND_IMAGE_ENV")}"
export RELEASE_MANIFEST="${RELEASE_MANIFEST:-${POM_DEPLOY_STAGING_DIR}/release-manifest.json}"
export RECREATE_CAPTURE="${RECREATE_CAPTURE:-0}"

[[ -x "${REMOTE_DEPLOY_BIN}/with-production-deploy-lock.sh" ]] \
  || fail "missing ${REMOTE_DEPLOY_BIN}/with-production-deploy-lock.sh"
[[ -x "${REMOTE_DEPLOY_BIN}/production-deploy-entry.sh" ]] \
  || fail "missing ${REMOTE_DEPLOY_BIN}/production-deploy-entry.sh"

exec "${REMOTE_DEPLOY_BIN}/with-production-deploy-lock.sh" \
  "${REMOTE_DEPLOY_BIN}/production-deploy-entry.sh"