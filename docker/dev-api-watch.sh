#!/bin/sh
set -eu
cd /src
/docker/reload-api-if-built.sh
exec cargo watch -q -w src -w migrations -w migrations-capture-v2 -w build.rs -w Cargo.toml -w Cargo.lock -s /docker/reload-api-if-built.sh
