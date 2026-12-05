#!/usr/bin/env bash
# Resolve immutable backend release source SHA (stdout: sha_full= / sha_short= for GITHUB_OUTPUT).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

EVENT_NAME="${GITHUB_EVENT_NAME:-}"
WORKFLOW_SHA="${GITHUB_SHA:-}"
GIT_REF_INPUT="${WORKFLOW_DISPATCH_GIT_REF:-}"

resolve_ref() {
  local ref=$1
  if git rev-parse --verify "${ref}^{commit}" >/dev/null 2>&1; then
    git rev-parse "${ref}^{commit}"
    return 0
  fi
  if git fetch --no-tags --depth=1 origin "${ref}" >/dev/null 2>&1 \
    && git rev-parse --verify "${ref}^{commit}" >/dev/null 2>&1; then
    git rev-parse "${ref}^{commit}"
    return 0
  fi
  return 1
}

FULL=""
if [[ "$EVENT_NAME" == "workflow_dispatch" && -n "$GIT_REF_INPUT" ]]; then
  if ! FULL="$(resolve_ref "$GIT_REF_INPUT")"; then
    echo "resolve-release-source-sha: unresolvable git_ref: ${GIT_REF_INPUT}" >&2
    exit 1
  fi
else
  FULL="$WORKFLOW_SHA"
  if [[ -z "$FULL" ]]; then
    FULL="$(git rev-parse HEAD)"
  fi
  if ! git cat-file -e "${FULL}^{commit}" 2>/dev/null; then
    echo "resolve-release-source-sha: missing or invalid workflow SHA: ${FULL}" >&2
    exit 1
  fi
fi

SHORT="$(git rev-parse --short=12 "$FULL")"
echo "sha_full=${FULL}"
echo "sha_short=${SHORT}"