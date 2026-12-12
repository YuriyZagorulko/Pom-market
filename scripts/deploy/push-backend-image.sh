#!/usr/bin/env bash
# Publish local pom-market-backend:<git-sha> to a registry (tag push only).
# Verifies registry content via pulled image config digest (not manifest == config compare).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "push-backend-image: $*" >&2
  exit 1
}

ENV_FILE="${ROOT}/.deploy/backend-image.env"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE — run build-backend-image.sh first"

# shellcheck disable=SC1090
source "$ENV_FILE"

REGISTRY_IMAGE="${REGISTRY_IMAGE:-}"
[[ -n "$REGISTRY_IMAGE" ]] || fail "set REGISTRY_IMAGE (e.g. ghcr.io/org/pom-market-backend)"

LOCAL_REF="${POM_BACKEND_IMAGE:-}"
LOCAL_CONFIG="${POM_BACKEND_IMAGE_CONFIG_DIGEST:-${POM_BACKEND_IMAGE_DIGEST:-}}"
IMAGE_TAG="${POM_GIT_SHA:-}"
[[ -n "$LOCAL_REF" && -n "$LOCAL_CONFIG" && -n "$IMAGE_TAG" ]] \
  || fail "backend-image.env missing POM_BACKEND_IMAGE / config digest / POM_GIT_SHA"

command -v docker >/dev/null || fail "docker not found"
docker image inspect "$LOCAL_REF" >/dev/null 2>&1 || fail "local image not found: $LOCAL_REF"

RESOLVE_CONFIG="${ROOT}/scripts/deploy/resolve-image-config-digest.sh"
if [[ -x "$RESOLVE_CONFIG" ]] && BUILT_CONFIG="$("$RESOLVE_CONFIG" "$LOCAL_REF" 2>/dev/null)"; then
  :
else
  BUILT_CONFIG="$(docker image inspect "$LOCAL_REF" --format '{{.Id}}')"
fi
if [[ "$BUILT_CONFIG" != "$LOCAL_CONFIG" ]]; then
  echo "push-backend-image: env config ${LOCAL_CONFIG} != resolved ${BUILT_CONFIG}; using resolved" >&2
  LOCAL_CONFIG="$BUILT_CONFIG"
fi

REMOTE_REF="${REGISTRY_IMAGE}:${IMAGE_TAG}"
PULL_PLATFORM="${PULL_PLATFORM:-linux/amd64}"

# Config digest of an existing registry tag for PULL_PLATFORM. Prints nothing when the tag
# does not exist; exits non-zero when the registry cannot be read (fail closed, never assume
# "absent" on an auth or network error).
remote_tag_config_digest() {
  local ref="$1" raw err rc
  err="$(mktemp)"
  set +e
  raw="$(docker buildx imagetools inspect "$ref" --raw 2>"$err")"
  rc=$?
  set -e
  if (( rc != 0 )); then
    if grep -qiE 'not found|manifest unknown|MANIFEST_UNKNOWN|name unknown|NAME_UNKNOWN' "$err"; then
      rm -f "$err"
      return 0
    fi
    sed 's/^/push-backend-image: registry: /' "$err" >&2
    rm -f "$err"
    return 1
  fi
  rm -f "$err"
  local child
  child="$(printf '%s' "$raw" | PULL_PLATFORM="$PULL_PLATFORM" python3 -c '
import json, os, sys
m = json.load(sys.stdin)
media = (m.get("mediaType") or "").lower()
if "index" in media or "manifest.list" in media or m.get("manifests"):
    os_name, _, arch = os.environ["PULL_PLATFORM"].partition("/")
    for ent in m.get("manifests") or []:
        p = ent.get("platform") or {}
        if p.get("os") == os_name and p.get("architecture") == arch:
            print("child " + ent["digest"])
            break
    else:
        sys.exit("existing tag has no " + os.environ["PULL_PLATFORM"] + " manifest")
else:
    cfg = (m.get("config") or {}).get("digest", "")
    if not cfg.startswith("sha256:"):
        sys.exit("existing tag manifest has no config digest")
    print("config " + cfg)
')" || return 1
  case "$child" in
    config\ *) printf '%s\n' "${child#config }" ;;
    child\ *)
      docker buildx imagetools inspect "${ref%:*}@${child#child }" --raw | python3 -c '
import json, sys
cfg = (json.load(sys.stdin).get("config") or {}).get("digest", "")
if not cfg.startswith("sha256:"):
    sys.exit("existing platform manifest has no config digest")
print(cfg)
' ;;
    *) return 1 ;;
  esac
}

# Tag immutability: <registry>:<sha_short> names exactly one image config. Re-publishing the
# same content is idempotent; publishing different content under an existing tag is refused
# (a rebuild of the same commit is not byte-identical — republish the original artifact with
# workflow_dispatch publish_only + prior_run_id instead).
command -v docker >/dev/null && docker buildx version >/dev/null 2>&1 \
  || fail "docker buildx is required to check tag immutability"
EXISTING_CONFIG="$(remote_tag_config_digest "$REMOTE_REF")" \
  || fail "cannot read ${REMOTE_REF} from the registry; refusing to publish without the immutability check"
if [[ -n "$EXISTING_CONFIG" && "$EXISTING_CONFIG" != "$BUILT_CONFIG" && "$EXISTING_CONFIG" != "$LOCAL_CONFIG" ]]; then
  fail "tag ${REMOTE_REF} already exists with config ${EXISTING_CONFIG} != this build ${BUILT_CONFIG}; tags are immutable"
fi

echo "push-backend-image: tag ${LOCAL_REF} -> ${REMOTE_REF}"
docker tag "$LOCAL_REF" "$REMOTE_REF"

if [[ -n "$EXISTING_CONFIG" ]]; then
  echo "push-backend-image: ${REMOTE_REF} already holds config ${EXISTING_CONFIG}; skipping push (idempotent)"
else
  echo "push-backend-image: push ${REMOTE_REF}"
  docker push "$REMOTE_REF"
fi

# Registry manifest digest for `docker pull repo@sha256:…` (platform manifest when index exists).
REGISTRY_MANIFEST_DIGEST=""
if docker buildx version >/dev/null 2>&1; then
  REGISTRY_MANIFEST_DIGEST=$(
    docker buildx imagetools inspect "$REMOTE_REF" --format '{{json .}}' 2>/dev/null \
      | python3 -c "
import json, os, sys
doc = json.load(sys.stdin)
plat = os.environ.get('PULL_PLATFORM', 'linux/amd64')
os_name, _, arch = plat.partition('/')
m = doc.get('manifest') or {}
digest = m.get('digest')
media = (m.get('mediaType') or '').lower()
# Multi-arch index / manifest list
if 'index' in media or 'manifest.list' in media:
    for ent in (m.get('manifests') or []):
        p = ent.get('platform') or {}
        if p.get('os') == os_name and p.get('architecture') == arch:
            print(ent.get('digest', ''))
            break
    else:
        sys.exit(1)
elif digest:
    print(digest)
else:
    sys.exit(1)
" PULL_PLATFORM="$PULL_PLATFORM" 2>/dev/null || true
  )
fi
if [[ -z "$REGISTRY_MANIFEST_DIGEST" ]]; then
  fail "could not resolve registry manifest digest for ${PULL_PLATFORM} (need buildx imagetools)"
fi
[[ "$REGISTRY_MANIFEST_DIGEST" == sha256:* ]] || REGISTRY_MANIFEST_DIGEST="sha256:${REGISTRY_MANIFEST_DIGEST}"

echo "push-backend-image: registry manifest digest (${PULL_PLATFORM}): ${REGISTRY_MANIFEST_DIGEST}"

# Content integrity: pull back and compare image config digest (OCI config / docker .Id).
# Tag may not exist after pull-by-digest only — inspect via repo@manifest digest.
docker pull --platform "$PULL_PLATFORM" "${REGISTRY_IMAGE}@${REGISTRY_MANIFEST_DIGEST}"
docker tag "${REGISTRY_IMAGE}@${REGISTRY_MANIFEST_DIGEST}" "$REMOTE_REF"

# OCI image config digest (fleet / supervisor). Do not use manifest digest or ambiguous docker .Id alone.
REGISTRY_CONFIG_DIGEST="$(docker buildx imagetools inspect "$REMOTE_REF" --raw | python3 -c "
import json, sys
m = json.load(sys.stdin)
cfg = (m.get('config') or {}).get('digest', '')
if not cfg.startswith('sha256:'):
    sys.exit('missing config digest in raw manifest')
print(cfg)
")"
[[ "$REGISTRY_CONFIG_DIGEST" != "$REGISTRY_MANIFEST_DIGEST" ]] \
  || fail "registry config digest equals manifest digest — refuse to publish ambiguous identity"

if [[ "$REGISTRY_CONFIG_DIGEST" != "$BUILT_CONFIG" && "$REGISTRY_CONFIG_DIGEST" != "$LOCAL_CONFIG" ]]; then
  if [[ "$BUILT_CONFIG" == "$REGISTRY_MANIFEST_DIGEST" || "$LOCAL_CONFIG" == "$REGISTRY_MANIFEST_DIGEST" ]]; then
    echo "push-backend-image: correcting docker .Id alias (manifest digest) -> OCI config ${REGISTRY_CONFIG_DIGEST}" >&2
  else
    fail "config digest mismatch: registry ${REGISTRY_CONFIG_DIGEST} != build ${BUILT_CONFIG}"
  fi
fi
LOCAL_CONFIG="$REGISTRY_CONFIG_DIGEST"
PULLED_ID="$(docker image inspect "$REMOTE_REF" --format '{{.Id}}')"
if [[ "$PULLED_ID" != "$LOCAL_CONFIG" && "$PULLED_ID" == "$REGISTRY_MANIFEST_DIGEST" ]]; then
  echo "push-backend-image: note: docker .Id matches manifest digest; using OCI config digest ${LOCAL_CONFIG} for fleet" >&2
fi

if [[ -x "${ROOT}/scripts/deploy/verify-backend-image.sh" ]]; then
  POM_BACKEND_IMAGE="$REMOTE_REF" POM_GIT_SHA_FULL="${POM_GIT_SHA_FULL:-}" \
    bash "${ROOT}/scripts/deploy/verify-backend-image.sh"
fi

cat >"$ENV_FILE" <<EOF
# Generated by build-backend-image.sh + push-backend-image.sh
POM_REGISTRY_IMAGE=${REGISTRY_IMAGE}
POM_BACKEND_IMAGE=${REMOTE_REF}
# Image config digest — fleet checks, supervisor /status, container .Image
POM_BACKEND_IMAGE_CONFIG_DIGEST=${LOCAL_CONFIG}
POM_BACKEND_IMAGE_DIGEST=${LOCAL_CONFIG}
# Registry platform manifest digest — use for docker pull repo@sha256:…
POM_REGISTRY_MANIFEST_DIGEST=${REGISTRY_MANIFEST_DIGEST}
POM_GIT_SHA=${POM_GIT_SHA}
POM_GIT_SHA_FULL=${POM_GIT_SHA_FULL}
POM_BUILD_TIME=${POM_BUILD_TIME:-}
POM_REQUIRE_GIT_SHA=${POM_REQUIRE_GIT_SHA:-1}
POM_LOCAL_IMAGE=${LOCAL_REF}
POM_PULL_PLATFORM=${PULL_PLATFORM}
EOF

echo "push-backend-image: OK remote=${REMOTE_REF}"
echo "push-backend-image: pull on hosts:"
echo "  docker pull --platform ${PULL_PLATFORM} ${REGISTRY_IMAGE}@${REGISTRY_MANIFEST_DIGEST}"
echo "push-backend-image: fleet/supervisor digest (config): ${LOCAL_CONFIG}"