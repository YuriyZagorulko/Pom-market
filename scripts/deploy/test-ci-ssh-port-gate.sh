#!/usr/bin/env bash
# Guard: production SSH must not silently fall back to filtered WAN port 22.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$ROOT/scripts/deploy/ci-ssh-production-deploy.sh"
! grep -qE 'PRODUCTION_SSH_PORT:-22}' "$SCRIPT"
grep -q 'ssh_opts=.*-p "$SSH_PORT"' "$SCRIPT"
grep -q 'scp_opts=.*-P "$SSH_PORT"' "$SCRIPT"
! grep -qE 'scp "\$\{ssh_opts' "$SCRIPT"
grep -q 'PRODUCTION_SSH_PORT:-22602' "$SCRIPT"
echo "test-ci-ssh-port-gate: OK"
