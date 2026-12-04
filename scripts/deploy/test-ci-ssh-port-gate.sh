#!/usr/bin/env bash
# Guard: production SSH must not silently fall back to port 22.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$ROOT/scripts/deploy/ci-ssh-production-deploy.sh"
grep -q 'SSH_PORT="${PRODUCTION_SSH_PORT:-}"' "$SCRIPT"
! grep -qE 'PRODUCTION_SSH_PORT:-22' "$SCRIPT"
grep -q 'ssh_opts=.*-p "$SSH_PORT"' "$SCRIPT"
echo "test-ci-ssh-port-gate: OK"
