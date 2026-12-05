#!/usr/bin/env bash
# Emit "true" or "false" (stdout) for whether GDSM DB tests must gate backend publish.
# Exit nonzero on detector errors (fail closed for the workflow step).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PATTERNS_FILE="${ROOT}/scripts/ci/gdsm-db-validation-paths.txt"

EVENT_NAME="${GITHUB_EVENT_NAME:-}"
BEFORE_SHA="${GITHUB_EVENT_BEFORE:-${GDSM_VALIDATION_BEFORE_SHA:-}}"
SOURCE_SHA="${GDSM_VALIDATION_SOURCE_SHA:-${GITHUB_SHA:-${GDSM_VALIDATION_AFTER_SHA:-}}}"
BASE_SHA="${GITHUB_EVENT_PULL_REQUEST_BASE_SHA:-${GDSM_VALIDATION_BASE_SHA:-}}"
PUBLISH_ONLY="${GDSM_VALIDATION_PUBLISH_ONLY:-false}"

if [[ ! -f "$PATTERNS_FILE" ]]; then
  echo "requires-gdsm-db-validation: missing patterns file: $PATTERNS_FILE" >&2
  exit 1
fi

if [[ -z "$SOURCE_SHA" ]]; then
  echo "requires-gdsm-db-validation: missing source SHA" >&2
  exit 1
fi

path_matches_pattern() {
  local path=$1
  local pattern
  while IFS= read -r pattern || [[ -n "$pattern" ]]; do
    [[ -z "$pattern" || "$pattern" =~ ^[[:space:]]*# ]] && continue
    pattern="${pattern%%#*}"
    pattern="${pattern%"${pattern##*[![:space:]]}"}"
    if [[ "$path" == $pattern ]]; then
      return 0
    fi
  done <"$PATTERNS_FILE"
  return 1
}

any_path_requires_validation() {
  local file
  while IFS= read -r file || [[ -n "$file" ]]; do
    [[ -z "$file" ]] && continue
    if path_matches_pattern "$file"; then
      return 0
    fi
  done
  return 1
}

collect_changed_files() {
  if [[ "$EVENT_NAME" == "pull_request" && -n "$BASE_SHA" ]]; then
    git -C "$ROOT" diff --name-only "$BASE_SHA" "$SOURCE_SHA"
    return 0
  fi

  if [[ "$EVENT_NAME" == "push" && -n "$BEFORE_SHA" && "$BEFORE_SHA" != "0000000000000000000000000000000000000000" ]]; then
    git -C "$ROOT" diff --name-only "$BEFORE_SHA" "$SOURCE_SHA"
    return 0
  fi

  if [[ "$EVENT_NAME" == "workflow_dispatch" ]]; then
    local merge_base=""
    merge_base="$(git -C "$ROOT" merge-base origin/main "$SOURCE_SHA" 2>/dev/null || true)"
    if [[ -z "$merge_base" ]]; then
      merge_base="$(git -C "$ROOT" rev-parse "${SOURCE_SHA}^" 2>/dev/null || true)"
    fi
    if [[ -n "$merge_base" ]]; then
      git -C "$ROOT" diff --name-only "$merge_base" "$SOURCE_SHA"
    else
      git -C "$ROOT" show --name-only --pretty=format: "$SOURCE_SHA"
    fi
    return 0
  fi

  if [[ -n "$BEFORE_SHA" && "$BEFORE_SHA" != "0000000000000000000000000000000000000000" ]]; then
    git -C "$ROOT" diff --name-only "$BEFORE_SHA" "$SOURCE_SHA"
    return 0
  fi

  git -C "$ROOT" show --name-only --pretty=format: "$SOURCE_SHA"
}

main() {
  if [[ "$PUBLISH_ONLY" == "true" ]]; then
    echo "false"
    return 0
  fi

  local files
  if ! files="$(collect_changed_files)"; then
    exit 1
  fi

  if [[ -z "${files//$'\n'/}" ]]; then
    echo "false"
    return 0
  fi

  if any_path_requires_validation <<<"$files"; then
    echo "true"
  else
    echo "false"
  fi
}

main "$@"