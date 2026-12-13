#!/usr/bin/env sh
# Verify pom-market backend release binaries and write SHA256 manifest (build + post-deploy inspect).
set -eu

GIT_SHA="${1:-unknown}"
GIT_SHA_FULL="${2:-unknown}"
BUILD_TIME="${3:-unknown}"
REQUIRE_GIT_SHA="${4:-0}"
MANIFEST="${5:-/usr/local/share/pom-market/backend-manifest.json}"
MODE="${6:-write}"

if [ "$REQUIRE_GIT_SHA" = "1" ]; then
  if [ -z "$GIT_SHA" ] || [ "$GIT_SHA" = "unknown" ] || [ -z "$GIT_SHA_FULL" ] || [ "$GIT_SHA_FULL" = "unknown" ]; then
    echo "backend-image-verify: REQUIRE_GIT_SHA=1 but GIT_SHA is missing" >&2
    exit 1
  fi
  if [ "${#GIT_SHA_FULL}" -ne 40 ]; then
    echo "backend-image-verify: GIT_SHA_FULL must be 40 hex chars" >&2
    exit 1
  fi
fi

bins="pom-api pom-worker pom-historical-replay-worker pom-clob-capture pom-capture-supervisor"
for b in $bins; do
  if [ ! -x "/usr/local/bin/$b" ]; then
    echo "backend-image-verify: missing executable /usr/local/bin/$b" >&2
    exit 1
  fi
done

if [ "$MODE" = "verify" ]; then
  if [ ! -f "$MANIFEST" ]; then
    echo "backend-image-verify: manifest missing: $MANIFEST" >&2
    exit 1
  fi
  for b in $bins; do
    sha=$(sha256sum "/usr/local/bin/$b" | awk '{print $1}')
    if ! grep -q "\"$b\"" "$MANIFEST" || ! grep -q "\"sha256\":\"$sha\"" "$MANIFEST"; then
      echo "backend-image-verify: $b sha256 mismatch vs $MANIFEST" >&2
      exit 1
    fi
  done
  if [ -n "$GIT_SHA_FULL" ] && [ "$GIT_SHA_FULL" != "unknown" ]; then
    if ! grep -q "\"git_sha_full\":\"$GIT_SHA_FULL\"" "$MANIFEST"; then
      echo "backend-image-verify: manifest git_sha_full mismatch" >&2
      exit 1
    fi
  fi
  echo "backend-image-verify: verify OK ($MANIFEST)"
  exit 0
fi

mkdir -p "$(dirname "$MANIFEST")"

# Manifest JSON (executables only — no trading/schema/parquet changes).
{
  printf '{'
  printf '"git_sha":"%s",' "$GIT_SHA"
  printf '"git_sha_full":"%s",' "$GIT_SHA_FULL"
  printf '"built_at":"%s",' "$BUILD_TIME"
  printf '"executables":{'
  first=1
  for b in $bins; do
    sha=$(sha256sum "/usr/local/bin/$b" | awk '{print $1}')
    if [ "$first" = 1 ]; then first=0; else printf ','; fi
    printf '"%s":{"path":"/usr/local/bin/%s","sha256":"%s"}' "$b" "$b" "$sha"
  done
  printf '}}'
} >"$MANIFEST"

echo "backend-image-verify: OK ($MANIFEST)"