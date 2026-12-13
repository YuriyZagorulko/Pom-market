#!/usr/bin/env bash
# Ensure migrate, api, worker, historical-replay-worker (prod) and clob-capture (capture compose)
# reference the same backend image, and that none of them can build or pull on its own
# (no build:, pull_policy never), so Coolify or `docker compose up` never makes another image.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "validate-backend-image-compose: $*" >&2
  exit 1
}

COMPOSE_MAIN="${COMPOSE_FILE:-docker-compose.prod.yml}"
COMPOSE_CAPTURE="${CAPTURE_COMPOSE_FILE:-docker-compose.capture.yml}"
ENV_FILE="${ENV_FILE:-.env.production.example}"

[[ -f "$COMPOSE_MAIN" ]] || fail "missing $COMPOSE_MAIN"
[[ -f "$COMPOSE_CAPTURE" ]] || fail "missing $COMPOSE_CAPTURE"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE"

# Services use env_file path `.env` (required). CI has no secrets file — use the example for config-only validation.
if [[ ! -f .env ]]; then
  cp "$ENV_FILE" .env
fi
command -v python3 >/dev/null || fail "python3 required"

POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-validate-compose-check}"
export POSTGRES_PASSWORD
POM_BACKEND_IMAGE="${POM_BACKEND_IMAGE:-pom-market-backend:validate-placeholder}"
export POM_BACKEND_IMAGE
POM_ADMIN_IMAGE="${POM_ADMIN_IMAGE:-pom-market-admin:validate-placeholder}"
POM_USER_IMAGE="${POM_USER_IMAGE:-pom-market-user:validate-placeholder}"
export POM_ADMIN_IMAGE POM_USER_IMAGE

cfg_main="$(docker compose -f "$COMPOSE_MAIN" --env-file "$ENV_FILE" config --format json)"
cfg_cap="$(docker compose -f "$COMPOSE_CAPTURE" --env-file "$ENV_FILE" config --format json)"

python3 - "$cfg_main" "$cfg_cap" <<'PY'
import json
import sys

main = json.loads(sys.argv[1])
cap = json.loads(sys.argv[2])

def image_of(doc, name):
    svc = (doc.get("services") or {}).get(name) or {}
    return svc.get("image")

required = {
    "prod_migrate": ("main", "migrate"),
    "prod_api": ("main", "api"),
    "prod_worker": ("main", "worker"),
    "prod_replay": ("main", "historical-replay-worker"),
    "capture_clob": ("cap", "clob-capture"),
}

docs = {"main": main, "cap": cap}
refs = {}
for key, (doc_key, svc) in required.items():
    img = image_of(docs[doc_key], svc)
    if not img:
        raise SystemExit(f"validate-backend-image-compose: missing image on {svc} ({doc_key})")
    refs[key] = img
    svc_doc = (docs[doc_key].get("services") or {}).get(svc) or {}
    if "build" in svc_doc:
        raise SystemExit(
            f"validate-backend-image-compose: {svc} ({doc_key}) declares build:; the backend image comes only from CI"
        )
    if svc_doc.get("pull_policy") != "never":
        raise SystemExit(
            f"validate-backend-image-compose: {svc} ({doc_key}) pull_policy must be never, got {svc_doc.get('pull_policy')!r}"
        )

unique = set(refs.values())
if len(unique) != 1:
    raise SystemExit(f"validate-backend-image-compose: image mismatch {refs}")

def is_unified_backend_ref(img: str) -> bool:
    if img in ("pom-market-api:prod", "pom-market-worker:prod"):
        return False
    base = img.split("/")[-1]
    if base.endswith(":prod") or base == "pom-market-backend:prod":
        return False
    if img.startswith("pom-market-backend:"):
        return True
    if base.startswith("pom-market-backend:"):
        return True
    return False


for img in refs.values():
    if img.endswith(":prod") or img.split("/")[-1].endswith(":prod"):
        raise SystemExit(
            f"validate-backend-image-compose: floating prod tag {img!r}; use pom-market-backend:<git-sha>"
        )
    if not is_unified_backend_ref(img):
        raise SystemExit(
            f"validate-backend-image-compose: expected unified pom-market-backend:<sha> ref, got {img!r}"
        )

# Frontends: release images from CI (POM_ADMIN_IMAGE / POM_USER_IMAGE), never built here.
import os
for svc, var in (("admin", "POM_ADMIN_IMAGE"), ("user", "POM_USER_IMAGE")):
    svc_doc = (main.get("services") or {}).get(svc) or {}
    if "build" in svc_doc:
        raise SystemExit(f"validate-backend-image-compose: {svc} declares build:; frontend images come only from CI")
    if svc_doc.get("pull_policy") != "never":
        raise SystemExit(f"validate-backend-image-compose: {svc} pull_policy must be never")
    if svc_doc.get("image") != os.environ[var]:
        raise SystemExit(f"validate-backend-image-compose: {svc} image must be ${{{var}}}, got {svc_doc.get('image')!r}")
    if svc_doc["image"].endswith(":prod"):
        raise SystemExit(f"validate-backend-image-compose: floating prod tag on {svc}")

print(f"validate-backend-image-compose: OK unified image {refs['prod_api']}")
PY