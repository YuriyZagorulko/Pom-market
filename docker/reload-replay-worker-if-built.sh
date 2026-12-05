#!/bin/sh
set -eu

CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/src/target-replay-worker}"
BIN="$CARGO_TARGET_DIR/debug/pom-historical-replay-worker"
PIDFILE="${PIDFILE:-/tmp/pom-historical-replay-worker-dev.pid}"

if ! cargo build --bin pom-historical-replay-worker >&2; then
  echo "[reload-replay-worker] build failed; keeping the previous replay worker process" >&2
  exit 0
fi

if [ -f "$PIDFILE" ]; then
  old=$(cat "$PIDFILE")
  kill "$old" 2>/dev/null || true
  wait "$old" 2>/dev/null || true
fi

"$BIN" &
echo $! >"$PIDFILE"