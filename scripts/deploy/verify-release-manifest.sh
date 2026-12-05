#!/usr/bin/env bash
# Validate release-manifest.json structure and consistency with backend-image.env.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "verify-release-manifest: $*" >&2
  exit 1
}

MANIFEST="${1:-${ROOT}/.deploy/release-manifest.json}"
ENV_FILE="${2:-${ROOT}/.deploy/backend-image.env}"

[[ -f "$MANIFEST" ]] || fail "missing manifest: $MANIFEST"
[[ -f "$ENV_FILE" ]] || fail "missing env file: $ENV_FILE"

python3 - "$MANIFEST" "$ENV_FILE" <<'PY'
import json
import re
import sys

manifest_path, env_path = sys.argv[1:3]
doc = json.load(open(manifest_path))
if doc.get("schema") != "pom-market-release-manifest/v1":
    raise SystemExit(f"verify-release-manifest: bad schema {doc.get('schema')!r}")

git_sha = (doc.get("git") or {}).get("sha_short") or ""
git_full = (doc.get("git") or {}).get("sha_full") or ""
if not re.fullmatch(r"[0-9a-f]{12}", git_sha):
    raise SystemExit(f"verify-release-manifest: invalid sha_short {git_sha!r}")
if not re.fullmatch(r"[0-9a-f]{40}", git_full):
    raise SystemExit(f"verify-release-manifest: invalid sha_full {git_full!r}")

img = doc.get("image") or {}
config = img.get("config_digest") or ""
if not re.fullmatch(r"sha256:[0-9a-f]{64}", config):
    raise SystemExit(f"verify-release-manifest: invalid config_digest {config!r}")

deploy = doc.get("deploy_env") or {}
for key in (
    "POM_BACKEND_IMAGE",
    "POM_BACKEND_IMAGE_CONFIG_DIGEST",
    "POM_GIT_SHA",
    "POM_GIT_SHA_FULL",
):
    if not deploy.get(key):
        raise SystemExit(f"verify-release-manifest: deploy_env missing {key}")

if deploy["POM_GIT_SHA"] != git_sha:
    raise SystemExit("verify-release-manifest: deploy_env POM_GIT_SHA != git.sha_short")
if deploy["POM_GIT_SHA_FULL"] != git_full:
    raise SystemExit("verify-release-manifest: deploy_env POM_GIT_SHA_FULL != git.sha_full")
if deploy["POM_BACKEND_IMAGE_CONFIG_DIGEST"] != config:
    raise SystemExit("verify-release-manifest: deploy_env config digest != image.config_digest")
if config == (img.get("platform_manifest_digest") or ""):
    raise SystemExit(
        "verify-release-manifest: config_digest equals platform_manifest_digest — use image config .Id for fleet checks"
    )

exes = doc.get("executables") or {}
for name in ("pom-api", "pom-worker", "pom-historical-replay-worker", "pom-clob-capture"):
    block = exes.get(name) or {}
    sha = block.get("sha256") or ""
    if not re.fullmatch(r"[0-9a-f]{64}", sha):
        raise SystemExit(f"verify-release-manifest: missing executable sha256 for {name}")

env = {}
for line in open(env_path):
    line = line.strip()
    if not line or line.startswith("#") or "=" not in line:
        continue
    k, v = line.split("=", 1)
    env[k] = v

for key in ("POM_BACKEND_IMAGE_CONFIG_DIGEST", "POM_GIT_SHA", "POM_GIT_SHA_FULL"):
    if env.get(key) and env.get(key) != deploy.get(key):
        raise SystemExit(f"verify-release-manifest: {key} mismatch env vs manifest")

print(f"verify-release-manifest: OK git={git_sha} config={config}")
PY