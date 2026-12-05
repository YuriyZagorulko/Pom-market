#!/bin/sh
set -eu
cd /src
/docker/reload-replay-worker-if-built.sh
exec cargo watch -q -w src -w migrations -w Cargo.toml -w Cargo.lock -s /docker/reload-replay-worker-if-built.sh