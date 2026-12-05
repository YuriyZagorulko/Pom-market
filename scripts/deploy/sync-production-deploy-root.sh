#!/usr/bin/env bash
# Pin the production git checkout to the release commit from CI (immutable deploy scripts).
set -euo pipefail

fail() {
  echo "sync-production-deploy-root: $*" >&2
  exit 1
}

POM_DEPLOY_ROOT="${POM_DEPLOY_ROOT:?set POM_DEPLOY_ROOT}"
EXPECTED_GIT_SHA_FULL="${EXPECTED_GIT_SHA_FULL:-${POM_GIT_SHA_FULL:-}}"

[[ -n "$EXPECTED_GIT_SHA_FULL" ]] || fail "EXPECTED_GIT_SHA_FULL or POM_GIT_SHA_FULL required"
[[ "$EXPECTED_GIT_SHA_FULL" =~ ^[0-9a-f]{40}$ ]] || fail "invalid EXPECTED_GIT_SHA_FULL"

cd "$POM_DEPLOY_ROOT"

if ! git fetch origin "$EXPECTED_GIT_SHA_FULL" --depth=1 2>/dev/null; then
  if ! git fetch origin --depth=100 2>/dev/null; then
    fail "git fetch failed for ${EXPECTED_GIT_SHA_FULL} (check network and origin remote)"
  fi
fi

if ! git cat-file -e "${EXPECTED_GIT_SHA_FULL}^{commit}" 2>/dev/null; then
  fail "commit ${EXPECTED_GIT_SHA_FULL} not found on origin after fetch"
fi

git checkout -f "$EXPECTED_GIT_SHA_FULL"

got="$(git rev-parse HEAD)"
[[ "$got" == "$EXPECTED_GIT_SHA_FULL" ]] \
  || fail "checkout mismatch: HEAD=${got} expected=${EXPECTED_GIT_SHA_FULL}"

echo "sync-production-deploy-root: OK at ${got}"