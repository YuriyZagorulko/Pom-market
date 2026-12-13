#!/usr/bin/env bash
# Inspect pom-market-backend image: labels, manifest, required executables, optional SHA match.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "verify-backend-image: $*" >&2
  exit 1
}

IMAGE="${POM_BACKEND_IMAGE:-}"
EXPECTED_SHA="${POM_GIT_SHA_FULL:-}"

if [[ -z "$IMAGE" ]]; then
  if [[ -f "${ROOT}/.deploy/backend-image.env" ]]; then
    # shellcheck disable=SC1090
    source "${ROOT}/.deploy/backend-image.env"
    IMAGE="${POM_BACKEND_IMAGE:-}"
    EXPECTED_SHA="${POM_GIT_SHA_FULL:-${EXPECTED_SHA}}"
  fi
fi

[[ -n "$IMAGE" ]] || fail "set POM_BACKEND_IMAGE or run build-backend-image.sh first"
command -v docker >/dev/null || fail "docker not found"

docker image inspect "$IMAGE" >/dev/null 2>&1 || fail "image not found locally: $IMAGE"

REV="$(docker image inspect "$IMAGE" --format '{{index .Config.Labels "org.opencontainers.image.revision"}}')"
SHA="$(docker image inspect "$IMAGE" --format '{{index .Config.Labels "io.pommarket.git.sha"}}')"
BUILT="$(docker image inspect "$IMAGE" --format '{{index .Config.Labels "org.opencontainers.image.created"}}')"
# Image config digest (OCI config). Not the registry manifest digest.
DIGEST="$(docker image inspect "$IMAGE" --format '{{.Id}}')"

[[ -n "$REV" && "$REV" != "unknown" ]] || fail "missing org.opencontainers.image.revision label"
[[ -n "$SHA" && "$SHA" != "unknown" ]] || fail "missing io.pommarket.git.sha label"

if [[ -n "$EXPECTED_SHA" && "$REV" != "$EXPECTED_SHA" ]]; then
  fail "revision label ${REV} != expected ${EXPECTED_SHA}"
fi

for bin in pom-api pom-worker pom-historical-replay-worker pom-clob-capture pom-capture-supervisor; do
  docker run --rm --entrypoint test "$IMAGE" -x "/usr/local/bin/$bin" \
    || fail "missing or non-executable $bin"
done

docker run --rm --entrypoint test "$IMAGE" -f /usr/local/share/pom-market/backend-manifest.json \
  || fail "backend-manifest.json missing"

docker run --rm --entrypoint sh "$IMAGE" -ec \
  'grep -q "\"pom-api\"" /usr/local/share/pom-market/backend-manifest.json \
   && grep -q "\"pom-worker\"" /usr/local/share/pom-market/backend-manifest.json \
   && grep -q "\"pom-clob-capture\"" /usr/local/share/pom-market/backend-manifest.json' \
  || fail "manifest missing executable entries"

docker run --rm --entrypoint /usr/local/bin/backend-image-verify.sh "$IMAGE" \
  "$SHA" "$REV" "$BUILT" 0 "" verify >/dev/null \
  || fail "backend-image-verify.sh failed in container"

echo "verify-backend-image: OK image=${IMAGE} config_digest=${DIGEST} revision=${REV}"