#!/usr/bin/env bash
# Historical replay SIGKILL recovery — pommarket_test only (port 5440).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
export POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-pommarket_dev_password}"
export POSTGRES_PORT="${POSTGRES_PORT:-5440}"
export APP_DB_PASSWORD="${APP_DB_PASSWORD:-app_dev_password}"
export WORKER_DB_PASSWORD="${WORKER_DB_PASSWORD:-worker_dev_password}"
export JWT_SECRET="${JWT_SECRET:-integration-test-jwt-secret-0123456789abcdef}"
export ENCRYPTION_MASTER_KEY="${ENCRYPTION_MASTER_KEY:-integration-test-master-key-32-chars-min}"
export ENCRYPTION_KEY_ID="${ENCRYPTION_KEY_ID:-k1}"
export CONFIRM_LIVE_TRADING=false
export ENVIRONMENT=test

docker compose up -d postgres
bash scripts/ensure-test-databases.sh

host_port="127.0.0.1:${POSTGRES_PORT}"
export MIGRATION_DATABASE_URL="postgres://pommarket:${POSTGRES_PASSWORD}@${host_port}/pommarket_test"
export APP_DATABASE_URL="postgres://pommarket_app:${APP_DB_PASSWORD}@${host_port}/pommarket_test"
export WORKER_DATABASE_URL="postgres://pommarket_worker:${WORKER_DB_PASSWORD}@${host_port}/pommarket_test"

cargo test --manifest-path backend/Cargo.toml \
  --test gdsm_historical_replay_sigkill \
  -- --ignored --nocapture --test-threads=1