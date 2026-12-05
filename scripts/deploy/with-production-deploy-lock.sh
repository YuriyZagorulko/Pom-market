#!/usr/bin/env bash
# Acquire deployment flock on FD 9, then exec the deployment entrypoint (inherits FD 9).
# Usage: with-production-deploy-lock.sh /path/to/production-deploy-entry.sh [args...]
set -euo pipefail

if [[ $# -lt 1 ]]; then
  echo "with-production-deploy-lock: usage: $0 entry-script [args...]" >&2
  exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"

pom_deploy_lock_acquire
# exec replaces this process; flock on FD 9 is released when the entrypoint exits.
exec "$@"