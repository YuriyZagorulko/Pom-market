#!/usr/bin/env bash
# Mock-based regression tests for scripts/lib/postgres-test-readiness.sh and path detector.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FAILURES=0

fail_test() {
  echo "test-postgres-test-readiness: FAIL $*" >&2
  FAILURES=$((FAILURES + 1))
}

pass() {
  echo "test-postgres-test-readiness: OK $*"
}

MOCK_DIR="$(mktemp -d)"
trap 'rm -rf "$MOCK_DIR"' EXIT

mkdir -p "${MOCK_DIR}/bin"
cat >"${MOCK_DIR}/bin/docker" <<'MOCK'
#!/usr/bin/env bash
set -uo pipefail
STATE_FILE="${MOCK_PG_STATE_FILE:?}"
CMD=${1:-}
shift || true

read_state() {
  # shellcheck disable=SC1090
  source "$STATE_FILE"
  : "${PS_CALLS:=0}"
  : "${TRANSITION_AFTER:=0}"
  : "${PROBE_COUNT:=0}"
  : "${UP_CALLS:=0}"
  : "${PSQL_CALLS:=0}"
}

write_state() {
  cat >"$STATE_FILE" <<EOF
COMPOSE_SUPPORTS_WAIT=${COMPOSE_SUPPORTS_WAIT:-1}
HEALTH=${HEALTH:-}
STATE=${STATE:-running}
PG_READY_AFTER=${PG_READY_AFTER:-0}
PROBE_COUNT=${PROBE_COUNT:-0}
PSQL_MODE=${PSQL_MODE:-ok}
PSQL_CALLS=${PSQL_CALLS:-0}
UP_CALLS=${UP_CALLS:-0}
PS_CALLS=${PS_CALLS:-0}
TRANSITION_AFTER=${TRANSITION_AFTER:-0}
EOF
}

if [[ "$CMD" != "compose" ]]; then
  echo "mock docker: unsupported: $CMD" >&2
  exit 1
fi

SUB=${1:-}
shift || true

case "$SUB" in
  up)
    if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
      echo "--wait"
      exit 0
    fi
    read_state
    UP_CALLS=$((UP_CALLS + 1))
    write_state
    exit 0
    ;;
  ps)
    read_state
    PS_CALLS=$((PS_CALLS + 1))
    if (( TRANSITION_AFTER > 0 && PS_CALLS >= TRANSITION_AFTER )); then
      HEALTH=healthy
    fi
    write_state
    fmt=""
    while [[ $# -gt 0 ]]; do
      if [[ "$1" == "--format" ]]; then
        fmt=$2
        shift 2
        continue
      fi
      shift
    done
    case "$fmt" in
      '{{.Health}}') printf '%s\n' "$HEALTH" ;;
      '{{.State}}') printf '%s\n' "$STATE" ;;
      *) printf '\n' ;;
    esac
    exit 0
    ;;
  exec)
    shift
    shift
    if [[ "${1:-}" == "pg_isready" ]]; then
      read_state
      PROBE_COUNT=$((PROBE_COUNT + 1))
      if (( PG_READY_AFTER >= 0 && PROBE_COUNT >= PG_READY_AFTER )); then
        HEALTH=healthy
      fi
      write_state
      if (( PROBE_COUNT >= PG_READY_AFTER )); then
        exit 0
      fi
      exit 1
    fi
    if [[ "${1:-}" == "psql" ]]; then
      read_state
      PSQL_CALLS=$((PSQL_CALLS + 1))
      write_state
      case "$PSQL_MODE" in
        ok) printf '1\n'; exit 0 ;;
        transient)
          if (( PSQL_CALLS < 3 )); then
            echo "FATAL:  the database system is shutting down" >&2
            exit 2
          fi
          printf '1\n'
          exit 0
          ;;
        permanent)
          echo "ERROR:  permission denied for database" >&2
          exit 1
          ;;
      esac
    fi
    exit 1
    ;;
  logs)
    exit 0
    ;;
  *)
    echo "mock compose subcommand unsupported: $SUB" >&2
    exit 1
    ;;
esac
MOCK
chmod +x "${MOCK_DIR}/bin/docker"

new_state_file() {
  mktemp
}

load_readiness_lib() {
  export MOCK_PG_STATE_FILE=$1
  export POSTGRES_READINESS_DOCKER="${MOCK_DIR}/bin/docker"
  export POSTGRES_READINESS_PROBE_INTERVAL_SEC=0
  # shellcheck disable=SC1090,SC1091
  source "${ROOT}/scripts/lib/postgres-test-readiness.sh"
}

run_case() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=healthy
STATE=running
PG_READY_AFTER=1
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_STABLE_PROBES=2
  postgres_readiness_wait_stable && pass "ready immediately after stable probes" || fail_test "ready immediately"
}

run_case_delayed() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=healthy
STATE=running
PG_READY_AFTER=3
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_STABLE_PROBES=2
  export POSTGRES_READINESS_TIMEOUT_SEC=10
  postgres_readiness_wait_stable && pass "ready after delayed probes" || fail_test "delayed ready"
}

run_case_timeout() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=starting
STATE=running
PG_READY_AFTER=99
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_TIMEOUT_SEC=1
  if postgres_readiness_wait_stable; then
    fail_test "timeout case"
  else
    pass "timeout exits nonzero"
  fi
}

run_case_restarting() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=healthy
STATE=restarting
PG_READY_AFTER=1
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_TIMEOUT_SEC=1
  if postgres_readiness_wait_stable; then
    fail_test "restarting"
  else
    pass "restarting blocks readiness"
  fi
}

run_case_unhealthy() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=unhealthy
STATE=running
PG_READY_AFTER=1
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  if postgres_readiness_wait_stable; then
    fail_test "unhealthy"
  else
    pass "unhealthy fails"
  fi
}

run_case_empty_health_pgready() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=
STATE=running
PG_READY_AFTER=0
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_TIMEOUT_SEC=1
  export POSTGRES_COMPOSE_HEALTHCHECK_EXPECTED=1
  if postgres_readiness_wait_stable; then
    fail_test "empty health must not become ready"
  else
    pass "empty health + pg_isready still blocked"
  fi
}

run_case_health_transition() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=starting
STATE=running
PG_READY_AFTER=1
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
PS_CALLS=0
TRANSITION_AFTER=2
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_STABLE_PROBES=2
  export POSTGRES_READINESS_TIMEOUT_SEC=5
  postgres_readiness_wait_stable && pass "transition to healthy" || fail_test "health transition"
}

run_case_service_start_propagates_failure() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=unhealthy
STATE=running
PG_READY_AFTER=0
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  if postgres_readiness_service_start; then
    fail_test "service_start should fail"
  else
    pass "service_start propagates failure"
  fi
}

run_case_starting_with_pg_ready() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=starting
STATE=running
PG_READY_AFTER=1
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_TIMEOUT_SEC=1
  if postgres_readiness_wait_stable; then
    fail_test "starting health should block despite probe success path"
  else
    pass "health=starting rejects readiness"
  fi
}

run_case_psql_transient() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=healthy
STATE=running
PG_READY_AFTER=0
PROBE_COUNT=0
PSQL_MODE=transient
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  postgres_readiness_exec_psql -U pommarket -d postgres -tc 'SELECT 1' >/dev/null \
    && pass "psql transient retries" || fail_test "psql transient"
}

run_case_psql_permanent() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=healthy
STATE=running
PG_READY_AFTER=0
PROBE_COUNT=0
PSQL_MODE=permanent
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_TIMEOUT_SEC=2
  if postgres_readiness_exec_psql -U pommarket -d postgres -tc 'SELECT 1' >/dev/null 2>&1; then
    fail_test "permanent psql"
  else
    pass "permanent psql fails fast"
  fi
}

run_case_single_up() {
  local state_file
  state_file="$(new_state_file)"
  cat >"$state_file" <<EOF
COMPOSE_SUPPORTS_WAIT=1
HEALTH=healthy
STATE=running
PG_READY_AFTER=1
PROBE_COUNT=0
PSQL_MODE=ok
PSQL_CALLS=0
UP_CALLS=0
EOF
  load_readiness_lib "$state_file"
  export POSTGRES_READINESS_STABLE_PROBES=2
  postgres_readiness_service_start
  # shellcheck disable=SC1090
  source "$state_file"
  [[ "${UP_CALLS:-0}" -eq 1 ]] && pass "single compose up" || fail_test "expected one compose up (got ${UP_CALLS:-0})"
}

run_case
run_case_delayed
run_case_timeout
run_case_restarting
run_case_unhealthy
run_case_empty_health_pgready
run_case_health_transition
run_case_service_start_propagates_failure
run_case_starting_with_pg_ready
run_case_psql_transient
run_case_psql_permanent
run_case_single_up

# --- requires-gdsm-db-validation.sh ---
tmp_repo="$(mktemp -d)"
trap 'rm -rf "$MOCK_DIR" "$tmp_repo"' EXIT
git -C "$tmp_repo" init -q
git -C "$tmp_repo" config user.email "test@example.com"
git -C "$tmp_repo" config user.name "test"
mkdir -p "$tmp_repo/scripts/ci"
cp "${ROOT}/scripts/ci/requires-gdsm-db-validation.sh" "$tmp_repo/scripts/ci/"
cp "${ROOT}/scripts/ci/gdsm-db-validation-paths.txt" "$tmp_repo/scripts/ci/"
chmod +x "$tmp_repo/scripts/ci/requires-gdsm-db-validation.sh"
printf 'ui only\n' >"$tmp_repo/README.md"
git -C "$tmp_repo" add . && git -C "$tmp_repo" commit -q -m "base"
printf 'x\n' >>"$tmp_repo/README.md"
git -C "$tmp_repo" add . && git -C "$tmp_repo" commit -q -m "ui"
if GITHUB_EVENT_NAME=push \
  GITHUB_EVENT_BEFORE="$(git -C "$tmp_repo" rev-parse HEAD~1)" \
  GITHUB_SHA="$(git -C "$tmp_repo" rev-parse HEAD)" \
  bash "$tmp_repo/scripts/ci/requires-gdsm-db-validation.sh" | grep -qx false; then
  pass "non-gdsm diff returns false"
else
  fail_test "non-gdsm diff should be false"
fi

mkdir -p "$tmp_repo/backend/src/gdsm"
echo 'touch' >"$tmp_repo/backend/src/gdsm/touch.rs"
git -C "$tmp_repo" add . && git -C "$tmp_repo" commit -q -m "gdsm"
if GITHUB_EVENT_NAME=push \
  GITHUB_EVENT_BEFORE="$(git -C "$tmp_repo" rev-parse HEAD~1)" \
  GITHUB_SHA="$(git -C "$tmp_repo" rev-parse HEAD)" \
  bash "$tmp_repo/scripts/ci/requires-gdsm-db-validation.sh" | grep -qx true; then
  pass "gdsm path diff returns true"
else
  fail_test "gdsm path diff should be true"
fi

if GDSM_VALIDATION_PUBLISH_ONLY=true GITHUB_SHA="$(git -C "$tmp_repo" rev-parse HEAD)" \
  bash "$tmp_repo/scripts/ci/requires-gdsm-db-validation.sh" | grep -qx false; then
  pass "publish_only forces false"
else
  fail_test "publish_only"
fi

if (( FAILURES > 0 )); then
  echo "test-postgres-test-readiness: ${FAILURES} failure(s)" >&2
  exit 1
fi

echo "test-postgres-test-readiness: all checks passed"