#!/usr/bin/env bash
# Tests for resolve-release-source-sha.sh and detector alignment with build SHA.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FAILURES=0

fail() { echo "test-resolve-release-source: FAIL $*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { echo "test-resolve-release-source: OK $*"; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

git -C "$TMP" init -q
git -C "$TMP" config user.email "t@example.com"
git -C "$TMP" config user.name "t"

mkdir -p "$TMP/scripts/ci"
cp "$ROOT/scripts/ci/resolve-release-source-sha.sh" "$TMP/scripts/ci/"
cp "$ROOT/scripts/ci/requires-gdsm-db-validation.sh" "$TMP/scripts/ci/"
cp "$ROOT/scripts/ci/gdsm-db-validation-paths.txt" "$TMP/scripts/ci/"
chmod +x "$TMP/scripts/ci/"*.sh

echo base >"$TMP/README.md"
git -C "$TMP" add . && git -C "$TMP" commit -q -m "base"
MAIN="$(git -C "$TMP" rev-parse HEAD)"
git -C "$TMP" branch -M main

git -C "$TMP" checkout -q -b feature-gdsm
mkdir -p "$TMP/backend/src/gdsm"
echo x >"$TMP/backend/src/gdsm/change.rs"
git -C "$TMP" add . && git -C "$TMP" commit -q -m "gdsm"
FEATURE="$(git -C "$TMP" rev-parse HEAD)"

git -C "$TMP" checkout -q main
echo ui >>"$TMP/README.md"
git -C "$TMP" add . && git -C "$TMP" commit -q -m "ui-only"
MAIN_TIP="$(git -C "$TMP" rev-parse HEAD)"

# empty git_ref → workflow sha
eval "$(cd "$TMP" && GITHUB_EVENT_NAME=workflow_dispatch GITHUB_SHA="$MAIN_TIP" WORKFLOW_DISPATCH_GIT_REF= bash scripts/ci/resolve-release-source-sha.sh)"
[[ "$sha_full" == "$MAIN_TIP" ]] && ok "dispatch empty git_ref" || fail "dispatch empty git_ref"

# git_ref branch
eval "$(cd "$TMP" && GITHUB_EVENT_NAME=workflow_dispatch GITHUB_SHA="$MAIN_TIP" WORKFLOW_DISPATCH_GIT_REF=feature-gdsm bash scripts/ci/resolve-release-source-sha.sh)"
[[ "$sha_full" == "$FEATURE" ]] && ok "dispatch feature ref" || fail "dispatch feature ref"

# invalid ref
if (cd "$TMP" && GITHUB_EVENT_NAME=workflow_dispatch GITHUB_SHA="$MAIN_TIP" WORKFLOW_DISPATCH_GIT_REF=no-such-ref-xyz bash scripts/ci/resolve-release-source-sha.sh) >/dev/null 2>&1; then
  fail "invalid git_ref should fail"
else
  ok "invalid git_ref fails closed"
fi

# Detector: feature vs main tip (workflow sha ui-only, build feature)
if GITHUB_EVENT_NAME=workflow_dispatch GDSM_VALIDATION_SOURCE_SHA="$FEATURE" \
  bash "$TMP/scripts/ci/requires-gdsm-db-validation.sh" | grep -qx true; then
  ok "detector true for feature gdsm build"
else
  fail "detector feature gdsm"
fi

if GITHUB_EVENT_NAME=workflow_dispatch GDSM_VALIDATION_SOURCE_SHA="$MAIN_TIP" \
  bash "$TMP/scripts/ci/requires-gdsm-db-validation.sh" | grep -qx false; then
  ok "detector false for main ui-only at workflow sha"
else
  fail "detector main ui-only"
fi

if (( FAILURES > 0 )); then
  exit 1
fi
echo "test-resolve-release-source: all checks passed"