#!/usr/bin/env bash
# Run pom-capture-supervisor on the host for local docker-compose dev (not production HDD).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT/backend"

if [[ ! -f "$ROOT/.env" ]]; then
  echo "missing $ROOT/.env" >&2
  exit 1
fi

set -a
# shellcheck disable=SC1091
source "$ROOT/.env"
set +a

if [[ -z "${CAPTURE_SUPERVISOR_TOKEN:-}" ]]; then
  echo "Set CAPTURE_SUPERVISOR_TOKEN in .env (same value as API uses)." >&2
  exit 1
fi

export CAPTURE_DEV_MODE=1
export CAPTURE_REPO_ROOT="$ROOT"
export CAPTURE_COMPOSE_FILE=docker-compose.capture.dev.yml
export CAPTURE_HDD_CHECK_SCRIPT="$ROOT/scripts/clob-capture-hdd-check-dev.sh"
export CAPTURE_SUPERVISOR_BIND="${CAPTURE_SUPERVISOR_BIND:-0.0.0.0:9471}"

# Supervisor runs on the host; replace Docker service hostname with localhost.
port="${POSTGRES_PORT:-5440}"
if [[ -n "${WORKER_DATABASE_URL:-}" ]]; then
  export SUPERVISOR_DATABASE_URL="${WORKER_DATABASE_URL/@postgres:5432/@127.0.0.1:${port}}"
else
  echo "WORKER_DATABASE_URL is required in .env" >&2
  exit 1
fi

chmod +x "$ROOT/scripts/clob-capture-hdd-check-dev.sh"

echo "Supervisor bind: $CAPTURE_SUPERVISOR_BIND"
echo "Compose: $CAPTURE_COMPOSE_FILE"
echo "Postgres: ${SUPERVISOR_DATABASE_URL%%@*}@127.0.0.1:${port}/… (masked)"

exec cargo run --bin pom-capture-supervisor