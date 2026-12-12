#!/usr/bin/env bash
# Host-run Trading Lifecycle E2E (PAPER only) against the isolated pommarket_e2e database.
# No docker compose: pom-api, pom-worker (owned by the mock exchange) and the user app run on
# the host; every Polymarket host points at the deterministic mock in e2e/mock-exchange.
# CONFIRM_LIVE_TRADING stays false; RTDS points at a dead local address.
#
#   bash scripts/e2e-lifecycle-host.sh            # build, start, run the spec, tear down
#   KEEP_UP=1 bash scripts/e2e-lifecycle-host.sh  # leave the stack running afterwards
#
# Credentials: the JWT secret, encryption key, per-run admin and test-user passwords are
# generated here for this run only and live in this process environment only (never in a
# file, argv or log). Cleanup stops every process and suspends the per-run admin, also after
# a failure or Ctrl-C. Logs go to a private (0700) directory and are scanned for every
# generated secret and database password before the script reports success.
set -euo pipefail
umask 077
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

DB=pommarket_e2e
PG_PORT=${POSTGRES_PORT:-5440}
API_PORT=4324
USER_PORT=4326
MOCK_PORT=4390
TARGET=${CARGO_TARGET_DIR:-$HOME/.cache/pom-market-target}
if [[ -n "${E2E_LOG_DIR:-}" ]]; then
  LOGS=$E2E_LOG_DIR
  mkdir -p "$LOGS"
else
  LOGS=$(mktemp -d "${TMPDIR:-/tmp}/pom-e2e-lifecycle.XXXXXX")
fi
chmod 700 "$LOGS"
PNPM=(node "${PNPM_CJS:-$HOME/.cache/node/corepack/v1/pnpm/9.15.9/bin/pnpm.cjs}")
command -v pnpm >/dev/null 2>&1 && PNPM=(pnpm)

for port in $API_PORT $USER_PORT $MOCK_PORT; do
  if ss -ltn | grep -q ":${port}\b"; then
    echo "refusing: port ${port} already in use" >&2
    exit 1
  fi
done

# Database passwords come from .env at runtime only (never written anywhere).
set -a
# shellcheck disable=SC1090
source <(grep -E '^(POSTGRES_PASSWORD|APP_DB_PASSWORD|WORKER_DB_PASSWORD)=' .env)
set +a
unset BREVO_API_KEY BREEVO_API_KEY BREVO_API_BASE 2>/dev/null || true

export ENVIRONMENT=test EMAIL_MODE=mock E2E_MODE=1 CONFIRM_LIVE_TRADING=false
rand_hex() { od -An -N"$1" -tx1 /dev/urandom | tr -d ' \n'; }
JWT_SECRET=$(rand_hex 32)
ENCRYPTION_MASTER_KEY=$(rand_hex 32)
E2E_ADMIN_EMAIL="lifecycle-admin-$(rand_hex 6)@example.com"
E2E_ADMIN_PASSWORD=$(rand_hex 16)
E2E_LIFECYCLE_USER_PASSWORD=$(rand_hex 16)
export JWT_SECRET ENCRYPTION_MASTER_KEY ENCRYPTION_KEY_ID=k1
export E2E_ADMIN_EMAIL E2E_ADMIN_PASSWORD E2E_LIFECYCLE_USER_PASSWORD
# No bootstrap administrator: the spec uses the per-run admin created below.
unset BOOTSTRAP_ADMIN_EMAIL BOOTSTRAP_ADMIN_PASSWORD BOOTSTRAP_ADMIN_NAME
export TRUSTED_PROXIES=127.0.0.0/8
export MIGRATION_DATABASE_URL="postgres://pommarket:${POSTGRES_PASSWORD}@localhost:${PG_PORT}/${DB}"
export APP_DATABASE_URL="postgres://pommarket_app:${APP_DB_PASSWORD}@localhost:${PG_PORT}/${DB}"
export WORKER_DATABASE_URL="postgres://pommarket_worker:${WORKER_DB_PASSWORD}@localhost:${PG_PORT}/${DB}"
export DATABASE_URL="$MIGRATION_DATABASE_URL"
export POLYMARKET_CLOB_HOST="http://127.0.0.1:${MOCK_PORT}"
export POLYMARKET_DATA_API_HOST="http://127.0.0.1:${MOCK_PORT}"
export POLYMARKET_GAMMA_HOST="http://127.0.0.1:${MOCK_PORT}"
export POLYMARKET_RTDS_URL="ws://127.0.0.1:9/"
export API_BIND="127.0.0.1:${API_PORT}"
export ADMIN_ORIGIN="http://127.0.0.1:4325" USER_ORIGIN="http://127.0.0.1:${USER_PORT}"
export APP_BASE_URL="http://127.0.0.1:${USER_PORT}"
export CARGO_TARGET_DIR="$TARGET"

echo "building pom-api, pom-worker, e2e_lifecycle_seed"
(cd backend && cargo build -q --bin pom-api --bin pom-worker --example e2e_lifecycle_seed)

pids=()
admin_created=0
cleanup() {
  if [[ "${KEEP_UP:-0}" == "1" ]]; then
    echo "KEEP_UP=1: leaving pids ${pids[*]} running (logs in $LOGS); the per-run admin stays active until the next run's cleanup or manual suspension"
    return
  fi
  if [[ "$admin_created" == "1" ]]; then
    "$TARGET/debug/examples/e2e_lifecycle_seed" admin-disable "$E2E_ADMIN_EMAIL" >/dev/null 2>&1 \
      || echo "warning: could not suspend the per-run E2E admin" >&2
  fi
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  for _ in $(seq 1 25); do
    alive=0
    for pid in "${pids[@]}"; do kill -0 "$pid" 2>/dev/null && alive=1; done
    [[ $alive == 0 ]] && break
    sleep 1
  done
  for pid in "${pids[@]}"; do kill -9 "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

"$TARGET/debug/pom-api" >"$LOGS/api.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 90); do
  curl -fsS "http://127.0.0.1:${API_PORT}/health" >/dev/null 2>&1 && break
  sleep 1
done
db_name=$(curl -fsS "http://127.0.0.1:${API_PORT}/health" | sed -n 's/.*"database_name":"\([^"]*\)".*/\1/p')
if [[ "$db_name" != "$DB" ]]; then
  echo "refusing E2E: api health database_name=${db_name:-missing}, expected ${DB}" >&2
  exit 1
fi

"$TARGET/debug/examples/e2e_lifecycle_seed" admin-create "$E2E_ADMIN_EMAIL" >/dev/null
admin_created=1

MOCK_PORT=$MOCK_PORT MOCK_WORKER_CMD="$TARGET/debug/pom-worker" MOCK_WORKER_LOG="$LOGS/worker.log" \
  node e2e/mock-exchange/server.mjs >"$LOGS/mock.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 30); do
  curl -fsS "http://127.0.0.1:${MOCK_PORT}/__mock/state" >/dev/null 2>&1 && break
  sleep 0.5
done

(cd apps/user && API_INTERNAL_URL="http://127.0.0.1:${API_PORT}" NEXT_DIST_DIR=.next-audit \
  "${PNPM[@]}" exec next dev -H 127.0.0.1 -p "$USER_PORT") >"$LOGS/user.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 120); do
  curl -fsS -o /dev/null "http://127.0.0.1:${USER_PORT}/login" 2>/dev/null && break
  sleep 1
done

export E2E_API_BASE_URL="http://127.0.0.1:${API_PORT}"
export E2E_USER_BASE_URL="http://127.0.0.1:${USER_PORT}"
export E2E_MOCK_URL="http://127.0.0.1:${MOCK_PORT}"
export E2E_SEED_BIN="$TARGET/debug/examples/e2e_lifecycle_seed"
export E2E_DATABASE_NAME=$DB E2E_USE_ISOLATED_DB=1 E2E_LIFECYCLE=1
# No shared login user and no credential file from global-setup for this run.
export E2E_SKIP_USER_PROVISION=1

PW_OUT=$(mktemp -d "${TMPDIR:-/tmp}/pom-e2e-lifecycle-pw.XXXXXX")
set +e
# Traces record request bodies (login passwords), so they stay off for this run.
"${PNPM[@]}" --filter @pom/e2e exec playwright test --project trading-lifecycle --trace off \
  --output "$PW_OUT" "$@"
status=$?
set -e

# No generated secret or database password may appear in any log or Playwright output.
leaks=0
for value in "$JWT_SECRET" "$ENCRYPTION_MASTER_KEY" "$E2E_ADMIN_PASSWORD" "$E2E_LIFECYCLE_USER_PASSWORD" \
  "${POSTGRES_PASSWORD:-}" "${APP_DB_PASSWORD:-}" "${WORKER_DB_PASSWORD:-}"; do
  [[ ${#value} -ge 8 ]] || continue
  if grep -rqF -- "$value" "$LOGS" "$PW_OUT" 2>/dev/null; then
    leaks=$((leaks + 1))
  fi
done
rm -rf "$PW_OUT"
if [[ "$leaks" -ne 0 ]]; then
  echo "FAIL: $leaks secret value(s) found in E2E logs under $LOGS (values not printed)" >&2
  [[ "$status" -ne 0 ]] || status=1
else
  echo "secret scan: no generated credential or database password in the E2E logs"
fi
echo "logs: $LOGS"
exit $status
