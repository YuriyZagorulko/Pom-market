#!/usr/bin/env bash
# Regression tests for production deploy serialization, compose recovery, and gates.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
DEPLOY="$ROOT/scripts/deploy"

failures=0
fail_test() {
  echo "test-production-deploy-reliability: FAIL $*" >&2
  failures=$((failures + 1))
}

pass() {
  echo "test-production-deploy-reliability: OK $*"
}

# --- GDSM DB release gating + deploy concurrency ---
bash "$DEPLOY/test-ci-gdsm-release-gating.sh" && pass "GDSM DB release gating policy" \
  || fail_test "GDSM DB release gating policy (see test-ci-gdsm-release-gating.sh)"

# --- GitHub Actions deploy concurrency gate ---
if grep -q 'group: pom-market-production-deploy' "$ROOT/.github/workflows/production-deploy.yml"; then
  pass "workflow deploy concurrency group present"
else
  fail_test "production-deploy.yml missing production deploy concurrency group"
fi

# --- Release/deploy gates: manual deploy, preflight before mutation, tag immutability ---
bash "$DEPLOY/test-production-deploy-gates.sh" && pass "release/deploy gates (test-production-deploy-gates.sh)" \
  || fail_test "release/deploy gates (see test-production-deploy-gates.sh)"

# --- D3: shared system lock path (not $HOME) ---
if grep -q '/run/lock/pommarket' "$DEPLOY/production-deploy-lock-lib.sh"; then
  pass "lock lib uses /run/lock/pommarket"
else
  fail_test "lock lib must use shared /run/lock/pommarket"
fi
if [[ -f "$ROOT/deploy/systemd/pommarket-deploy.conf" ]]; then
  grep -q '/run/lock/pommarket' "$ROOT/deploy/systemd/pommarket-deploy.conf" && pass "tmpfiles config present" \
    || fail_test "tmpfiles config missing path"
else
  fail_test "deploy/systemd/pommarket-deploy.conf missing"
fi
if grep -q '\${HOME}' "$DEPLOY/with-production-deploy-lock.sh" 2>/dev/null; then
  fail_test "with-production-deploy-lock must not default to HOME"
fi

# --- D1: git checkout only under lock (no fetch/checkout before lock in SSH path) ---
if grep -vE '^\s*#' "$DEPLOY/ci-ssh-production-deploy.sh" | grep -qE 'git (fetch|checkout)'; then
  fail_test "ci-ssh must not run git fetch/checkout on the CI runner"
fi
if ! grep -q 'production-deploy-entry.sh' "$DEPLOY/ci-ssh-production-deploy.sh"; then
  fail_test "ci-ssh must exec production-deploy-entry under lock"
fi
if ! grep -q 'with-production-deploy-lock' "$DEPLOY/ci-ssh-production-deploy.sh"; then
  fail_test "ci-ssh must use with-production-deploy-lock"
fi
if grep -q 'git checkout' "$DEPLOY/ci-remote-locked-cutover.sh" || grep -q 'git fetch' "$DEPLOY/ci-remote-locked-cutover.sh"; then
  fail_test "ci-remote must not git checkout outside sync script under lock"
fi
if ! grep -q 'with-production-deploy-lock' "$DEPLOY/ci-remote-locked-cutover.sh"; then
  fail_test "ci-remote must acquire lock before entry"
fi
pass "git mutations only via sync under host lock"

# --- Webhook must not auto-trigger competing deploy ---
if grep -qE 'curl.*COOLIFY_DEPLOY_WEBHOOK' "$DEPLOY/ci-ssh-production-deploy.sh"; then
  fail_test "ci-ssh must not POST Coolify webhook automatically"
else
  pass "webhook auto-invoke disabled in ci-ssh"
fi

# --- D2: ENV-only bypass removed ---
if grep -q 'POM_DEPLOY_LOCK_HELD' "$DEPLOY/production-remote-cutover.sh"; then
  fail_test "cutover must not trust POM_DEPLOY_LOCK_HELD alone"
fi
if ! grep -q 'pom_deploy_lock_assert_held' "$DEPLOY/production-remote-cutover.sh"; then
  fail_test "cutover must call pom_deploy_lock_assert_held when invoked directly"
fi
if ! grep -q 'pom_deploy_lock_assert_held' "$DEPLOY/production-deploy-entry.sh"; then
  fail_test "entry must assert flock on FD 9"
fi

LOCK_DIR="$(mktemp -d)"
trap 'rm -rf "$LOCK_DIR"' EXIT
export POM_PRODUCTION_DEPLOY_LOCK_DIR="$LOCK_DIR"
export POM_PRODUCTION_DEPLOY_LOCK_FILE="${LOCK_DIR}/production-deploy.lock"
export POM_PRODUCTION_DEPLOY_STATE_FILE="${LOCK_DIR}/production-deploy.state"
export POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC=60

# FD 9 assert rejects without lock
# shellcheck disable=SC1091
source "$DEPLOY/production-deploy-lock-lib.sh"
if pom_deploy_lock_assert_held 2>/dev/null; then
  fail_test "assert_held must fail without FD 9 flock"
else
  pass "lock bypass without FD 9 rejected"
fi

# --- flock serialization ---
HOLD="${LOCK_DIR}/hold"
"$DEPLOY/with-production-deploy-lock.sh" bash -c "touch '$HOLD'; sleep 2" &
holder=$!
for _ in $(seq 1 50); do
  [[ -f "$HOLD" ]] && break
  sleep 0.05
done
[[ -f "$HOLD" ]] || fail_test "holder did not start"

waiter_started=$(date +%s)
"$DEPLOY/with-production-deploy-lock.sh" bash -c "echo waiter >>'${LOCK_DIR}/waiter.log'" &
waiter=$!
sleep 0.3
if [[ -f "${LOCK_DIR}/waiter.log" ]]; then
  fail_test "second deploy entered lock while holder active"
else
  pass "concurrent deploy blocked while lock held"
fi
wait "$holder" || fail_test "holder failed"
wait "$waiter" || fail_test "waiter failed"
waiter_done=$(date +%s)
[[ -f "${LOCK_DIR}/waiter.log" ]] || fail_test "waiter never ran"
(( waiter_done - waiter_started >= 1 )) && pass "lock released after success" || fail_test "waiter did not wait"

if "$DEPLOY/with-production-deploy-lock.sh" false 2>/dev/null; then
  fail_test "failing command should be non-zero"
fi
"$DEPLOY/with-production-deploy-lock.sh" bash -c 'exit 0' && pass "lock released after failure"

# Two users same lock file path (simulate via shared POM_PRODUCTION_DEPLOY_LOCK_DIR)
USER_A="${LOCK_DIR}/user-a"
USER_B="${LOCK_DIR}/user-b"
mkdir -p "$USER_A" "$USER_B"
export POM_PRODUCTION_DEPLOY_LOCK_DIR="${LOCK_DIR}/shared-lock"
export POM_PRODUCTION_DEPLOY_LOCK_FILE="${POM_PRODUCTION_DEPLOY_LOCK_DIR}/production-deploy.lock"
export POM_PRODUCTION_DEPLOY_STATE_FILE="${POM_PRODUCTION_DEPLOY_LOCK_DIR}/production-deploy.state"
mkdir -p "$POM_PRODUCTION_DEPLOY_LOCK_DIR"
(
  export HOME="$USER_A"
  "$DEPLOY/with-production-deploy-lock.sh" bash -c "sleep 1; touch ${LOCK_DIR}/ua-done"
) &
ua=$!
sleep 0.15
B_LOG="${LOCK_DIR}/b.log"
HOME="$USER_B" POM_PRODUCTION_DEPLOY_LOCK_DIR="${POM_PRODUCTION_DEPLOY_LOCK_DIR}" \
  POM_PRODUCTION_DEPLOY_LOCK_FILE="${POM_PRODUCTION_DEPLOY_LOCK_FILE}" \
  POM_PRODUCTION_DEPLOY_STATE_FILE="${POM_PRODUCTION_DEPLOY_STATE_FILE}" \
  "$DEPLOY/with-production-deploy-lock.sh" bash -c "echo b-ran >>${B_LOG}" &
ub=$!
sleep 0.2
if [[ -f "$B_LOG" ]] && [[ ! -f "${LOCK_DIR}/ua-done" ]]; then
  fail_test "user B acquired lock while user A still held it"
fi
wait "$ua" 2>/dev/null || true
wait "$ub" 2>/dev/null || true
[[ -f "$B_LOG" ]] && pass "different HOME same lock dir serializes holders" || fail_test "user B never ran after A released"

# --- compose recovery mocks ---
MOCK_DIR="$(mktemp -d)"
MOCK_LOG="${MOCK_DIR}/compose.log"
export MOCK_DIR MOCK_LOG

cat >"${MOCK_DIR}/compose_state.sh" <<'MOCK'
compose_state_file() { echo "${MOCK_DIR}/state.env"; }
_state_get() { grep -q "^$1=" "$(compose_state_file)" 2>/dev/null && sed -n "s/^$1=//p" "$(compose_state_file)" | head -1 || true; }
_state_set() { local k=$1 v=$2; touch "$(compose_state_file)"; grep -v "^${k}=" "$(compose_state_file)" 2>/dev/null >"${MOCK_DIR}/tmp.env" || true; echo "${k}=${v}" >>"${MOCK_DIR}/tmp.env"; mv "${MOCK_DIR}/tmp.env" "$(compose_state_file)"; }

_compose_backend_mock() {
  echo "compose_backend $*" >>"${MOCK_LOG}"
  if [[ "$1" == "ps" ]]; then
    local svc="${*: -1}"
    _state_get "id_${svc}"
    return 0
  fi
  if [[ "$1" == "rm" ]]; then
    local svc="${*: -1}"
    echo "rm_${svc}" >>"${MOCK_LOG}"
    _state_set "id_${svc}" ""
    _state_set "stale_${svc}" ""
    return 0
  fi
  if [[ "$1" == "up" ]]; then
    local svc="${*: -1}"
    local stale mode
    stale="$(_state_get "stale_${svc}")"
    mode="$(_state_get "up_mode_${svc}")"
    if [[ "$stale" == "1" && "$*" != *force-recreate* ]]; then
      echo "Error response from daemon: No such container: deadbeef" >&2
      return 1
    fi
    if [[ "$mode" == "fake_ok" ]]; then
      _state_set "id_${svc}" "cid-${svc}"
      _state_set "running_${svc}" "0"
      return 0
    fi
    _state_set "id_${svc}" "cid-${svc}"
    _state_set "running_${svc}" "1"
    return 0
  fi
  return 1
}

docker() {
  local cid=${2:-}
  if [[ "$1" == "inspect" && "$4" == "{{.State.Status}}" ]]; then
    # shellcheck disable=SC1090
    source "${MOCK_DIR}/compose_state.sh"
    local svc="${cid#cid-}"
    local run_flag
    run_flag="$(_state_get "running_${svc}")"
    if [[ "$run_flag" == "0" ]]; then
      echo exited
    else
      echo running
    fi
    return 0
  fi
  if [[ "$1" == "inspect" && "$4" == *diagnostics* ]]; then
    return 0
  fi
  if [[ "$1" == "wait" && "$cid" == cid-migrate ]]; then
    echo 0
    return 0
  fi
  return 1
}
export -f docker
MOCK

compose_backend() {
  # shellcheck disable=SC1090
  source "${MOCK_DIR}/compose_state.sh"
  _compose_backend_mock "$@"
}
compose_capture() {
  compose_backend "$@"
}

# shellcheck disable=SC1090
source "${MOCK_DIR}/compose_state.sh"
# shellcheck disable=SC1091
source "$DEPLOY/compose-backend-recovery.sh"

# Stale api recovery
_state_set stale_api 1
: >"$MOCK_LOG"
recreate_backend_service api || fail_test "stale api recovery"
grep -q 'rm_api' "$MOCK_LOG" && pass "stale container triggers bounded recovery"

# D5: up exit 0 but not running
_state_set stale_api 0
_state_set up_mode_api fake_ok
_state_set running_api 0
: >"$MOCK_LOG"
if recreate_backend_service api 2>/dev/null; then
  fail_test "should fail when container never runs"
else
  pass "compose up exit 0 + not running fails deployment"
fi
_state_set up_mode_api ""

# Unrelated error no rm
UNREL_LOG="${MOCK_DIR}/unrel.log"
: >"$UNREL_LOG"
compose_backend() { echo up >>"$UNREL_LOG"; echo Error: driver failed >&2; return 1; }
recreate_backend_service worker 2>/dev/null || true
grep -q rm "$UNREL_LOG" && fail_test "unrelated error triggered rm" || pass "unrelated error no destructive recovery"

compose_backend() { source "${MOCK_DIR}/compose_state.sh"; _compose_backend_mock "$@"; }

# Stale migrate
_state_set stale_migrate 1
: >"$MOCK_LOG"
if ! run_migrate_with_recovery; then
  fail_test "migrate stale recovery"
elif ! grep -q 'rm_migrate' "$MOCK_LOG"; then
  fail_test "migrate stale recovery missing rm"
else
  pass "stale migrate recovery"
fi

# Stale capture
_state_set stale_clob-capture 1
_state_set id_clob-capture ""
: >"$MOCK_LOG"
recreate_compose_service compose_capture clob-capture || fail_test "capture stale"
grep -q 'rm_clob-capture' "$MOCK_LOG" && pass "stale capture recovery"

# Sequential api/worker
: >"$MOCK_LOG"
_state_set stale_api 0
_state_set stale_worker 0
recreate_backend_service api
recreate_backend_service worker
api_line=$(grep -n 'compose_backend up.* api$' "$MOCK_LOG" | head -1 | cut -d: -f1)
worker_line=$(grep -n 'compose_backend up.* worker$' "$MOCK_LOG" | head -1 | cut -d: -f1)
[[ -n "$api_line" && -n "$worker_line" && "$api_line" -lt "$worker_line" ]] && pass "api before worker" || fail_test "sequential order"

# SHA reject
FAKE_BIN="${MOCK_DIR}/bin"
mkdir -p "$FAKE_BIN"
cat >"${FAKE_BIN}/git" <<'GIT'
#!/usr/bin/env bash
case "$1" in
  fetch) exit 0 ;;
  cat-file) [[ "$2" == "-e" ]] && exit 0 ;;
  checkout) exit 0 ;;
  rev-parse) echo "0000000000000000000000000000000000000000" ;;
esac
exit 1
GIT
chmod +x "${FAKE_BIN}/git"
if PATH="$FAKE_BIN:$PATH" POM_DEPLOY_ROOT="$MOCK_DIR" EXPECTED_GIT_SHA_FULL="1111111111111111111111111111111111111111" \
  bash "$DEPLOY/sync-production-deploy-root.sh" 2>/dev/null; then
  fail_test "wrong SHA must fail sync"
else
  pass "wrong commit SHA rejected"
fi

# D8 missing compose project
TMPENV="${MOCK_DIR}/env"
echo 'POM_BACKEND_IMAGE_CONFIG_DIGEST=sha256:0000000000000000000000000000000000000000000000000000000000000000' >"$TMPENV"
echo 'POM_GIT_SHA_FULL=1111111111111111111111111111111111111111' >>"$TMPENV"
export API_HEALTH_URL=http://127.0.0.1:1 ADMIN_HEALTH_URL=http://127.0.0.1:2 USER_HEALTH_URL=http://127.0.0.1:3
unset POM_COMPOSE_PROJECT COMPOSE_PROJECT_NAME || true
if bash "$DEPLOY/post-deploy-verify.sh" "$TMPENV" 2>/dev/null; then
  fail_test "post-deploy must fail without compose project"
else
  pass "missing COMPOSE_PROJECT blocks verify"
fi

# D9 missing admin URL
echo 'POM_COMPOSE_PROJECT=testproj' >>"$TMPENV"
export POM_COMPOSE_PROJECT=testproj
export ADMIN_HEALTH_URL=
if bash "$DEPLOY/post-deploy-verify.sh" "$TMPENV" 2>/dev/null; then
  fail_test "post-deploy must require ADMIN_HEALTH_URL"
else
  pass "missing admin HTTP config blocks verify"
fi

while read -r f; do
  bash -n "$f" || fail_test "bash -n $f"
done < <(find "$DEPLOY" -maxdepth 1 -name '*.sh' ! -name 'production-deploy-lock-lib.sh' -print)
pass "bash -n syntax checks"

if [[ "$failures" -gt 0 ]]; then
  echo "test-production-deploy-reliability: ${failures} failure(s)" >&2
  exit 1
fi
echo "test-production-deploy-reliability: all tests passed"