#!/usr/bin/env bash
# CI: after admin and user images were built (loaded) from the release commit, check their
# revision labels and save them for the publish job.
#   env: GIT_SHA_FULL (release commit), ADMIN_IMAGE, USER_IMAGE (local refs)
# Writes .deploy/frontend-images.env and .deploy/pom-market-frontend-images.tar.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
fail() { echo "ci-package-frontend-images: $*" >&2; exit 1; }
[[ "${GIT_SHA_FULL:-}" =~ ^[0-9a-f]{40}$ ]] || fail "GIT_SHA_FULL must be a full commit sha"
mkdir -p "${ROOT}/.deploy"
out="${ROOT}/.deploy/frontend-images.env"
printf 'POM_GIT_SHA_FULL=%s\n' "$GIT_SHA_FULL" >"$out"
for app in admin user; do
  up="$(printf '%s' "$app" | tr '[:lower:]' '[:upper:]')"
  var="${up}_IMAGE"
  ref="${!var:-}"
  [[ -n "$ref" ]] || fail "${var} unset"
  rev="$(docker image inspect "$ref" --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}')" \
    || fail "image ${ref} not found"
  [[ "$rev" == "$GIT_SHA_FULL" ]] || fail "${ref} revision label ${rev:-none} != ${GIT_SHA_FULL}"
  cfg="$(bash "${ROOT}/scripts/deploy/resolve-image-config-digest.sh" "$ref")"
  [[ "$cfg" =~ ^sha256:[0-9a-f]{64}$ ]] || fail "cannot resolve the config digest of ${ref}"
  printf 'POM_%s_LOCAL_IMAGE=%s\nPOM_%s_IMAGE_CONFIG_DIGEST=%s\n' "$up" "$ref" "$up" "$cfg" >>"$out"
done
docker save "$ADMIN_IMAGE" "$USER_IMAGE" -o "${ROOT}/.deploy/pom-market-frontend-images.tar"
echo "ci-package-frontend-images: OK"
cat "$out"
