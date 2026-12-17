#!/usr/bin/env bash
# Trading safety DB tests on disposable PostgreSQL only.
#
# Covers the release's capital-protection layer against a real database:
#   worker lease acquire / renew / expiry / takeover fencing  worker_lease_fencing, worker_lease_race
#   startup reconciliation, kill switch, reduce-only, residuals trading_lifecycle_db, trading_lifecycle_api,
#   GDSM creation defaults and settings validation (gdsm_creation_defaults_api)
#   GDSM selection decision retention (gdsm_selection_retention_db)
#   per-account control                                    account_trading_control
#   HARD CLOSE (idempotency, retry, GDSM inventory)        hard_close_safety, trading_lifecycle_db
#   cash identity and per-account / per-market isolation   gdsm_cash_isolation_db
#   fills, duplicate fills, restart persistence            gdsm_fill_e2e_db, gdsm_selection_lifecycle_db
#   Balanced Adaptive config persistence, reservations    gdsm_balanced_adaptive_db
#   release migrations never create the unused 0071 schema capture_v2_release_db
#
# Databases (all disposable, all on 127.0.0.1):
#   5440 pommarket_test   the CI runner's compose postgres (scripts/ensure-test-databases.sh)
#   5541 pommarket_disp   a throwaway postgres:16-alpine container (anonymous volume)
#   5542 pommarket_rc_*   a throwaway postgres:16-alpine container named pom-rc-pg
#
# Modes:
#   CI=true GITHUB_ACTIONS=true  on a GitHub runner: starts the databases itself and removes
#                                the two throwaway containers afterwards (the runner, with its
#                                compose postgres, is discarded after the job).
#   POM_DISPOSABLE_TEST_DB=1   the caller already provides disposable databases on those
#                              ports in an isolated network namespace; nothing is started.
# Anything else is refused: on a developer machine 127.0.0.1:5440 can be a live database.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

mode=""
if [[ "${CI:-}" == "true" && "${GITHUB_ACTIONS:-}" == "true" ]]; then
  mode="ci"
elif [[ "${POM_DISPOSABLE_TEST_DB:-}" == "1" ]]; then
  mode="provided"
else
  echo "refusing: run on a GitHub runner (CI=true, GITHUB_ACTIONS=true) or set POM_DISPOSABLE_TEST_DB=1 inside an isolated" >&2
  echo "network namespace whose 127.0.0.1:5440/5541/5542 are disposable databases" >&2
  exit 1
fi

export POSTGRES_PASSWORD="${POSTGRES_PASSWORD:?POSTGRES_PASSWORD (disposable test value) is required}"
export POSTGRES_PORT="${POSTGRES_PORT:-5440}"
export APP_DB_PASSWORD="${APP_DB_PASSWORD:?APP_DB_PASSWORD (disposable test value) is required}"
export WORKER_DB_PASSWORD="${WORKER_DB_PASSWORD:?WORKER_DB_PASSWORD (disposable test value) is required}"
export DISPOSABLE_PG_PASSWORD="${DISPOSABLE_PG_PASSWORD:-$POSTGRES_PASSWORD}"
export DISPOSABLE_APP_PASSWORD="${DISPOSABLE_APP_PASSWORD:-$APP_DB_PASSWORD}"
export DISPOSABLE_WORKER_PASSWORD="${DISPOSABLE_WORKER_PASSWORD:-$WORKER_DB_PASSWORD}"
export JWT_SECRET="${JWT_SECRET:-integration-test-jwt-secret-0123456789abcdef}"
export ENCRYPTION_MASTER_KEY="${ENCRYPTION_MASTER_KEY:-integration-test-master-key-32-chars-min}"
export ENCRYPTION_KEY_ID="${ENCRYPTION_KEY_ID:-k1}"
export BOOTSTRAP_ADMIN_EMAIL=admin@example.com
export BOOTSTRAP_ADMIN_PASSWORD=admin-password-1
export BOOTSTRAP_ADMIN_NAME=Admin
export EMAIL_MODE=mock
export E2E_MODE=0
export TRUSTED_PROXIES="${TRUSTED_PROXIES:-127.0.0.0/8}"
unset BREVO_API_KEY BREEVO_API_KEY BREVO_API_BASE 2>/dev/null || true
export CONFIRM_LIVE_TRADING=false
export ENVIRONMENT=test

if [[ "$POSTGRES_PORT" != "5440" ]]; then
  echo "refusing: the integration harness only accepts POSTGRES_PORT=5440" >&2
  exit 1
fi

# capture_v2_release_db stops and restarts the 5542 container by this name to prove the
# Capture V2 token watch survives a database outage.
disposable_containers=(pom-safety-pg-5541 pom-rc-pg)

cleanup() {
  if [[ "$mode" == "ci" ]]; then
    # Only the two throwaway containers this script started. The compose postgres is
    # never removed here: on a developer machine it could be a live database.
    docker rm -fv "${disposable_containers[@]}" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

start_disposable() {
  local name=$1 port=$2 db=$3
  docker rm -fv "$name" >/dev/null 2>&1 || true
  docker run -d --name "$name" \
    -e POSTGRES_USER=pommarket \
    -e POSTGRES_PASSWORD="$DISPOSABLE_PG_PASSWORD" \
    -e POSTGRES_DB="$db" \
    -p "127.0.0.1:${port}:5432" \
    postgres:16-alpine >/dev/null
  for _ in $(seq 1 60); do
    # TCP, not the socket: the image answers on the socket during its init-time restart.
    if docker exec "$name" pg_isready -h 127.0.0.1 -U pommarket -d "$db" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "disposable postgres $name did not become ready" >&2
  return 1
}

if [[ "$mode" == "ci" ]]; then
  bash scripts/ensure-test-databases.sh
  start_disposable pom-safety-pg-5541 5541 pommarket_disp
  start_disposable pom-rc-pg 5542 postgres
fi

export MIGRATION_DATABASE_URL="postgres://pommarket:${POSTGRES_PASSWORD}@127.0.0.1:${POSTGRES_PORT}/pommarket_test"
export APP_DATABASE_URL="postgres://pommarket_app:${APP_DB_PASSWORD}@127.0.0.1:${POSTGRES_PORT}/pommarket_test"
export WORKER_DATABASE_URL="postgres://pommarket_worker:${WORKER_DB_PASSWORD}@127.0.0.1:${POSTGRES_PORT}/pommarket_test"

tests=(
  worker_lease_fencing
  worker_lease_race
  trading_lifecycle_db
  trading_lifecycle_api
  gdsm_creation_defaults_api
  gdsm_selection_retention_db
  account_trading_control
  hard_close_safety
  gdsm_cash_isolation_db
  gdsm_fill_e2e_db
  gdsm_balanced_adaptive_db
  capture_v2_release_db
)
args=()
for t in "${tests[@]}"; do
  args+=(--test "$t")
done

# --include-ignored: several of these are #[ignore] so a plain local `cargo test`
# never reaches a database. Here the databases are disposable.
cargo test --locked --manifest-path backend/Cargo.toml "${args[@]}" \
  -- --include-ignored --test-threads=1
