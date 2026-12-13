#!/usr/bin/env bash
# Build immutable pom-market-backend:<git-sha> with manifest + OCI revision labels.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "build-backend-image: $*" >&2
  exit 1
}

command -v git >/dev/null || fail "git not found"
command -v docker >/dev/null || fail "docker not found"

BUILD_CONTEXT="${POM_BUILD_CONTEXT:-.}"
if [[ "$BUILD_CONTEXT" != "." ]]; then
  [[ -d "$ROOT/$BUILD_CONTEXT" ]] || fail "POM_BUILD_CONTEXT not found: $BUILD_CONTEXT"
  BUILD_CONTEXT="$(cd "$ROOT/$BUILD_CONTEXT" && pwd)"
else
  BUILD_CONTEXT="$ROOT"
fi

if ! git -C "$BUILD_CONTEXT" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  fail "build context is not a git directory: $BUILD_CONTEXT"
fi

GIT_SHA_FULL="$(git -C "$BUILD_CONTEXT" rev-parse HEAD)"
GIT_SHA="$(git -C "$BUILD_CONTEXT" rev-parse --short=12 HEAD)"
if [[ "${POM_USE_GIT_COMMIT_TIME:-0}" == "1" ]]; then
  BUILD_TIME="$(git -C "$BUILD_CONTEXT" show -s --format='%cI' "$GIT_SHA_FULL")"
else
  BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
fi
IMAGE_TAG="pom-market-backend:${GIT_SHA}"
MANIFEST_DIR="${ROOT}/.deploy"
MANIFEST_ENV="${MANIFEST_DIR}/backend-image.env"

mkdir -p "$MANIFEST_DIR"

DOCKERFILE="${BUILD_CONTEXT}/docker/backend.Dockerfile"
if [[ "${POM_USE_HOST_CARGO:-0}" == "1" ]]; then
  DOCKERFILE="${BUILD_CONTEXT}/docker/backend-prebuilt.Dockerfile"
  PREBUILT_STAGE="${BUILD_CONTEXT}/docker/ci-prebuilt"
  mkdir -p "$PREBUILT_STAGE"
  for bin in pom-api pom-worker pom-historical-replay-worker pom-clob-capture pom-capture-supervisor; do
    src="${BUILD_CONTEXT}/backend/target/release/${bin}"
    [[ -x "$src" ]] \
      || fail "POM_USE_HOST_CARGO=1 but missing $src — run cargo build --release --locked"
    cp -f "$src" "${PREBUILT_STAGE}/${bin}"
    chmod +x "${PREBUILT_STAGE}/${bin}"
  done
  echo "build-backend-image: staged host binaries in ${PREBUILT_STAGE}"
  echo "build-backend-image: using prebuilt host binaries + ${DOCKERFILE}"
else
  echo "build-backend-image: full in-Dockerfile cargo build"
fi

echo "build-backend-image: building ${IMAGE_TAG} (full ${GIT_SHA_FULL}) context=${BUILD_CONTEXT}"
docker build \
  -f "$DOCKERFILE" \
  --build-arg GIT_SHA="$GIT_SHA" \
  --build-arg GIT_SHA_FULL="$GIT_SHA_FULL" \
  --build-arg BUILD_TIME="$BUILD_TIME" \
  --build-arg REQUIRE_GIT_SHA=1 \
  -t "$IMAGE_TAG" \
  "$BUILD_CONTEXT"

export POM_BACKEND_IMAGE="$IMAGE_TAG" POM_GIT_SHA="$GIT_SHA" POM_GIT_SHA_FULL="$GIT_SHA_FULL" POM_BUILD_TIME="$BUILD_TIME"
bash "${ROOT}/scripts/deploy/write-backend-image-env.sh"
CONFIG_DIGEST="$(docker image inspect "$IMAGE_TAG" --format '{{.Id}}')"
echo "build-backend-image: image config digest ${CONFIG_DIGEST}"

if [[ -x "${ROOT}/scripts/deploy/verify-backend-image.sh" ]]; then
  POM_BACKEND_IMAGE="$IMAGE_TAG" POM_GIT_SHA_FULL="$GIT_SHA_FULL" \
    bash "${ROOT}/scripts/deploy/verify-backend-image.sh"
fi

echo "build-backend-image: OK — export: source ${MANIFEST_ENV}"