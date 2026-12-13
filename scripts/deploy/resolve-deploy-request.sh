#!/usr/bin/env bash
# First step of .github/workflows/production-deploy.yml: turns the trigger into one release
# request, written to $GITHUB_OUTPUT (or stdout when unset):
#   deploy            true | false (false = nothing to deploy; the job ends green, skipped)
#   mode              automatic | manual
#   run_id            backend-image.yml run id whose published release is deployed
#   git_sha           full commit SHA of that release
#   recreate_capture  0 | 1 (always 0 for automatic)
#   order_at          automatic: creation time of the Backend image run (the push);
#                     manual: now. UTC YYYY-MM-DDTHH:MM:SSZ, for the host order rule
#                     (production-deploy-order-gate.sh)
#   reason            text for the job summary
#
# Input (environment):
#   EVENT_NAME        workflow_run | workflow_dispatch
#   AUTO_RUN_ID, AUTO_SHA, AUTO_CREATED_AT       workflow_run: the finished Backend image run
#   MANUAL_RUN_ID, MANUAL_SHA, MANUAL_RECREATE, MANUAL_REASON   workflow_dispatch inputs
#   RELEASE_MAIN_REF  ref holding the tip of main (default origin/main, fetched; tests pass a
#                     local ref)
#
# The automatic path deploys only the current tip of main. A release overtaken by a newer
# push, or an old run re-run later, resolves to deploy=false: production never moves back to
# an older commit automatically. The manual path keeps any published release on main
# (rollback); assert-release-sha-on-main.sh checks ancestry later in the job.
#
# It validates shape only. Publication, artifact identity and digests are checked by the
# later steps (Check the release run, verify-deploy-authorization.sh).
set -euo pipefail

TS_RE='^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$'

fail() {
  echo "resolve-deploy-request: refused: $*" >&2
  exit 1
}

emit() {
  local key="$1" value="$2"
  # One line per value: a newline in a value would let it forge another output.
  value="${value//$'\n'/ }"
  value="${value//$'\r'/ }"
  if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    printf '%s=%s\n' "$key" "$value" >>"$GITHUB_OUTPUT"
  else
    printf '%s=%s\n' "$key" "$value"
  fi
}

EVENT_NAME="${EVENT_NAME:-}"
MAIN_REF="${RELEASE_MAIN_REF:-origin/main}"

case "$EVENT_NAME" in
  workflow_run)
    run_id="${AUTO_RUN_ID:-}"
    sha="${AUTO_SHA:-}"
    [[ "$run_id" =~ ^[0-9]+$ ]] || fail "workflow_run id is not numeric: '${run_id}'"
    [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || fail "workflow_run head_sha is not a full commit SHA: '${sha}'"
    created="${AUTO_CREATED_AT:-}"
    [[ "$created" =~ $TS_RE ]] || fail "workflow_run created_at is not UTC YYYY-MM-DDTHH:MM:SSZ: '${created}'"
    if [[ "$MAIN_REF" == "origin/main" ]]; then
      git fetch --no-tags --quiet origin +refs/heads/main:refs/remotes/origin/main
    fi
    tip="$(git rev-parse --verify --quiet "${MAIN_REF}^{commit}")" || fail "cannot resolve ${MAIN_REF}"
    emit mode automatic
    emit run_id "$run_id"
    emit git_sha "$sha"
    emit recreate_capture 0
    emit order_at "$created"
    if [[ "$sha" != "$tip" ]]; then
      emit deploy false
      emit reason "superseded: release ${sha} (run ${run_id}) is not the tip of main (${tip}); the newer push deploys itself"
      echo "resolve-deploy-request: skip: ${sha} is not the tip of main (${tip})"
      exit 0
    fi
    emit deploy true
    emit reason "automatic: Backend image run ${run_id} for push ${sha}"
    echo "resolve-deploy-request: automatic deploy of ${sha} (run ${run_id}), capture not recreated"
    ;;
  workflow_dispatch)
    run_id="${MANUAL_RUN_ID:-}"
    sha="${MANUAL_SHA:-}"
    recreate="${MANUAL_RECREATE:-0}"
    reason="${MANUAL_REASON:-}"
    [[ "$run_id" =~ ^[0-9]+$ ]] || fail "release_run_id must be a numeric workflow run id"
    [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || fail "confirm_git_sha must be the full 40-character lowercase commit SHA"
    [[ "$recreate" == "0" || "$recreate" == "1" ]] || fail "recreate_capture must resolve to 0 or 1"
    [[ -n "${reason//[[:space:]]/}" ]] || fail "reason is required"
    emit mode manual
    emit run_id "$run_id"
    emit git_sha "$sha"
    emit recreate_capture "$recreate"
    emit order_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    emit deploy true
    emit reason "manual: ${reason}"
    echo "resolve-deploy-request: manual deploy of ${sha} (run ${run_id}), recreate_capture=${recreate}"
    ;;
  *)
    fail "unsupported event '${EVENT_NAME}' (workflow_run or workflow_dispatch only)"
    ;;
esac
