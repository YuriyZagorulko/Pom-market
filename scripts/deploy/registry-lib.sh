#!/usr/bin/env bash
# Registry helpers shared by push-frontend-image.sh (sourced, not executed).
#   registry_tag_config_digest REF PLATFORM   -> config digest of an existing tag, empty if
#                                                the tag does not exist, rc!=0 if unreadable
#   registry_platform_manifest_digest REF PLATFORM -> platform manifest digest of a tag

registry_tag_config_digest() {
  local ref="$1" platform="$2" raw err rc child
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
    sed 's/^/registry: /' "$err" >&2
    rm -f "$err"
    return 1
  fi
  rm -f "$err"
  child="$(printf '%s' "$raw" | PULL_PLATFORM="$platform" python3 -c '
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

registry_platform_manifest_digest() {
  local ref="$1" platform="$2"
  docker buildx imagetools inspect "$ref" --format '{{json .}}' | PULL_PLATFORM="$platform" python3 -c '
import json, os, sys
doc = json.load(sys.stdin)
os_name, _, arch = os.environ["PULL_PLATFORM"].partition("/")
m = doc.get("manifest") or {}
media = (m.get("mediaType") or "").lower()
if "index" in media or "manifest.list" in media:
    for ent in (m.get("manifests") or []):
        p = ent.get("platform") or {}
        if p.get("os") == os_name and p.get("architecture") == arch:
            print(ent.get("digest", ""))
            break
    else:
        sys.exit(1)
elif m.get("digest"):
    print(m["digest"])
else:
    sys.exit(1)
'
}
