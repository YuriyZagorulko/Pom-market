#!/usr/bin/env bash
# Read-only checks: production compose exposes CLOB catalog on api (RO, mount guard).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.prod.yml}"
ENV_FILE="${ENV_FILE:-.env.production.example}"

fail() {
  echo "validate-clob-compose: $*" >&2
  exit 1
}

[[ -f "$COMPOSE_FILE" ]] || fail "missing $COMPOSE_FILE"
[[ -f "$ENV_FILE" ]] || fail "missing $ENV_FILE (set ENV_FILE for deploy secrets)"
command -v docker >/dev/null || fail "docker not found"
command -v python3 >/dev/null || fail "python3 not found (parse compose config)"

# Compose substitution needs POSTGRES_PASSWORD even though clob checks only touch api.
POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-validate-compose-check}"

cfg="$(
  docker compose -f "$COMPOSE_FILE" --env-file "$ENV_FILE" config --format json 2>&1
)" || fail "docker compose config failed: $cfg"

python3 - "$cfg" "$COMPOSE_FILE" <<'PY'
import json
import sys

raw, compose_path = sys.argv[1], sys.argv[2]
try:
    doc = json.loads(raw)
except json.JSONDecodeError as exc:
    raise SystemExit(f"validate-clob-compose: invalid compose json: {exc}")

services = doc.get("services") or {}
if "clob-capture" in services or "pom-clob-capture" in str(services):
    raise SystemExit("validate-clob-compose: capture must not be in trading compose")

api = services.get("api")
if not api:
    raise SystemExit("validate-clob-compose: missing api service")

def env_map(service):
    env = service.get("environment") or {}
    if isinstance(env, list):
        out = {}
        for item in env:
            if isinstance(item, str) and "=" in item:
                k, v = item.split("=", 1)
                out[k] = v
        return out
    return dict(env)

api_env = env_map(api)
required = {
    "CLOB_CAPTURE_DATA_DIR": "/data/market_capture",
    "CLOB_CAPTURE_MOUNT_GUARD": "1",
    "CLOB_CAPTURE_CATALOG_READ_ONLY": "1",
}
for key, want in required.items():
    got = api_env.get(key)
    if got != want:
        raise SystemExit(f"validate-clob-compose: api.{key}={got!r}, want {want!r}")

if not api_env.get("CLOB_CAPTURE_DISK_UUID"):
    raise SystemExit("validate-clob-compose: api missing CLOB_CAPTURE_DISK_UUID")

volumes = api.get("volumes") or []
data_mount = None
uuid_mount = None
for vol in volumes:
    if not isinstance(vol, dict):
        continue
    target = vol.get("target") or ""
    if target == "/data/market_capture":
        data_mount = vol
    if target == "/dev/disk/by-uuid":
        uuid_mount = vol

if not data_mount:
    raise SystemExit("validate-clob-compose: api missing /data/market_capture bind mount")
if data_mount.get("read_only") is not True:
    raise SystemExit("validate-clob-compose: market_capture mount must be read_only: true")
bind = data_mount.get("bind") or {}
src = str(data_mount.get("source") or "")
compose_text = open(compose_path, encoding="utf-8").read()
if "create_host_path: false" not in compose_text:
    raise SystemExit("validate-clob-compose: compose must set bind.create_host_path: false for capture data")
if not src or src.startswith("/var/lib/docker"):
    raise SystemExit("validate-clob-compose: market_capture source must be explicit host path")

if not uuid_mount:
    raise SystemExit("validate-clob-compose: api missing /dev/disk/by-uuid bind mount")
if uuid_mount.get("read_only") is not True:
    raise SystemExit("validate-clob-compose: /dev/disk/by-uuid mount must be read_only: true")

worker = services.get("worker") or {}
worker_targets = []
for vol in worker.get("volumes") or []:
    if isinstance(vol, dict):
        t = vol.get("target")
        if t:
            worker_targets.append(t)
    elif isinstance(vol, str) and ":" in vol:
        worker_targets.append(vol.rsplit(":", 1)[-1])
if any(t in ("/data/market_capture", "/dev/disk/by-uuid") for t in worker_targets):
    raise SystemExit("validate-clob-compose: worker must not mount capture HDD (api-only catalog)")

print(f"validate-clob-compose: OK ({compose_path})")
PY