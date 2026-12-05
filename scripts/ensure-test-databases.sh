#!/usr/bin/env bash
# Create pommarket_test (integration) and pommarket_e2e (Playwright) if missing.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
export POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-pommarket_dev_password}"
export POSTGRES_PORT="${POSTGRES_PORT:-5440}"

# shellcheck source=scripts/lib/postgres-test-readiness.sh
source "${root}/scripts/lib/postgres-test-readiness.sh"

postgres_readiness_service_start

create_db() {
  local name=$1
  local exists
  exists="$(postgres_readiness_exec_psql -U pommarket -d postgres -tc \
    "SELECT 1 FROM pg_database WHERE datname = '${name}'")"
  if ! grep -q 1 <<<"$exists"; then
    postgres_readiness_exec_psql -U pommarket -d postgres -c \
      "CREATE DATABASE ${name} OWNER pommarket" >/dev/null
  fi
  postgres_readiness_exec_psql -U pommarket -d postgres -c \
    "GRANT ALL PRIVILEGES ON DATABASE ${name} TO pommarket" >/dev/null
}

create_db pommarket_test
create_db pommarket_e2e