#!/usr/bin/env bash
# Verify staging artifacts match EXPECTED release identity before any compose mutation.
set -euo pipefail

fail() {
  echo "verify-deployment-handoff: $*" >&2
  exit 1
}

EXPECTED_GIT_SHA_FULL="${EXPECTED_GIT_SHA_FULL:?}"
BACKEND_IMAGE_ENV="${BACKEND_IMAGE_ENV:?}"
RELEASE_MANIFEST="${RELEASE_MANIFEST:-}"
POM_DEPLOY_STAGING_DIR="${POM_DEPLOY_STAGING_DIR:-}"

[[ -f "$BACKEND_IMAGE_ENV" ]] || fail "missing BACKEND_IMAGE_ENV=$BACKEND_IMAGE_ENV"
if [[ -n "$POM_DEPLOY_STAGING_DIR" ]]; then
  case "$BACKEND_IMAGE_ENV" in
    "$POM_DEPLOY_STAGING_DIR"/*) ;;
    *)
      fail "BACKEND_IMAGE_ENV must live under POM_DEPLOY_STAGING_DIR=$POM_DEPLOY_STAGING_DIR"
      ;;
  esac
fi
[[ -n "$RELEASE_MANIFEST" ]] || fail "RELEASE_MANIFEST is required"
[[ -f "$RELEASE_MANIFEST" ]] || fail "missing RELEASE_MANIFEST=$RELEASE_MANIFEST"
[[ "$EXPECTED_GIT_SHA_FULL" =~ ^[0-9a-f]{40}$ ]] || fail "invalid EXPECTED_GIT_SHA_FULL"

# shellcheck disable=SC1090
source "$BACKEND_IMAGE_ENV"

[[ -n "${POM_GIT_SHA_FULL:-}" ]] || fail "POM_GIT_SHA_FULL missing in $BACKEND_IMAGE_ENV"
[[ -n "${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}" ]] || fail "POM_BACKEND_IMAGE_CONFIG_DIGEST missing"
[[ -n "${POM_BACKEND_IMAGE:-}" ]] || fail "POM_BACKEND_IMAGE missing"

if [[ "$POM_GIT_SHA_FULL" != "$EXPECTED_GIT_SHA_FULL" ]]; then
  fail "backend-image.env sha ${POM_GIT_SHA_FULL} != EXPECTED ${EXPECTED_GIT_SHA_FULL}"
fi

bash "$(dirname "$0")/verify-release-manifest.sh" "$RELEASE_MANIFEST" "$BACKEND_IMAGE_ENV"

echo "verify-deployment-handoff: OK git=${EXPECTED_GIT_SHA_FULL} config=${POM_BACKEND_IMAGE_CONFIG_DIGEST}"