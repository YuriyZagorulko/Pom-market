#!/usr/bin/env bash
# Integration check: fresh postgres volume + full gdsm_selection_lifecycle_db (requires Docker).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if ! command -v docker >/dev/null; then
  echo "test-gdsm-selection-db-integration: SKIP (docker not available)" >&2
  exit 0
fi

if ! docker info >/dev/null 2>&1; then
  echo "test-gdsm-selection-db-integration: SKIP (docker daemon not reachable)" >&2
  exit 0
fi

echo "test-gdsm-selection-db-integration: removing postgres volume for clean boot"
docker compose down -v postgres 2>/dev/null || true

run_once() {
  local label=$1
  echo "test-gdsm-selection-db-integration: run ${label}"
  # Allow override when backend/target is not writable (local dev permissions).
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-}" bash scripts/test-gdsm-selection-db.sh
}

run_once "1/2"
run_once "2/2"

echo "test-gdsm-selection-db-integration: OK"