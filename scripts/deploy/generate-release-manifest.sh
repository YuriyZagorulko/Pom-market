#!/usr/bin/env bash
# Write .deploy/release-manifest.json from backend-image.env + in-image backend-manifest.json.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() { echo "generate-release-manifest: $*" >&2; exit 1; }

ENV_FILE="${ROOT}/.deploy/backend-image.env"
OUT="${ROOT}/.deploy/release-manifest.json"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE — run build-backend-image.sh first"

# shellcheck disable=SC1090
source "$ENV_FILE"
[[ -n "${POM_BACKEND_IMAGE:-}" ]] || fail "POM_BACKEND_IMAGE unset"

IN_IMAGE="$(docker run --rm --entrypoint cat "$POM_BACKEND_IMAGE" /usr/local/share/pom-market/backend-manifest.json)"
RESOLVE_CONFIG="${ROOT}/scripts/deploy/resolve-image-config-digest.sh"
if [[ -x "$RESOLVE_CONFIG" ]] && CONFIG="$("$RESOLVE_CONFIG" "$POM_BACKEND_IMAGE" 2>/dev/null)"; then
  :
else
  CONFIG="$(docker image inspect "$POM_BACKEND_IMAGE" --format '{{.Id}}')"
fi
[[ "$CONFIG" == "${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}" ]] || fail "env config digest != resolved image config"

python3 - "$ENV_FILE" "$IN_IMAGE" "$CONFIG" "$OUT" <<'PY'
import json, os, re, sys
from datetime import datetime, timezone

env_path, in_image, config, out_path = sys.argv[1:5]
env = {}
for line in open(env_path):
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    if "=" in line:
        k, v = line.split("=", 1)
        env[k] = v

bin_manifest = json.loads(in_image)

def frontend(app):
    up = app.upper()
    ref = env.get(f"POM_{up}_IMAGE", "")
    if not ref:
        return None
    return {
        "reference": ref,
        "registry_repository": env.get(f"POM_{up}_REGISTRY_IMAGE", ""),
        "config_digest": env.get(f"POM_{up}_IMAGE_CONFIG_DIGEST", ""),
        "platform_manifest_digest": env.get(f"POM_{up}_REGISTRY_MANIFEST_DIGEST", ""),
    }

frontends = {app: frontend(app) for app in ("admin", "user") if frontend(app)}
git_block = {
        "sha_full": env.get("POM_GIT_SHA_FULL", ""),
        "sha_short": env.get("POM_GIT_SHA", ""),
    }
tooling = env.get("POM_TOOLING_GIT_SHA_FULL", "")
if tooling and tooling != git_block["sha_full"]:
    git_block["tooling_sha_full"] = tooling
doc = {
    "schema": "pom-market-release-manifest/v2",
    "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "git": git_block,
    "image": {
        "reference": env.get("POM_BACKEND_IMAGE", ""),
        "registry_repository": env.get("POM_REGISTRY_IMAGE", ""),
        "config_digest": config,
        "platform_manifest_digest": env.get("POM_REGISTRY_MANIFEST_DIGEST") or None,
        "pull_platform": env.get("POM_PULL_PLATFORM", "linux/amd64"),
        "built_at_label": bin_manifest.get("built_at"),
        "build_time_arg": env.get("POM_BUILD_TIME", ""),
    },
    "executables": bin_manifest.get("executables", {}),
    "deploy_env": {
        "POM_BACKEND_IMAGE": env.get("POM_REGISTRY_IMAGE", "") + ":" + env.get("POM_GIT_SHA", "")
        if env.get("POM_REGISTRY_IMAGE")
        else env.get("POM_BACKEND_IMAGE", ""),
        "POM_BACKEND_IMAGE_CONFIG_DIGEST": config,
        "POM_BACKEND_IMAGE_DIGEST": config,
        "POM_REGISTRY_MANIFEST_DIGEST": env.get("POM_REGISTRY_MANIFEST_DIGEST") or "",
        "POM_GIT_SHA": env.get("POM_GIT_SHA", ""),
        "POM_GIT_SHA_FULL": env.get("POM_GIT_SHA_FULL", ""),
        "POM_BUILD_TIME": env.get("POM_BUILD_TIME", ""),
        "POM_REQUIRE_GIT_SHA": env.get("POM_REQUIRE_GIT_SHA", "1"),
        "POM_PULL_PLATFORM": env.get("POM_PULL_PLATFORM", "linux/amd64"),
        **{
            f"POM_{app.upper()}_{suffix}": env.get(f"POM_{app.upper()}_{suffix}", "")
            for app in frontends
            for suffix in ("IMAGE", "REGISTRY_IMAGE", "IMAGE_CONFIG_DIGEST", "REGISTRY_MANIFEST_DIGEST")
        },
    },
    # One release: every production component runs an artifact of this commit, and every
    # deploy updates all of them. Backend roles and capture share the backend image; the
    # host capture supervisor is that image's pom-capture-supervisor executable; admin and
    # user are images built in the same workflow run from the same commit.
    "components": {
        "migrate": {"artifact": "backend_image", "executable": "pom-api", "recreated_by_deploy": True},
        "api": {"artifact": "backend_image", "executable": "pom-api", "recreated_by_deploy": True},
        "worker": {"artifact": "backend_image", "executable": "pom-worker", "recreated_by_deploy": True},
        "historical-replay-worker": {
            "artifact": "backend_image",
            "executable": "pom-historical-replay-worker",
            "recreated_by_deploy": True,
        },
        "clob-capture": {"artifact": "backend_image", "executable": "pom-clob-capture", "recreated_by_deploy": True},
        "capture-supervisor": {
            "artifact": "backend_image_host_binary",
            "executable": "pom-capture-supervisor",
            "recreated_by_deploy": True,
        },
        "admin": {"artifact": "admin_image", "recreated_by_deploy": True},
        "user": {"artifact": "user_image", "recreated_by_deploy": True},
    },
    "frontends": frontends,
    "ci": {
        "workflow_run_id": os.environ.get("GITHUB_RUN_ID", ""),
        "workflow_run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT", ""),
        "workflow": os.environ.get("GITHUB_WORKFLOW", ""),
        "event": os.environ.get("GITHUB_EVENT_NAME", ""),
    },
    "notes": {
        "content_identity": "executable sha256 in this manifest",
        "fleet_identity": "image config_digest",
        "pull_identity": "platform_manifest_digest after registry push",
    },
}
os.makedirs(os.path.dirname(out_path), exist_ok=True)
with open(out_path, "w") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
print(f"generate-release-manifest: wrote {out_path}")
PY