#!/usr/bin/env bash
# Build verified capture supervisor + clob-capture release binaries into deploy/capture-postgres-dns/.
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
pkg="$root/deploy/capture-postgres-dns"
backend="$root/backend"

die() { echo "build-capture-postgres-dns: $*" >&2; exit 1; }

command -v rustc >/dev/null || die "rustc not found"
command -v cargo >/dev/null || die "cargo not found"
command -v sha256sum >/dev/null || die "sha256sum not found"

rustc --version | grep -q 'rustc 1\.' || die "unexpected rustc version"

cd "$backend"
cargo build --release --locked --bin pom-capture-supervisor --bin pom-clob-capture

mkdir -p "$pkg/bin"
install -m 0755 "$backend/target/release/pom-capture-supervisor" "$pkg/bin/"
install -m 0755 "$backend/target/release/pom-clob-capture" "$pkg/bin/"

(
  cd "$pkg"
  sha256sum bin/pom-capture-supervisor bin/pom-clob-capture
) > "$pkg/SHA256SUMS"

git_sha=$(git -C "$root" rev-parse HEAD)
git_short=$(git -C "$root" rev-parse --short HEAD)
build_date=$(date -u +%Y-%m-%dT%H:%M:%SZ)
rust_version=$(rustc --version | sed 's/^rustc //')

supervisor_sha=$(sha256sum "$pkg/bin/pom-capture-supervisor" | awk '{print $1}')
capture_sha=$(sha256sum "$pkg/bin/pom-clob-capture" | awk '{print $1}')

cat > "$pkg/MANIFEST.json" <<EOF
{
  "package": "capture-postgres-dns",
  "git_sha": "$git_sha",
  "git_short": "$git_short",
  "build_date_utc": "$build_date",
  "rust_version": "$rust_version",
  "platform": "linux x86_64",
  "binaries": [
    {
      "name": "pom-capture-supervisor",
      "bytes": $(stat -c%s "$pkg/bin/pom-capture-supervisor"),
      "sha256": "$supervisor_sha"
    },
    {
      "name": "pom-clob-capture",
      "bytes": $(stat -c%s "$pkg/bin/pom-clob-capture"),
      "sha256": "$capture_sha"
    }
  ],
  "new_env": [
    "CLOB_CAPTURE_DB_RETRY_MAX_SECS",
    "CLOB_CAPTURE_DB_ACQUIRE_TIMEOUT_SECS",
    "CLOB_CAPTURE_DB_MAX_CONNECTIONS"
  ],
  "config_doc": "docs/deployment/CAPTURE_POSTGRES_CONNECTIVITY.md",
  "features": [
    "ResilientDbPool with DNS-safe pool replacement",
    "Supervisor DB watchdog + /status database.reconnects",
    "Capture worker tx retry via with_worker_pool",
    "Startup warning on raw IPv4 in database URL"
  ]
}
EOF

cd "$pkg" && sha256sum -c SHA256SUMS

echo "OK package at $pkg (git $git_short)"
echo "Supervisor: $supervisor_sha"
echo "Capture:    $capture_sha"