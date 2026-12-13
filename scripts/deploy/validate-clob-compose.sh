#!/usr/bin/env bash
# Read-only checks: production compose exposes CLOB catalog on api + worker (RO, mount guard).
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

# Compose substitution needs POSTGRES_PASSWORD even though clob checks only touch api/worker.
POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-validate-compose-check}"
export POM_BACKEND_IMAGE="${POM_BACKEND_IMAGE:-pom-market-backend:validate-placeholder}"
export POM_ADMIN_IMAGE="${POM_ADMIN_IMAGE:-pom-market-admin:validate-placeholder}"
export POM_USER_IMAGE="${POM_USER_IMAGE:-pom-market-user:validate-placeholder}"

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

compose_text = open(compose_path, encoding="utf-8").read()
if "create_host_path: false" not in compose_text:
    raise SystemExit("validate-clob-compose: compose must set bind.create_host_path: false for capture data")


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


def check_catalog_ro(service_name: str, service: dict) -> None:
    if not service:
        raise SystemExit(f"validate-clob-compose: missing {service_name} service")
    env = env_map(service)
    required = {
        "CLOB_CAPTURE_DATA_DIR": "/data/market_capture",
        "CLOB_CAPTURE_MOUNT_GUARD": "1",
        "CLOB_CAPTURE_CATALOG_READ_ONLY": "1",
    }
    for key, want in required.items():
        got = env.get(key)
        if got != want:
            raise SystemExit(f"validate-clob-compose: {service_name}.{key}={got!r}, want {want!r}")
    if not env.get("CLOB_CAPTURE_DISK_UUID"):
        raise SystemExit(f"validate-clob-compose: {service_name} missing CLOB_CAPTURE_DISK_UUID")

    volumes = service.get("volumes") or []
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
        raise SystemExit(f"validate-clob-compose: {service_name} missing /data/market_capture bind mount")
    if data_mount.get("read_only") is not True:
        raise SystemExit(f"validate-clob-compose: {service_name} market_capture mount must be read_only: true")
    src = str(data_mount.get("source") or "")
    if not src or src.startswith("/var/lib/docker"):
        raise SystemExit(f"validate-clob-compose: {service_name} market_capture source must be explicit host path")

    if not uuid_mount:
        raise SystemExit(f"validate-clob-compose: {service_name} missing /dev/disk/by-uuid bind mount")
    if uuid_mount.get("read_only") is not True:
        raise SystemExit(f"validate-clob-compose: {service_name} /dev/disk/by-uuid mount must be read_only: true")


check_catalog_ro("api", services.get("api"))
check_catalog_ro("worker", services.get("worker"))

for other in ("admin", "user", "migrate", "postgres"):
    svc = services.get(other) or {}
    targets = []
    for vol in svc.get("volumes") or []:
        if isinstance(vol, dict):
            t = vol.get("target")
            if t:
                targets.append(t)
    if any(t in ("/data/market_capture", "/dev/disk/by-uuid") for t in targets):
        raise SystemExit(f"validate-clob-compose: {other} must not mount capture HDD")

print(f"validate-clob-compose: OK ({compose_path})")
PY