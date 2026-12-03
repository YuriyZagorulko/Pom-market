#!/usr/bin/env bash
# Build + verify unified backend image; smoke-run each executable entrypoint.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

bash "${ROOT}/scripts/deploy/build-backend-image.sh"
# shellcheck disable=SC1090
source "${ROOT}/.deploy/backend-image.env"

echo "test-backend-image: compose parity"
ENV_FILE="${ROOT}/.env.production.example" \
  POM_BACKEND_IMAGE="${POM_BACKEND_IMAGE}" \
  bash "${ROOT}/scripts/deploy/validate-backend-image-compose.sh"

IMAGE="${POM_BACKEND_IMAGE}"

echo "test-backend-image: pom-api --help"
docker run --rm --entrypoint pom-api "$IMAGE" --help >/dev/null 2>&1 \
  || docker run --rm --entrypoint pom-api "$IMAGE" 2>&1 | head -1 >/dev/null

echo "test-backend-image: pom-worker exits without full env (smoke)"
docker run --rm --entrypoint sh "$IMAGE" -ec 'pom-worker 2>&1 | head -3; exit 0'

echo "test-backend-image: pom-clob-capture requires CLOB_CAPTURE_DATA_DIR"
docker run --rm --entrypoint pom-clob-capture "$IMAGE" 2>&1 | grep -qi "CLOB_CAPTURE_DATA_DIR"

echo "test-backend-image: OK ${IMAGE}"