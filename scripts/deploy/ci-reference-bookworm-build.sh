#!/usr/bin/env bash
# Reference: same bookworm Dockerfile build as GitHub Actions (local BuildKit + optional --no-cache).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

export DOCKER_BUILDKIT=1
SHA="$(git rev-parse --short=12 HEAD)"
SHA_FULL="$(git rev-parse HEAD)"
BUILD_TIME="$(git show -s --format=%cI HEAD)"
NO_CACHE="${1:-}"

args=(docker buildx build --load -f docker/backend.Dockerfile
  --build-arg "GIT_SHA=${SHA}"
  --build-arg "GIT_SHA_FULL=${SHA_FULL}"
  --build-arg "BUILD_TIME=${BUILD_TIME}"
  --build-arg "REQUIRE_GIT_SHA=1"
  -t "pom-market-backend:${SHA}"
  .)

if [[ "$NO_CACHE" == "--no-cache" ]]; then
  args+=(--no-cache)
fi

"${args[@]}"

ID=$(docker create "pom-market-backend:${SHA}")
docker cp "$ID:/usr/local/bin/pom-api" /tmp/pom-api-ref
docker rm "$ID"
docker run --rm -v /tmp/pom-api-ref:/t:ro \
  debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e \
  sh -ec 'ldd /t >/dev/null'

echo "ci-reference-bookworm-build: OK pom-market-backend:${SHA}"