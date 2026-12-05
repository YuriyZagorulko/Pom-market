#!/usr/bin/env bash
# Exit 0 if lock file can be acquired (no exclusive holder). Exit 1 if busy.
set -euo pipefail
LOCK_FILE="${1:?lock file path}"
touch "$LOCK_FILE"
exec 9>>"$LOCK_FILE"
if flock -n -x 9; then
  flock -u 9
  exit 0
fi
exit 1