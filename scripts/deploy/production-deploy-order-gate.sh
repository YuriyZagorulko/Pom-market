#!/usr/bin/env bash
# Deploy order rule, run by production-deploy-entry.sh under the deploy flock, before the
# deploy root is moved or anything else on the host changes.
#
# A manual deploy (rollback, capture release, operator shell) is the owner's latest decision.
# An automatic deploy of a release pushed BEFORE that decision would undo it, so it is
# skipped. A release pushed after it deploys normally: a rollback holds until the next push
# to main, without anyone switching automatic deploy off.
#
# Automatic deploys also never go backwards: every automatic deploy that passes records its
# push time (last-automatic-deploy), and a later automatic deploy of an OLDER push is skipped
# (a delayed or re-run workflow cannot overwrite a newer release). The same push may deploy
# again (re-run of a failed deploy). Finally the release must still be the tip of origin/main
# (git ls-remote in the deploy root): a release overtaken by a newer push is skipped, the
# newer push's own deploy follows. Several pushes therefore converge on the latest commit.
#
# Input (caller environment only; the host cutover env file is not read here):
#   DEPLOY_MODE      automatic | manual (default manual: operator shells and older callers)
#   DEPLOY_ORDER_AT  automatic: creation time of the Backend image run (= the push), UTC
#                    YYYY-MM-DDTHH:MM:SSZ. manual: when the deploy was started (default now).
#   DEPLOY_RUN_ID, EXPECTED_GIT_SHA_FULL   recorded with a manual decision
#   POM_DEPLOY_STATE_DIR   default ~/.local/state/pommarket
#   POM_DEPLOY_ROOT        deploy root checkout whose origin is the GitHub repository
#
# Exit: 0 continue, 75 skip (automatic release older than the last manual or automatic
# deploy, or no longer the tip of main), other values refuse. State (0600, no credentials):
# $POM_DEPLOY_STATE_DIR/last-manual-deploy and last-automatic-deploy.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"

SKIP_RC=75
fail() {
  echo "production-deploy-order-gate: refused: $*" >&2
  exit 1
}

pom_deploy_lock_assert_held || fail "deployment flock not held on FD 9"

TS_RE='^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$'
mode="${DEPLOY_MODE:-manual}"
order_at="${DEPLOY_ORDER_AT:-}"
state_dir="${POM_DEPLOY_STATE_DIR:-$HOME/.local/state/pommarket}"
state="${state_dir}/last-manual-deploy"
auto_state="${state_dir}/last-automatic-deploy"

state_value() {
  { grep -E "^$1=" "${2:-$state}" || true; } | tail -n 1 | cut -d= -f2-
}

write_state() {
  local file="$1" at="$2" tmp
  [[ -d "$state_dir" ]] || mkdir -p -m 700 "$state_dir"
  tmp="$(mktemp "${file}.XXXXXX")"
  chmod 600 "$tmp"
  {
    echo "requested_at=${at}"
    echo "run_id=${DEPLOY_RUN_ID:-}"
    echo "git_sha=${EXPECTED_GIT_SHA_FULL:-}"
  } >"$tmp"
  mv -f "$tmp" "$file"
}

case "$mode" in
  manual)
    [[ -n "$order_at" ]] || order_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    [[ "$order_at" =~ $TS_RE ]] || fail "DEPLOY_ORDER_AT '${order_at}' is not UTC YYYY-MM-DDTHH:MM:SSZ"
    write_state "$state" "$order_at"
    echo "production-deploy-order-gate: manual deploy recorded at ${order_at}; automatic releases pushed before it will be skipped"
    ;;
  automatic)
    [[ "$order_at" =~ $TS_RE ]] || fail "automatic deploy needs DEPLOY_ORDER_AT (UTC YYYY-MM-DDTHH:MM:SSZ), got '${order_at}'"
    [[ "${EXPECTED_GIT_SHA_FULL:-}" =~ ^[0-9a-f]{40}$ ]] || fail "automatic deploy needs EXPECTED_GIT_SHA_FULL"
    if [[ -e "$state" ]]; then
      last="$(state_value requested_at)"
      [[ "$last" =~ $TS_RE ]] || fail "${state} is unreadable; automatic deploy stops until the owner checks it"
      # Same fixed-width UTC format: string order is time order.
      if [[ ! "$order_at" > "$last" ]]; then
        echo "production-deploy-order-gate: SKIP automatic release pushed ${order_at}: manual deploy (run $(state_value run_id), $(state_value git_sha)) was started ${last}; it stays until the next push to main"
        exit "$SKIP_RC"
      fi
    fi
    if [[ -e "$auto_state" ]]; then
      last_auto="$(state_value requested_at "$auto_state")"
      [[ "$last_auto" =~ $TS_RE ]] || fail "${auto_state} is unreadable; automatic deploy stops until the owner checks it"
      if [[ "$order_at" < "$last_auto" ]]; then
        echo "production-deploy-order-gate: SKIP automatic release pushed ${order_at}: a newer push (${last_auto}, $(state_value git_sha "$auto_state")) was already deployed"
        exit "$SKIP_RC"
      fi
    fi
    # Final check against main: only the current tip of main may be promoted.
    [[ -n "${POM_DEPLOY_ROOT:-}" ]] || fail "POM_DEPLOY_ROOT unset (needed to read origin/main)"
    tip="$(git -C "$POM_DEPLOY_ROOT" ls-remote origin refs/heads/main 2>/dev/null | awk '{print $1}' | head -n 1)" || tip=""
    [[ "$tip" =~ ^[0-9a-f]{40}$ ]] || fail "cannot read origin/main from ${POM_DEPLOY_ROOT}; refusing to promote a release that may be stale"
    if [[ "$tip" != "$EXPECTED_GIT_SHA_FULL" ]]; then
      echo "production-deploy-order-gate: SKIP automatic release ${EXPECTED_GIT_SHA_FULL}: origin/main is now ${tip}; that push deploys instead"
      exit "$SKIP_RC"
    fi
    write_state "$auto_state" "$order_at"
    echo "production-deploy-order-gate: automatic release ${EXPECTED_GIT_SHA_FULL} (pushed ${order_at}) is the tip of main and newer than every earlier deploy; continues"
    ;;
  *)
    fail "DEPLOY_MODE must be automatic or manual, got '${mode}'"
    ;;
esac
