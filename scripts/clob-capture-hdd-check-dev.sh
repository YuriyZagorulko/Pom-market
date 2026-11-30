#!/bin/sh
# Local development only: skip production HDD UUID/marker checks.
# Used only when CAPTURE_DEV_MODE=1 is set in the capture supervisor environment.
set -eu

if [ "${CAPTURE_DEV_MODE:-}" != "1" ]; then
  echo "clob-capture-hdd-check-dev: set CAPTURE_DEV_MODE=1 in the supervisor environment" >&2
  exit 1
fi

exit 0