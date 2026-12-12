#!/usr/bin/env bash
# Fails unless the given commit is reachable from origin/main.
# Release gate for registry publish and production deploy: a manual workflow_dispatch from a
# feature branch, a git_ref override or a publish_only artifact must not reach production.
set -euo pipefail

SHA="${1:?usage: assert-release-sha-on-main.sh <full commit sha>}"
MAIN_REF="${RELEASE_MAIN_REF:-origin/main}"

[[ "$SHA" =~ ^[0-9a-f]{40}$ ]] || {
  echo "assert-release-sha-on-main: not a full commit sha: ${SHA}" >&2
  exit 1
}

if [[ "$MAIN_REF" == "origin/main" ]]; then
  git fetch --no-tags --quiet origin +refs/heads/main:refs/remotes/origin/main
fi

git cat-file -e "${SHA}^{commit}" 2>/dev/null || {
  echo "assert-release-sha-on-main: ${SHA} is not in this repository's history" >&2
  exit 1
}

if git merge-base --is-ancestor "$SHA" "$MAIN_REF"; then
  echo "assert-release-sha-on-main: OK ${SHA} is on ${MAIN_REF}"
else
  echo "assert-release-sha-on-main: refused: ${SHA} is not on ${MAIN_REF}; merge it to main first" >&2
  exit 1
fi
