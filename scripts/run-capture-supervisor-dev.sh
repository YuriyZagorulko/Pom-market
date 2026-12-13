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
# Loopback for host tools plus the docker bridge gateway, which the API container reaches as
# host.docker.internal. Not 0.0.0.0: that also exposes the supervisor on the LAN.
if [[ -z "${CAPTURE_SUPERVISOR_BIND:-}" ]]; then
  bridge_ip="$(ip -4 -o addr show docker0 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | head -n1)"
  CAPTURE_SUPERVISOR_BIND="127.0.0.1:9471${bridge_ip:+,${bridge_ip}:9471}"
fi
export CAPTURE_SUPERVISOR_BIND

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