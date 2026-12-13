#!/usr/bin/env bash
# Deploy order rule, run by production-deploy-entry.sh under the deploy flock, before the
# deploy root is moved or anything else on the host changes.
#
# A manual deploy (rollback, capture release, operator shell) is the owner's latest decision.
# An automatic deploy of a release pushed BEFORE that decision would undo it, so it is
# skipped. A release pushed after it deploys normally: a rollback holds until the next push
# to main, without anyone switching automatic deploy off.
#
# Input (caller environment only; the host cutover env file is not read here):
#   DEPLOY_MODE      automatic | manual (default manual: operator shells and older callers)
#   DEPLOY_ORDER_AT  automatic: creation time of the Backend image run (= the push), UTC
#                    YYYY-MM-DDTHH:MM:SSZ. manual: when the deploy was started (default now).
#   DEPLOY_RUN_ID, EXPECTED_GIT_SHA_FULL   recorded with a manual decision
#   POM_DEPLOY_STATE_DIR   default ~/.local/state/pommarket
#
# Exit: 0 continue, 75 skip (automatic release older than the last manual deploy), other
# values refuse. State: $POM_DEPLOY_STATE_DIR/last-manual-deploy (0600; no credentials).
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

state_value() {
  { grep -E "^$1=" "$state" || true; } | tail -n 1 | cut -d= -f2-
}

case "$mode" in
  manual)
    [[ -n "$order_at" ]] || order_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    [[ "$order_at" =~ $TS_RE ]] || fail "DEPLOY_ORDER_AT '${order_at}' is not UTC YYYY-MM-DDTHH:MM:SSZ"
    [[ -d "$state_dir" ]] || mkdir -p -m 700 "$state_dir"
    tmp="$(mktemp "${state}.XXXXXX")"
    chmod 600 "$tmp"
    {
      echo "requested_at=${order_at}"
      echo "run_id=${DEPLOY_RUN_ID:-}"
      echo "git_sha=${EXPECTED_GIT_SHA_FULL:-}"
    } >"$tmp"
    mv -f "$tmp" "$state"
    echo "production-deploy-order-gate: manual deploy recorded at ${order_at}; automatic releases pushed before it will be skipped"
    ;;
  automatic)
    [[ "$order_at" =~ $TS_RE ]] || fail "automatic deploy needs DEPLOY_ORDER_AT (UTC YYYY-MM-DDTHH:MM:SSZ), got '${order_at}'"
    if [[ ! -e "$state" ]]; then
      echo "production-deploy-order-gate: no manual deploy recorded; automatic release (pushed ${order_at}) continues"
      exit 0
    fi
    last="$(state_value requested_at)"
    [[ "$last" =~ $TS_RE ]] || fail "${state} is unreadable; automatic deploy stops until the owner checks it"
    # Same fixed-width UTC format: string order is time order.
    if [[ ! "$order_at" > "$last" ]]; then
      echo "production-deploy-order-gate: SKIP automatic release pushed ${order_at}: manual deploy (run $(state_value run_id), $(state_value git_sha)) was started ${last}; it stays until the next push to main"
      exit "$SKIP_RC"
    fi
    echo "production-deploy-order-gate: automatic release pushed ${order_at} is newer than the last manual deploy (${last}); continues"
    ;;
  *)
    fail "DEPLOY_MODE must be automatic or manual, got '${mode}'"
    ;;
esac
