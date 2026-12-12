#!/usr/bin/env bash
# Tests for assert-release-sha-on-main.sh in a throwaway repository (no network).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
GUARD="${ROOT}/scripts/ci/assert-release-sha-on-main.sh"
FAILURES=0
fail() { echo "test-assert-release-sha-on-main: FAIL $*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { echo "test-assert-release-sha-on-main: OK $*"; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
git -C "$TMP" init -q -b main
git -C "$TMP" config user.email "t@example.com"
git -C "$TMP" config user.name "t"
git -C "$TMP" commit -q --allow-empty -m base
BASE="$(git -C "$TMP" rev-parse HEAD)"
git -C "$TMP" commit -q --allow-empty -m tip
TIP="$(git -C "$TMP" rev-parse HEAD)"
git -C "$TMP" checkout -q -b feature "$BASE"
git -C "$TMP" commit -q --allow-empty -m feature
FEATURE="$(git -C "$TMP" rev-parse HEAD)"

run() { (cd "$TMP" && RELEASE_MAIN_REF=main bash "$GUARD" "$1") >/dev/null 2>&1; }

run "$TIP" && ok "main tip accepted" || fail "main tip refused"
run "$BASE" && ok "older main commit accepted" || fail "older main commit refused"
run "$FEATURE" && fail "feature commit accepted" || ok "feature commit refused"
run "${TIP:0:12}" && fail "short sha accepted" || ok "short sha refused"
run "0000000000000000000000000000000000000000" && fail "unknown sha accepted" || ok "unknown sha refused"

[[ "$FAILURES" -eq 0 ]] || exit 1
