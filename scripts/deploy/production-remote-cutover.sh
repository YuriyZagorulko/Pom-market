#!/usr/bin/env bash
# Production cutover on the VPS/capture host. Run as root or a user in the docker group.
# Requires: BACKEND_IMAGE_ENV (from CI), POM_DEPLOY_ROOT (git checkout with compose files).
set -euo pipefail

fail() {
  echo "production-remote-cutover: $*" >&2
  exit 1
}

BACKEND_IMAGE_ENV="${BACKEND_IMAGE_ENV:?set BACKEND_IMAGE_ENV to backend-image.env from CI}"
POM_DEPLOY_ROOT="${POM_DEPLOY_ROOT:?set POM_DEPLOY_ROOT to repo path on this host}"
COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.prod.yml}"
ENV_FILE="${ENV_FILE:-.env}"
CAPTURE_COMPOSE="${CAPTURE_COMPOSE:-docker-compose.capture.yml}"
CAPTURE_PROJECT="${CAPTURE_PROJECT:-pom-market-capture}"
SKIP_BACKUP="${SKIP_BACKUP:-0}"
SKIP_MIGRATE="${SKIP_MIGRATE:-0}"
RECREATE_CAPTURE="${RECREATE_CAPTURE:-1}"

[[ -f "$BACKEND_IMAGE_ENV" ]] || fail "missing $BACKEND_IMAGE_ENV"
[[ -d "$POM_DEPLOY_ROOT" ]] || fail "missing deploy root $POM_DEPLOY_ROOT"

cd "$POM_DEPLOY_ROOT"

# shellcheck disable=SC1090
source "$BACKEND_IMAGE_ENV"

SNAP="${POM_DEPLOY_SNAPSHOT_DIR:-$HOME/pom-deploy-snapshots}/$(date -u +%Y%m%dT%H%MZ)"
mkdir -p "$SNAP"
{
  echo "cutover_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "git_sha=${POM_GIT_SHA_FULL:-}"
  echo "config_digest=${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}"
  echo "manifest_digest=${POM_REGISTRY_MANIFEST_DIGEST:-}"
} >"$SNAP/release.txt"

for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture' || true); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >>"$SNAP/containers-before.txt"
done

merge_pom_env() {
  local src="$1" dst="$2"
  [[ -f "$dst" ]] || touch "$dst"
  python3 - "$src" "$dst" <<'PY'
import pathlib, re, sys
src, dst = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
updates = {}
for line in src.read_text().splitlines():
    line = line.strip()
    if not line or line.startswith("#") or "=" not in line:
        continue
    k, v = line.split("=", 1)
    if k.startswith("POM_"):
        updates[k] = v
if not updates:
    raise SystemExit("production-remote-cutover: no POM_* in backend-image.env")
lines = dst.read_text().splitlines() if dst.exists() else []
out, seen = [], set()
for line in lines:
    if "=" in line and not line.strip().startswith("#"):
        k = line.split("=", 1)[0]
        if k in updates:
            out.append(f"{k}={updates[k]}")
            seen.add(k)
            continue
    out.append(line)
for k, v in updates.items():
    if k not in seen:
        out.append(f"{k}={v}")
dst.write_text("\n".join(out).rstrip() + "\n")
PY
}

merge_pom_env "$BACKEND_IMAGE_ENV" "$ENV_FILE"
echo "production-remote-cutover: merged POM_* into $ENV_FILE"

command -v docker >/dev/null || fail "docker not found"

if [[ -n "${POM_REGISTRY_IMAGE:-}" && -n "${POM_REGISTRY_MANIFEST_DIGEST:-}" ]]; then
  docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" \
    "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}"
  docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "${POM_BACKEND_IMAGE}"
elif [[ -n "${POM_BACKEND_IMAGE:-}" ]]; then
  docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" "${POM_BACKEND_IMAGE}"
else
  fail "no image reference to pull"
fi

got="$(docker image inspect "${POM_BACKEND_IMAGE}" --format '{{.Id}}')"
if [[ "$got" != "${POM_BACKEND_IMAGE_CONFIG_DIGEST}" ]]; then
  fail "pulled image config $got != expected ${POM_BACKEND_IMAGE_CONFIG_DIGEST}"
fi
echo "production-remote-cutover: image pull OK ${POM_BACKEND_IMAGE}"

if [[ "$SKIP_BACKUP" != "1" && -f "$ENV_FILE" ]]; then
  COMPOSE_FILE="$COMPOSE_FILE" ENV_FILE="$ENV_FILE" OUT_DIR="$SNAP" \
    bash scripts/deploy/backup.sh || fail "postgres backup failed"
fi

if [[ "$SKIP_MIGRATE" != "1" ]]; then
  docker compose -f "$COMPOSE_FILE" --env-file "$ENV_FILE" up -d --no-build --pull never migrate
  docker compose -f "$COMPOSE_FILE" --env-file "$ENV_FILE" wait migrate \
    || fail "migrate service failed"
fi

docker compose -f "$COMPOSE_FILE" --env-file "$ENV_FILE" up -d --no-build --pull never api worker

if [[ "$RECREATE_CAPTURE" == "1" && -f "$CAPTURE_COMPOSE" ]]; then
  docker compose -p "$CAPTURE_PROJECT" -f "$CAPTURE_COMPOSE" --env-file "$ENV_FILE" \
    up -d --no-deps --no-build --pull never --force-recreate clob-capture
fi

for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture' || true); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >>"$SNAP/containers-after.txt"
done

BACKEND_IMAGE_ENV="$BACKEND_IMAGE_ENV" \
  API_HEALTH_URL="${API_HEALTH_URL:-http://127.0.0.1:4321/health}" \
  CONTAINER_PREFIX="${CONTAINER_PREFIX:-pom-market}" \
  bash scripts/deploy/post-deploy-verify.sh "$BACKEND_IMAGE_ENV"

echo "production-remote-cutover: OK snapshot=$SNAP"