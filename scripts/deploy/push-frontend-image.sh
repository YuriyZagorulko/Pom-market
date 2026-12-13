#!/usr/bin/env bash
# Publish one frontend image (admin or user) of a release to GHCR, after push-backend-image.sh.
#
#   push-frontend-image.sh admin|user
#
# Input: .deploy/frontend-images.env (from ci-package-frontend-images.sh: the local image and
# its config digest, built in CI from the release commit) and .deploy/backend-image.env (the
# backend release, rewritten by push-backend-image.sh). The tag is <registry>:<sha12> of the
# same commit and is immutable: an existing tag with other content is refused. Appends to
# backend-image.env:
#   POM_<APP>_REGISTRY_IMAGE  POM_<APP>_IMAGE  POM_<APP>_IMAGE_CONFIG_DIGEST
#   POM_<APP>_REGISTRY_MANIFEST_DIGEST
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
APP="${1:-}"
fail() { echo "push-frontend-image(${APP}): $*" >&2; exit 1; }
case "$APP" in admin|user) ;; *) fail "usage: push-frontend-image.sh admin|user" ;; esac
UP="$(printf '%s' "$APP" | tr '[:lower:]' '[:upper:]')"

ENV_FILE="${ROOT}/.deploy/backend-image.env"
FE_ENV="${ROOT}/.deploy/frontend-images.env"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE"
[[ -f "$FE_ENV" ]] || fail "missing $FE_ENV (frontend images job artifact)"

val() { grep -E "^$1=" "$2" | tail -n 1 | cut -d= -f2-; }
GIT_SHA="$(val POM_GIT_SHA "$ENV_FILE")"
GIT_SHA_FULL="$(val POM_GIT_SHA_FULL "$ENV_FILE")"
BACKEND_REGISTRY="$(val POM_REGISTRY_IMAGE "$ENV_FILE")"
LOCAL_REF="$(val "POM_${UP}_LOCAL_IMAGE" "$FE_ENV")"
LOCAL_CONFIG="$(val "POM_${UP}_IMAGE_CONFIG_DIGEST" "$FE_ENV")"
FE_SHA_FULL="$(val POM_GIT_SHA_FULL "$FE_ENV")"
PULL_PLATFORM="${PULL_PLATFORM:-linux/amd64}"

[[ "$GIT_SHA_FULL" =~ ^[0-9a-f]{40}$ && "$GIT_SHA" == "${GIT_SHA_FULL:0:12}" ]] || fail "backend release has no valid git sha"
[[ "$FE_SHA_FULL" == "$GIT_SHA_FULL" ]] || fail "frontend images were built from ${FE_SHA_FULL:-?}, release is ${GIT_SHA_FULL}"
[[ -n "$LOCAL_REF" && "$LOCAL_CONFIG" =~ ^sha256:[0-9a-f]{64}$ ]] || fail "frontend-images.env has no ${APP} image or config digest"
[[ -n "$BACKEND_REGISTRY" ]] || fail "backend-image.env has no POM_REGISTRY_IMAGE"
REGISTRY_IMAGE="${FRONTEND_REGISTRY_IMAGE:-${BACKEND_REGISTRY%/*}/pom-market-${APP}}"
REMOTE_REF="${REGISTRY_IMAGE}:${GIT_SHA}"

grep -qE "^POM_${UP}_IMAGE=" "$ENV_FILE" && fail "backend-image.env already names a ${APP} image"
docker image inspect "$LOCAL_REF" >/dev/null 2>&1 || fail "local image not found: $LOCAL_REF"
REV="$(docker image inspect "$LOCAL_REF" --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}')"
[[ "$REV" == "$GIT_SHA_FULL" ]] || fail "image revision label ${REV:-none} != release ${GIT_SHA_FULL}"

# shellcheck source=scripts/deploy/registry-lib.sh
source "${ROOT}/scripts/deploy/registry-lib.sh"
docker buildx version >/dev/null 2>&1 || fail "docker buildx is required"
EXISTING="$(registry_tag_config_digest "$REMOTE_REF" "$PULL_PLATFORM")" \
  || fail "cannot read ${REMOTE_REF}; refusing to publish without the immutability check"
if [[ -n "$EXISTING" && "$EXISTING" != "$LOCAL_CONFIG" ]]; then
  fail "tag ${REMOTE_REF} already exists with config ${EXISTING} != this build ${LOCAL_CONFIG}; tags are immutable"
fi
docker tag "$LOCAL_REF" "$REMOTE_REF"
if [[ -n "$EXISTING" ]]; then
  echo "push-frontend-image(${APP}): ${REMOTE_REF} already holds ${EXISTING}; not pushed again"
else
  docker push "$REMOTE_REF"
fi
MANIFEST="$(registry_platform_manifest_digest "$REMOTE_REF" "$PULL_PLATFORM")" || fail "no ${PULL_PLATFORM} manifest for ${REMOTE_REF}"
[[ "$MANIFEST" =~ ^sha256:[0-9a-f]{64}$ ]] || fail "bad manifest digest ${MANIFEST}"
REMOTE_CONFIG="$(registry_tag_config_digest "$REMOTE_REF" "$PULL_PLATFORM")" || fail "cannot read back ${REMOTE_REF}"
[[ "$REMOTE_CONFIG" == "$LOCAL_CONFIG" ]] || fail "registry config ${REMOTE_CONFIG} != built ${LOCAL_CONFIG}"
[[ "$MANIFEST" != "$LOCAL_CONFIG" ]] || fail "manifest digest equals config digest"

cat >>"$ENV_FILE" <<ENVEOF
POM_${UP}_REGISTRY_IMAGE=${REGISTRY_IMAGE}
POM_${UP}_IMAGE=${REMOTE_REF}
POM_${UP}_IMAGE_CONFIG_DIGEST=${LOCAL_CONFIG}
POM_${UP}_REGISTRY_MANIFEST_DIGEST=${MANIFEST}
ENVEOF
echo "push-frontend-image(${APP}): OK ${REMOTE_REF} manifest=${MANIFEST} config=${LOCAL_CONFIG}"
