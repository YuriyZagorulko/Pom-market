#!/usr/bin/env bash
# Verify pom-api/worker/clob-capture SHA256 inside image against expected release values.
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

# Release a9e4d8a canonical binary SHA256 (content identity). Override via VERIFY_BACKEND_BINARIES_FILE.
DEFAULT_EXPECT="${ROOT}/.deploy/expected-backend-binaries.json"
EXPECT_FILE="${VERIFY_BACKEND_BINARIES_FILE:-$DEFAULT_EXPECT}"

if [[ -f "$EXPECT_FILE" ]]; then
  EXPECTED_JSON="$(cat "$EXPECT_FILE")"
else
  EXPECTED_JSON='{
    "pom-api": "fda5847f6cc43d978bcb4eb3490a1e03616326ec1d0f77928c4ed7426f9b0a93",
    "pom-worker": "eb3eea5e4cddd6e82f991dc06aa8464d49d4f958644bd0b093cb532f4d311ee9",
    "pom-clob-capture": "dd229993f46863bf2ffa82e5c05a5840b4dffa3d424e644b2283bdb052002f24"
  }'
fi

python3 - "$MANIFEST_JSON" "$EXPECTED_JSON" <<'PY'
import json, sys
manifest = json.loads(sys.argv[1])
expected = json.loads(sys.argv[2])
exes = (manifest.get("executables") or {})
for name, want in expected.items():
    got = ((exes.get(name) or {}).get("sha256") or "").lower()
    want = want.lower()
    if got != want:
        sys.exit(f"verify-backend-binaries: {name} sha256 mismatch got={got} want={want}")
print("verify-backend-binaries: OK", json.dumps({k: expected[k] for k in sorted(expected)}))
PY