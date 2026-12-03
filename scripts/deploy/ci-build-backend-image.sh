#!/usr/bin/env bash
# CI/local build: linux/amd64 backend image from current checkout (optionally reproducible BUILD_TIME).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

export POM_USE_GIT_COMMIT_TIME="${POM_USE_GIT_COMMIT_TIME:-1}"
export DOCKER_DEFAULT_PLATFORM="${DOCKER_DEFAULT_PLATFORM:-linux/amd64}"

bash "${ROOT}/scripts/deploy/build-backend-image.sh"
bash "${ROOT}/scripts/deploy/verify-backend-binaries.sh"

TOOLING_SHA_FULL="$(git -C "$ROOT" rev-parse HEAD)"
# shellcheck disable=SC1090
source "${ROOT}/.deploy/backend-image.env"
if [[ "$TOOLING_SHA_FULL" != "${POM_GIT_SHA_FULL}" ]]; then
  if ! grep -q '^POM_TOOLING_GIT_SHA_FULL=' "${ROOT}/.deploy/backend-image.env"; then
    printf 'POM_TOOLING_GIT_SHA_FULL=%s\n' "$TOOLING_SHA_FULL" >>"${ROOT}/.deploy/backend-image.env"
  fi
fi

bash "${ROOT}/scripts/deploy/generate-release-manifest.sh"

# shellcheck disable=SC1090
source "${ROOT}/.deploy/backend-image.env"
IMAGE_TAR="${ROOT}/.deploy/pom-market-backend-image.tar"
docker save "${POM_BACKEND_IMAGE}" -o "$IMAGE_TAR"
echo "ci-build-backend-image: saved ${IMAGE_TAR}"

# CI sets REGISTRY_IMAGE for handoff package
if [[ -n "${REGISTRY_IMAGE:-}" ]]; then
  ENV_FILE="${ROOT}/.deploy/backend-image.env"
  grep -q '^POM_REGISTRY_IMAGE=' "$ENV_FILE" 2>/dev/null || {
    printf 'POM_REGISTRY_IMAGE=%s\nPOM_PULL_PLATFORM=%s\n' \
      "$REGISTRY_IMAGE" "${PULL_PLATFORM:-linux/amd64}" >>"$ENV_FILE"
  }
fi

echo "ci-build-backend-image: OK"