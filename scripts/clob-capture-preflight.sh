#!/bin/sh
# Preconditions before starting pom-clob-capture. Read-only on host; does not format disks.
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)

echo "== capture preflight: HDD =="
"$root/scripts/clob-capture-hdd-check.sh"

api_url="${API_INTERNAL_URL:-http://127.0.0.1:4321}"
echo "== capture preflight: API health ($api_url) =="
if command -v curl >/dev/null 2>&1; then
  if ! curl -fsS "${api_url%/}/health" >/dev/null; then
    echo "api health check failed: $api_url/health" >&2
    echo "start the app stack (migrate + api) before capture, or set API_INTERNAL_URL" >&2
    exit 1
  fi
  echo "api health ok"
else
  echo "curl not found; skipping API health check" >&2
fi

if [ -n "${MIGRATION_DATABASE_URL:-}" ] && command -v psql >/dev/null 2>&1; then
  echo "== capture preflight: capture settings (DB) =="
  enabled=$(psql "$MIGRATION_DATABASE_URL" -At -c "SELECT enabled FROM clob_capture_settings WHERE id = 1" 2>/dev/null || true)
  if [ -z "$enabled" ]; then
    echo "could not read clob_capture_settings (set MIGRATION_DATABASE_URL or check DB)" >&2
    exit 1
  fi
  echo "clob_capture_settings.enabled=$enabled (enable recording in admin when ready)"
else
  echo "MIGRATION_DATABASE_URL unset or psql missing; skipping DB settings check" >&2
fi

if ! docker network inspect pom-market_internal >/dev/null 2>&1; then
  echo "docker network pom-market_internal is missing; start app stack first" >&2
  exit 1
fi
echo "docker network pom-market_internal ok"
echo "capture preflight passed"