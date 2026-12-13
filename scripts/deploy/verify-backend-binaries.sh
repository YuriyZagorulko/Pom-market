#!/usr/bin/env bash
# Verify pom-api/worker/clob-capture SHA256 inside image (manifest + live binaries).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "verify-backend-binaries: $*" >&2
  exit 1
}

IMAGE="${POM_BACKEND_IMAGE:-}"
if [[ -z "$IMAGE" && -f "${ROOT}/.deploy/backend-image.env" ]]; then
  # shellcheck disable=SC1090
  source "${ROOT}/.deploy/backend-image.env"
  IMAGE="${POM_BACKEND_IMAGE:-}"
fi
[[ -n "$IMAGE" ]] || fail "set POM_BACKEND_IMAGE or source .deploy/backend-image.env"

command -v docker >/dev/null || fail "docker not found"
docker image inspect "$IMAGE" >/dev/null 2>&1 || fail "image not found: $IMAGE"

MANIFEST_JSON="$(docker run --rm --entrypoint cat "$IMAGE" /usr/local/share/pom-market/backend-manifest.json)"
[[ -n "$MANIFEST_JSON" ]] || fail "backend-manifest.json empty"

# Live binary hashes must match in-image manifest (always).
ACTUAL_JSON="$(docker run --rm --entrypoint sh "$IMAGE" -ec '
  for b in pom-api pom-worker pom-historical-replay-worker pom-clob-capture pom-capture-supervisor; do
  sha=$(sha256sum "/usr/local/bin/$b" | awk "{print \$1}")
  printf "\"%s\":\"%s\",\n" "$b" "$sha"
  done
' | python3 -c 'import sys,json; s=sys.stdin.read().rstrip().rstrip(","); print(json.dumps(json.loads("{"+s+"}")))')"

python3 - "$MANIFEST_JSON" "$ACTUAL_JSON" <<'PY'
import json, sys
manifest = json.loads(sys.argv[1])
actual = json.loads(sys.argv[2])
exes = manifest.get("executables") or {}
for name, got in sorted(actual.items()):
    want = ((exes.get(name) or {}).get("sha256") or "").lower()
    got = got.lower()
    if not want:
        sys.exit(f"verify-backend-binaries: manifest missing {name}")
    if got != want:
        sys.exit(f"verify-backend-binaries: {name} manifest sha256 mismatch manifest={want} actual={got}")
PY

# Optional release gate: compare manifest to pinned expectations file.
EXPECT_FILE="${VERIFY_BACKEND_BINARIES_FILE:-}"
if [[ -n "$EXPECT_FILE" && -f "$EXPECT_FILE" ]]; then
  EXPECTED_JSON="$(cat "$EXPECT_FILE")"
  python3 - "$MANIFEST_JSON" "$EXPECTED_JSON" <<'PY'
import json, sys
manifest = json.loads(sys.argv[1])
expected = json.loads(sys.argv[2])
exes = manifest.get("executables") or {}
for name, want in expected.items():
    got = ((exes.get(name) or {}).get("sha256") or "").lower()
    want = str(want).lower()
    if got != want:
        sys.exit(f"verify-backend-binaries: {name} sha256 mismatch got={got} want={want} (pinned expect file)")
PY
fi

python3 - "$MANIFEST_JSON" <<'PY'
import json, sys
manifest = json.loads(sys.argv[1])
exes = manifest.get("executables") or {}
out = {k: (exes.get(k) or {}).get("sha256") for k in sorted(exes)}
print("verify-backend-binaries: OK", json.dumps(out))
PY