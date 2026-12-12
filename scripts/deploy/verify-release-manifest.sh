#!/usr/bin/env bash
# Validate release-manifest.json structure and consistency with backend-image.env.
# REQUIRE_PUBLISHED=1 (deploy path): the release must also carry a registry repository and
# a registry manifest digest distinct from the config digest, so the host can pull by digest.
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

python3 - "$MANIFEST" "$ENV_FILE" "${REQUIRE_PUBLISHED:-0}" <<'PY'
import json
import re
import sys

manifest_path, env_path, require_published = sys.argv[1:4]
require_published = require_published == "1"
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

alias = deploy.get("POM_BACKEND_IMAGE_DIGEST")
if alias and alias != config:
    raise SystemExit("verify-release-manifest: POM_BACKEND_IMAGE_DIGEST must equal the config digest")

manifest_digest = img.get("platform_manifest_digest") or ""
if require_published:
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", manifest_digest):
        raise SystemExit("verify-release-manifest: published release has no platform_manifest_digest")
    if deploy.get("POM_REGISTRY_MANIFEST_DIGEST") != manifest_digest:
        raise SystemExit("verify-release-manifest: deploy_env POM_REGISTRY_MANIFEST_DIGEST != image.platform_manifest_digest")
    repo = img.get("registry_repository") or ""
    if not repo or ":" in repo.rsplit("/", 1)[-1] or "@" in repo:
        raise SystemExit(f"verify-release-manifest: invalid registry_repository {repo!r}")
    if deploy["POM_BACKEND_IMAGE"] != f"{repo}:{git_sha}":
        raise SystemExit("verify-release-manifest: deploy_env POM_BACKEND_IMAGE must be <registry>:<sha_short>")

if doc.get("components") is not None:
    comps = doc["components"]
    for role in ("migrate", "api", "worker", "historical-replay-worker"):
        if (comps.get(role) or {}).get("artifact") != "backend_image":
            raise SystemExit(f"verify-release-manifest: component {role} must map to backend_image")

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

keys = ["POM_BACKEND_IMAGE_CONFIG_DIGEST", "POM_GIT_SHA", "POM_GIT_SHA_FULL"]
if require_published:
    keys += ["POM_BACKEND_IMAGE", "POM_REGISTRY_MANIFEST_DIGEST"]
for key in keys:
    if require_published and not env.get(key):
        raise SystemExit(f"verify-release-manifest: env file missing {key}")
    if env.get(key) and env.get(key) != deploy.get(key):
        raise SystemExit(f"verify-release-manifest: {key} mismatch env vs manifest")

mode = "published" if require_published else "qualified"
print(f"verify-release-manifest: OK ({mode}) git={git_sha} config={config} manifest={manifest_digest or '-'}")
PY