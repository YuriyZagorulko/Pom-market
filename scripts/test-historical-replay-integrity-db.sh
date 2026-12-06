#!/usr/bin/env bash
# Historical replay / archive integrity DB tests — pommarket_test only (port 5440).
#
# Covers: the integrity check lifecycle (lease, reuse, corruption, cancel), the replay
# integrity gate (corrupt/unreadable blocks, unchecked archive still replays) and the
# catalog-first replay path.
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

bash scripts/ensure-test-databases.sh

db_name=$(echo "postgres://x@localhost:${POSTGRES_PORT}/pommarket_test" | sed 's|.*/||')
if [[ "${db_name}" != "pommarket_test" ]]; then
  echo "refusing: database must be pommarket_test, got ${db_name}" >&2
  exit 1
fi

export MIGRATION_DATABASE_URL="postgres://pommarket:${POSTGRES_PASSWORD}@localhost:${POSTGRES_PORT}/pommarket_test"
export APP_DATABASE_URL="postgres://pommarket_app:${APP_DB_PASSWORD}@localhost:${POSTGRES_PORT}/pommarket_test"
export WORKER_DATABASE_URL="postgres://pommarket_worker:${WORKER_DB_PASSWORD}@localhost:${POSTGRES_PORT}/pommarket_test"

cargo test --manifest-path backend/Cargo.toml \
  --test historical_integrity_check \
  --test historical_replay_integrity_gate \
  --test gdsm_replay_catalog_first \
  -- --ignored --test-threads=1 --nocapture

cargo test --manifest-path backend/Cargo.toml \
  --test gdsm_replay_lifecycle_compare \
  -- --test-threads=1 --nocapture
