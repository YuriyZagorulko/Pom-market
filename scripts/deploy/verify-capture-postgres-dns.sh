#!/usr/bin/env bash
# Verify deploy/capture-postgres-dns package (checksums, secrets, optional tests).
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
pkg="$root/deploy/capture-postgres-dns"

die() { echo "verify-capture-postgres-dns: $*" >&2; exit 1; }

[[ -d "$pkg/bin" ]] || die "missing $pkg/bin — run scripts/deploy/build-capture-postgres-dns.sh"

(cd "$pkg" && sha256sum -c SHA256SUMS) || die "SHA256SUMS mismatch"

python3 - <<'PY' "$pkg/MANIFEST.json" "$pkg/SHA256SUMS"
import json, re, sys
manifest_path, sums_path = sys.argv[1], sys.argv[2]
with open(manifest_path) as f:
    m = json.load(f)
sums = {}
for line in open(sums_path):
    h, name = line.strip().split(None, 1)
    sums[name] = h
for b in m["binaries"]:
    name = b["name"]
    alt = f"bin/{name}"
    got = sums.get(name) or sums.get(alt)
    if got != b["sha256"]:
        sys.exit(f"MANIFEST {name} != SHA256SUMS")
print("MANIFEST.json matches SHA256SUMS")
PY

if grep -rE '(postgres://[^:]+:[^@/]{8,}@|BEGIN (RSA |OPENSSH )?PRIVATE)' "$pkg/bin" "$pkg"/*.json 2>/dev/null; then
  die "possible credentials in package files"
fi

file "$pkg/bin/"* | grep -q 'x86-64' || die "unexpected binary architecture"

echo "Package verification OK: $pkg"
if [[ "${RUN_CAPTURE_TESTS:-0}" == "1" ]]; then
  cd "$root/backend"
  for t in capture_postgres_resilience capture_supervisor_resilience capture_self_healing_integration capture_fault_tolerance capture_supervisor_unit; do
    cargo test --locked --test "$t"
  done
  cargo test --locked db_resilience::
fi