#!/usr/bin/env bash
# Production cutover on the VPS/capture host. Run as a user in the docker group.
# Requires: BACKEND_IMAGE_ENV (from CI), POM_DEPLOY_ROOT (git checkout with compose files).
#
# One release, every component. A deploy moves ALL production components to the release
# commit: migrate, api, worker, historical-replay-worker, clob-capture (Capture V2), the host
# capture supervisor (binary from the release image) and the admin/user frontends (images
# built by CI from the same commit). postgres is never recreated. Every compose step runs
# --no-deps --no-build --pull never. Optional host file:
#   $HOME/.config/pommarket/production-cutover.env
#
# Order (nothing running is changed before PREFLIGHT has passed):
#   1. caller controls are fixed; the host file cannot change them
#   2. release identity check (git HEAD, backend + admin + user refs, manifest and config
#      digests, release manifest v2)
#   3. PREFLIGHT, read-only for running services:
#        Coolify compose copy, required env (names only), compose model of the backend
#        services and of admin/user, postgres ready and backup space, pull of the backend,
#        admin and user images by registry manifest digest + config digest + revision label,
#        capture compose + capture V2 preflight, release supervisor binary (sha256 against
#        the manifest, loads on this host), supervisor up with capture desired running
#   4. APPLY: merge POM_* into env files (stale POM_CAPTURE_IMAGE pins removed), backup,
#      migrate, api, worker, historical-replay-worker, then capture: install the release
#      supervisor, stop it, recreate clob-capture (graceful SIGTERM), start it and wait until
#      it reports capture on the release; then admin and user
#   5. VERIFY: post-deploy-verify.sh (HTTP, health, fleet digest incl. capture) and
#      verify-release-components.py: the table of every component's running commit and
#      digest against the release. Any mismatch fails the deploy.
#   6. COOLIFY ENV SYNC (Coolify mode only): write the release POM_* keys (backend and
#      frontend images) into Coolify's stored application env and read them back, so a later
#      Coolify Deploy/Redeploy starts this release, not the previous images.
# A failure in steps 1-3 leaves the running release exactly as it was (status failed). A
# failure after a running service changed is status degraded: never reported as success, no
# automatic rollback (PAPER state and capture data stay as they are). Every run that gets
# past step 2 writes $SNAP/deployment-result.json (with the component table when verified).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

fail() {
  echo "production-remote-cutover: $*" >&2
  exit 1
}

# Controls that only the caller (CI or an operator's own shell) may set. The host cutover
# env file may provide defaults for anything else, but a value it sets for one of these is
# ignored with a warning.
POM_CUTOVER_CALLER_ONLY=(SKIP_BACKUP SKIP_MIGRATE DEPLOY_MODE DEPLOY_ORDER_AT)
# Paths the caller normally passes; the host file may fill them only when the caller did not.
POM_CUTOVER_CALLER_FIRST=(BACKEND_IMAGE_ENV POM_DEPLOY_ROOT EXPECTED_GIT_SHA_FULL RELEASE_MANIFEST)

pom_cutover_load_host_env() {
  local host_env="$1" name
  local -A caller_set=() caller_val=()
  for name in "${POM_CUTOVER_CALLER_ONLY[@]}" "${POM_CUTOVER_CALLER_FIRST[@]}"; do
    if [[ -n "${!name+x}" ]]; then
      caller_set[$name]=1
      caller_val[$name]="${!name}"
    fi
  done

  set -a
  # shellcheck disable=SC1090
  source "$host_env"
  set +a
  echo "production-remote-cutover: loaded $host_env"

  for name in "${POM_CUTOVER_CALLER_ONLY[@]}"; do
    if [[ -n "${caller_set[$name]:-}" ]]; then
      if [[ "${!name-}" != "${caller_val[$name]}" ]]; then
        echo "production-remote-cutover: WARN host cutover env sets ${name}; ignored (deploy request value kept)" >&2
      fi
      printf -v "$name" '%s' "${caller_val[$name]}"
      export "${name?}"
    elif [[ -n "${!name+x}" ]]; then
      echo "production-remote-cutover: WARN host cutover env sets ${name}; ignored (only the deploy request may set it)" >&2
      unset "$name"
    fi
  done
  for name in "${POM_CUTOVER_CALLER_FIRST[@]}"; do
    if [[ -n "${caller_set[$name]:-}" ]]; then
      if [[ "${!name-}" != "${caller_val[$name]}" ]]; then
        echo "production-remote-cutover: WARN host cutover env sets ${name}; caller value kept" >&2
      fi
      printf -v "$name" '%s' "${caller_val[$name]}"
      export "${name?}"
    fi
  done
}

# Release identity from backend-image.env: refuse anything that cannot be pulled by digest.
pom_cutover_check_release_identity() {
  [[ "${POM_GIT_SHA_FULL:-}" =~ ^[0-9a-f]{40}$ ]] || fail "release env: POM_GIT_SHA_FULL is not a full commit sha"
  [[ -n "${POM_BACKEND_IMAGE:-}" ]] || fail "release env: POM_BACKEND_IMAGE missing"
  [[ -n "${POM_REGISTRY_IMAGE:-}" ]] || fail "release env: POM_REGISTRY_IMAGE missing (not a published release)"
  [[ "${POM_REGISTRY_MANIFEST_DIGEST:-}" =~ ^sha256:[0-9a-f]{64}$ ]] \
    || fail "release env: POM_REGISTRY_MANIFEST_DIGEST missing or invalid (not a published release)"
  [[ "${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}" =~ ^sha256:[0-9a-f]{64}$ ]] \
    || fail "release env: POM_BACKEND_IMAGE_CONFIG_DIGEST missing or invalid"
  [[ "$POM_BACKEND_IMAGE_CONFIG_DIGEST" != "$POM_REGISTRY_MANIFEST_DIGEST" ]] \
    || fail "release env: config digest equals manifest digest (identity confused)"
  if [[ -n "${POM_BACKEND_IMAGE_DIGEST:-}" && "$POM_BACKEND_IMAGE_DIGEST" != "$POM_BACKEND_IMAGE_CONFIG_DIGEST" ]]; then
    fail "release env: POM_BACKEND_IMAGE_DIGEST must equal POM_BACKEND_IMAGE_CONFIG_DIGEST"
  fi
  [[ "$POM_BACKEND_IMAGE" == "${POM_REGISTRY_IMAGE}:"* ]] \
    || fail "release env: POM_BACKEND_IMAGE is not a tag of POM_REGISTRY_IMAGE"
  case "${POM_BACKEND_IMAGE##*:}" in
    latest|prod|production|main|stable) fail "release env: mutable tag ${POM_BACKEND_IMAGE##*:} refused" ;;
  esac
  [[ "${POM_BACKEND_IMAGE##*:}" == "${POM_GIT_SHA_FULL:0:12}" ]] \
    || fail "release env: POM_BACKEND_IMAGE tag is not the release commit"
  local app up image repo manifest config
  for app in admin user; do
    up="${app^^}"
    image="POM_${up}_IMAGE"; repo="POM_${up}_REGISTRY_IMAGE"
    manifest="POM_${up}_REGISTRY_MANIFEST_DIGEST"; config="POM_${up}_IMAGE_CONFIG_DIGEST"
    [[ -n "${!image:-}" && -n "${!repo:-}" ]] \
      || fail "release env: ${image} missing (a release published before the unified deploy has no ${app} image)"
    [[ "${!image}" == "${!repo}:${POM_GIT_SHA_FULL:0:12}" ]] || fail "release env: ${image} is not <registry>:<release sha>"
    [[ "${!manifest:-}" =~ ^sha256:[0-9a-f]{64}$ ]] || fail "release env: ${manifest} missing or invalid"
    [[ "${!config:-}" =~ ^sha256:[0-9a-f]{64}$ ]] || fail "release env: ${config} missing or invalid"
    [[ "${!config}" != "${!manifest}" ]] || fail "release env: ${app} config digest equals manifest digest"
  done
}

production_remote_cutover_main() {
  # shellcheck disable=SC1091
  source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"
  pom_deploy_lock_assert_held || fail "cutover requires deployment flock on FD 9"

HOST_CUTOVER_ENV="${HOST_CUTOVER_ENV:-$HOME/.config/pommarket/production-cutover.env}"
if [[ -f "$HOST_CUTOVER_ENV" ]]; then
  pom_cutover_load_host_env "$HOST_CUTOVER_ENV"
fi
# RECREATE_CAPTURE no longer exists: every deploy updates capture. A leftover value (old
# caller, host file) is ignored so it can neither skip nor force anything.
if [[ -n "${RECREATE_CAPTURE+x}" ]]; then
  echo "production-remote-cutover: WARN RECREATE_CAPTURE is obsolete and ignored; every deploy updates capture" >&2
  unset RECREATE_CAPTURE
fi

BACKEND_IMAGE_ENV="${BACKEND_IMAGE_ENV:?set BACKEND_IMAGE_ENV to backend-image.env from CI}"
POM_DEPLOY_ROOT="${POM_DEPLOY_ROOT:?set POM_DEPLOY_ROOT to repo path on this host}"
COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.prod.yml}"
ENV_FILE="${ENV_FILE:-.env}"
CAPTURE_COMPOSE="${CAPTURE_COMPOSE:-docker-compose.capture.yml}"
CAPTURE_PROJECT="${CAPTURE_PROJECT:-pom-market-capture}"
SKIP_BACKUP="${SKIP_BACKUP:-0}"
SKIP_MIGRATE="${SKIP_MIGRATE:-0}"
COOLIFY_APP_UUID="${COOLIFY_APP_UUID:-}"
COMPOSE_PROJECT_NAME="${COMPOSE_PROJECT_NAME:-${POM_COMPOSE_PROJECT:-}}"
API_HEALTH_URL="${API_HEALTH_URL:-https://pommarket-api.pomvix.com/health}"
SUPERVISOR_ENV="${CAPTURE_SUPERVISOR_ENV:-$HOME/.config/pommarket/capture-supervisor.env}"

[[ -f "$BACKEND_IMAGE_ENV" ]] || fail "missing $BACKEND_IMAGE_ENV"
[[ -d "$POM_DEPLOY_ROOT" ]] || fail "missing deploy root $POM_DEPLOY_ROOT"
if [[ "$SKIP_BACKUP" == "1" ]]; then
  echo "production-remote-cutover: WARN SKIP_BACKUP=1 set by the deploy request" >&2
fi
if [[ "$SKIP_MIGRATE" == "1" ]]; then
  echo "production-remote-cutover: WARN SKIP_MIGRATE=1 set by the deploy request" >&2
fi

cd "$POM_DEPLOY_ROOT"

# shellcheck disable=SC1090
source "$BACKEND_IMAGE_ENV"
pom_cutover_check_release_identity
# The release manifest names every component's artifact; without it nothing is deployed.
[[ -n "${RELEASE_MANIFEST:-}" && -f "${RELEASE_MANIFEST}" ]] || fail "RELEASE_MANIFEST (release-manifest.json) is required"
REQUIRE_PUBLISHED=1 bash "${SCRIPT_DIR}/verify-release-manifest.sh" "$RELEASE_MANIFEST" "$BACKEND_IMAGE_ENV" \
  || fail "release manifest does not match backend-image.env"

EXPECTED_GIT_SHA_FULL="${EXPECTED_GIT_SHA_FULL:-${POM_GIT_SHA_FULL:-}}"
[[ "$EXPECTED_GIT_SHA_FULL" == "$POM_GIT_SHA_FULL" ]] \
  || fail "EXPECTED_GIT_SHA_FULL ${EXPECTED_GIT_SHA_FULL} != release POM_GIT_SHA_FULL ${POM_GIT_SHA_FULL}"
got_head="$(git rev-parse HEAD 2>/dev/null || true)"
if [[ "$got_head" != "$EXPECTED_GIT_SHA_FULL" ]]; then
  fail "deploy root at ${got_head:-unknown} expected release ${EXPECTED_GIT_SHA_FULL} (run sync-production-deploy-root.sh first)"
fi
echo "production-remote-cutover: deploy root commit ${EXPECTED_GIT_SHA_FULL}"

SNAP_ROOT="${POM_DEPLOY_SNAPSHOT_DIR:-$HOME/pom-deploy-snapshots}"
SNAP="${SNAP_ROOT}/$(date -u +%Y%m%dT%H%M%SZ)"
# A snapshot holds a full database dump and the release env: owner-only. Only the new
# directory is restricted (a missing root is created 0700 as well); existing snapshot
# directories and the rest of the disk are not touched. No process-wide umask: the deploy
# root checkout keeps its normal modes.
[[ -d "$SNAP_ROOT" ]] || mkdir -p -m 700 "$SNAP_ROOT"
mkdir -m 700 "$SNAP"
{
  echo "cutover_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "git_sha=${POM_GIT_SHA_FULL:-}"
  echo "image=${POM_BACKEND_IMAGE:-}"
  echo "config_digest=${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}"
  echo "manifest_digest=${POM_REGISTRY_MANIFEST_DIGEST:-}"
  echo "deploy_run_id=${DEPLOY_RUN_ID:-}"
  echo "deploy_mode=${DEPLOY_MODE:-manual}"
  echo "deploy_order_at=${DEPLOY_ORDER_AT:-}"
} >"$SNAP/release.txt"
# Release handoff files hold identity only (no credentials); kept for rollback by digest.
cp "$BACKEND_IMAGE_ENV" "$SNAP/backend-image.env"
if [[ -n "${RELEASE_MANIFEST:-}" && -f "${RELEASE_MANIFEST}" ]]; then
  cp "$RELEASE_MANIFEST" "$SNAP/release-manifest.json"
fi

# Phase bookkeeping: deployment-result.json is written on every exit from here on.
POM_CUTOVER_PHASE="preflight"
POM_CUTOVER_MUTATED=0
pom_cutover_write_result() {
  local rc="$1" status="failed"
  # The Coolify env copy holds credentials and is needed only while this cutover runs;
  # never leave it behind in the snapshot (the compose copy, without secrets, stays).
  if [[ -n "${COOLIFY_COMPOSE_DIR:-}" && "${COOLIFY_COMPOSE_DIR}" == "$SNAP"/* ]]; then
    rm -f "${COOLIFY_COMPOSE_DIR}/.env"
  fi
  if [[ "$rc" == "0" && "$POM_CUTOVER_PHASE" == "done" ]]; then
    status="success"
  elif [[ "$POM_CUTOVER_MUTATED" == "1" ]]; then
    # Some components may run the release and others not: never a success.
    status="degraded"
  fi
  python3 - "$SNAP/deployment-result.json" "$status" "$POM_CUTOVER_PHASE" "$POM_CUTOVER_MUTATED" \
    "${POM_GIT_SHA_FULL:-}" "${POM_BACKEND_IMAGE:-}" "${POM_REGISTRY_IMAGE:-}" \
    "${POM_REGISTRY_MANIFEST_DIGEST:-}" "${POM_BACKEND_IMAGE_CONFIG_DIGEST:-}" \
    "${POM_ADMIN_IMAGE:-}" "${POM_USER_IMAGE:-}" "${DEPLOY_RUN_ID:-}" "$SNAP" \
    "${POM_COOLIFY_ENV_SYNCED:-not_applicable}" <<'PY' || true
import json, os, sys
from datetime import datetime, timezone
(out, status, phase, mutated, sha, image, repo, manifest, config,
 admin_image, user_image, run_id, snap, coolify_synced) = sys.argv[1:15]
before = []
try:
    before = [l.strip() for l in open(os.path.join(snap, "containers-before.txt")) if l.strip()]
except OSError:
    pass
dump = os.path.join(snap, "pommarket.dump")
components = None
try:
    components = json.load(open(os.path.join(snap, "components.json")))
except (OSError, ValueError):
    pass
doc = {
    "schema": "pom-market-deployment-result/v2",
    "finished_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "status": status,
    "phase": phase,
    "running_services_changed": mutated == "1",
    "release": {
        "git_sha_full": sha,
        "image": image,
        "registry_repository": repo,
        "registry_manifest_digest": manifest,
        "config_digest": config,
    },
    "frontend_images": {"admin": admin_image, "user": user_image},
    # Every deploy updates every component; this is the verified table (null when the
    # deploy stopped before verification).
    "components": components,
    "coolify_env_synced": coolify_synced,
    "deploy_run_id": run_id,
    "containers_before": before,
    "backup": dump if os.path.exists(dump) else None,
}
with open(out, "w") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
PY
  if [[ "$status" == "success" ]]; then
    echo "production-remote-cutover: result success (snapshot $SNAP)"
  elif [[ "$POM_CUTOVER_PHASE" == "coolify-env-sync" ]]; then
    echo "production-remote-cutover: FAILED in phase coolify-env-sync: api/worker/historical-replay-worker run the release and passed post-deploy verification, but Coolify's stored env still names the previous image. Do NOT roll back and do NOT press Deploy/Redeploy in Coolify; set the release POM_* values in Coolify (see $SNAP/backend-image.env) or rerun coolify-env-sync.sh apply, then check it" >&2
  elif [[ "$POM_CUTOVER_MUTATED" == "1" ]]; then
    echo "production-remote-cutover: DEGRADED: failed in phase ${POM_CUTOVER_PHASE} after services were changed; some components may run the release and others not. See $SNAP/deployment-result.json (and components.json when verified). No automatic rollback: fix forward with the next push, or roll back explicitly with a manual deploy of an earlier release (docs/deployment/RELEASE_AND_DEPLOY.md)" >&2
  else
    echo "production-remote-cutover: FAILED in phase ${POM_CUTOVER_PHASE}; no running service was changed, the current release keeps running" >&2
  fi
}
trap 'pom_cutover_write_result $?' EXIT

command -v docker >/dev/null || fail "docker not found"

for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture|admin|user' || true); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >>"$SNAP/containers-before.txt"
done

# Container id + image of clob-capture ("" when absent), recorded before and after.
capture_identity() {
  local name
  name="$(docker ps -a --filter "label=com.docker.compose.project=${CAPTURE_PROJECT}" \
    --filter "label=com.docker.compose.service=clob-capture" --format '{{.Names}}' | head -n 1)"
  [[ -n "$name" ]] || return 0
  docker inspect "$name" --format '{{.Id}} {{.Image}}'
}
CAPTURE_BEFORE="$(capture_identity)"
echo "capture_before=${CAPTURE_BEFORE:-absent}" >>"$SNAP/release.txt"

merge_pom_env() {
  local src="$1" dst="$2"
  [[ -f "$dst" ]] || touch "$dst"
  python3 - "$src" "$dst" <<'PY'
import pathlib, sys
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

# Value of KEY in an env file ("" when absent). Used only for image names and digests.
env_file_value() {
  local file="$1" key="$2"
  [[ -f "$file" ]] || return 0
  { grep -E "^${key}=" "$file" || true; } | tail -n 1 | cut -d= -f2- | sed -E 's/^"(.*)"$/\1/; s/^'"'"'(.*)'"'"'$/\1/'
}

# Write KEY=VALUE pairs into one env file, replacing existing keys, keeping every other line.
set_env_keys() {
  local dst="$1"
  shift
  python3 - "$dst" "$@" <<'PY'
import pathlib, sys
dst = pathlib.Path(sys.argv[1])
updates = dict(arg.split("=", 1) for arg in sys.argv[2:])
lines = dst.read_text().splitlines() if dst.exists() else []
out, seen = [], set()
for line in lines:
    if "=" in line and not line.strip().startswith("#"):
        k = line.split("=", 1)[0]
        if k in updates:
            if k not in seen:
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

# Remove KEYs from one env file, keeping every other line.
unset_env_keys() {
  local dst="$1"
  shift
  [[ -f "$dst" ]] || return 0
  python3 - "$dst" "$@" <<'PY'
import pathlib, sys
dst = pathlib.Path(sys.argv[1])
drop = set(sys.argv[2:])
lines = dst.read_text().splitlines()
out = [l for l in lines if not ("=" in l and not l.strip().startswith("#") and l.split("=", 1)[0].strip() in drop)]
if out != lines:
    dst.write_text("\n".join(out).rstrip() + "\n")
PY
}
CAPTURE_PIN_KEYS=(POM_CAPTURE_IMAGE POM_CAPTURE_IMAGE_CONFIG_DIGEST POM_CAPTURE_REGISTRY_MANIFEST_DIGEST)

# ===================== PREFLIGHT (no running service is changed) =====================
echo "production-remote-cutover: preflight start"

REPO_ENV_FILE="$ENV_FILE"
[[ -f "$REPO_ENV_FILE" ]] || fail "preflight: missing repo env file ${REPO_ENV_FILE}"

# Capture pins (POM_CAPTURE_IMAGE*) written by deploys before the unified release are
# obsolete: capture runs POM_BACKEND_IMAGE. They are removed from the repo .env and the
# supervisor env when the release is applied.
STALE_CAPTURE_PIN="$(env_file_value "$REPO_ENV_FILE" POM_CAPTURE_IMAGE)"
echo "stale_capture_pin=${STALE_CAPTURE_PIN:-none}" >>"$SNAP/release.txt"
[[ -z "$STALE_CAPTURE_PIN" ]] || echo "production-remote-cutover: stale capture pin ${STALE_CAPTURE_PIN} will be removed; capture moves to the release"

if [[ -n "$COOLIFY_APP_UUID" ]]; then
  COOLIFY_COMPOSE_DIR="${COOLIFY_COMPOSE_DIR:-$SNAP/coolify-compose}"
  mkdir -p "$COOLIFY_COMPOSE_DIR"
  chmod 700 "$COOLIFY_COMPOSE_DIR"
  docker cp "coolify:/var/www/html/storage/app/applications/${COOLIFY_APP_UUID}/docker-compose.yaml" \
    "$COOLIFY_COMPOSE_DIR/docker-compose.yaml" || fail "preflight: cannot read Coolify compose for ${COOLIFY_APP_UUID}"
  docker cp "coolify:/var/www/html/storage/app/applications/${COOLIFY_APP_UUID}/.env" \
    "$COOLIFY_COMPOSE_DIR/.env" || fail "preflight: cannot read Coolify env for ${COOLIFY_APP_UUID}"
  chmod 600 "$COOLIFY_COMPOSE_DIR/.env"
  # Coolify's stored compose still carries build: blocks and the mutable pom-market-<app>:prod
  # frontend tags (the 2026-12-12 application). Patch the copy this cutover runs: the build
  # blocks are removed, admin/user use the release CI images, pull_policy is never. The
  # original file stays in the snapshot for audit and rollback.
  COMPOSE_FILE="$COOLIFY_COMPOSE_DIR/docker-compose.release.yaml"
  python3 "${SCRIPT_DIR}/release-compose-patch.py" \
    "$COOLIFY_COMPOSE_DIR/docker-compose.yaml" "$COMPOSE_FILE" \
    --app-uuid "$COOLIFY_APP_UUID" --market-domain "${POM_MARKET_DOMAIN:-}" --market-labels \
    || fail "preflight: cannot prepare the Coolify compose for the release"
  ENV_FILE="$COOLIFY_COMPOSE_DIR/.env"
  COMPOSE_PROJECT_NAME="${COMPOSE_PROJECT_NAME:-$COOLIFY_APP_UUID}"
  echo "production-remote-cutover: using Coolify compose project ${COMPOSE_PROJECT_NAME}"
  # Coolify regenerates its .env from its own database on every Deploy. The cutover must be
  # able to write the release there after the deploy; prove the API works before any change.
  COOLIFY_SYNC="${SCRIPT_DIR}/coolify-env-sync.sh"
  [[ -f "$COOLIFY_SYNC" ]] || COOLIFY_SYNC="scripts/deploy/coolify-env-sync.sh"
  [[ -f "$COOLIFY_SYNC" ]] || fail "preflight: coolify-env-sync.sh missing"
  COOLIFY_APP_UUID="$COOLIFY_APP_UUID" bash "$COOLIFY_SYNC" check "$BACKEND_IMAGE_ENV" \
    || fail "preflight: Coolify API check failed (COOLIFY_API_URL / COOLIFY_API_TOKEN_FILE in the host cutover env); without it a later Coolify Deploy could roll the backend back"
  COOLIFY_COMPOSE_SYNC="${SCRIPT_DIR}/coolify-compose-sync.sh"
  [[ -f "$COOLIFY_COMPOSE_SYNC" ]] || fail "preflight: coolify-compose-sync.sh missing"
  COOLIFY_APP_UUID="$COOLIFY_APP_UUID" bash "$COOLIFY_COMPOSE_SYNC" check "$BACKEND_IMAGE_ENV" \
    || fail "preflight: Coolify compose check failed"
  if [[ -n "${POM_MARKET_DOMAIN:-}" ]]; then
    COOLIFY_DOMAIN_SYNC="${SCRIPT_DIR}/coolify-domain-sync.sh"
    [[ -f "$COOLIFY_DOMAIN_SYNC" ]] || fail "preflight: coolify-domain-sync.sh missing"
    COOLIFY_APP_UUID="$COOLIFY_APP_UUID" POM_MARKET_DOMAIN="$POM_MARKET_DOMAIN" \
      bash "$COOLIFY_DOMAIN_SYNC" check || fail "preflight: Coolify domain check failed"
  fi
else
  # Without COOLIFY_APP_UUID nothing is written to Coolify. Refuse that when Coolify manages
  # the target compose project: its stored env would keep the previous image.
  managed="$(docker ps -a --filter label=coolify.managed=true \
    --filter "label=com.docker.compose.project=${COMPOSE_PROJECT_NAME:-ana3vk9g3iwfgwd9ydvxngan}" \
    --format '{{.Names}}' | head -n 1)"
  [[ -z "$managed" ]] || fail "preflight: compose project ${COMPOSE_PROJECT_NAME:-ana3vk9g3iwfgwd9ydvxngan} is managed by Coolify (${managed}); set COOLIFY_APP_UUID, COOLIFY_API_URL and COOLIFY_API_TOKEN_FILE in the host cutover env"
fi
[[ -f "$COMPOSE_FILE" ]] || fail "preflight: missing compose file ${COMPOSE_FILE}"

# Required env, names only. The backend containers get their env from ENV_FILE.
CHECK_ENV="${SCRIPT_DIR}/check-production-env.sh"
[[ -f "$CHECK_ENV" ]] || CHECK_ENV="scripts/deploy/check-production-env.sh"
supervisor_arg=()
if [[ -f "$SUPERVISOR_ENV" ]]; then
  supervisor_arg=("$SUPERVISOR_ENV")
fi
bash "$CHECK_ENV" "$ENV_FILE" "${supervisor_arg[@]}" \
  || fail "preflight: required environment incomplete in ${ENV_FILE} (names above; values are never printed)"

compose_backend() {
  local args=()
  if [[ -n "${COMPOSE_PROJECT_NAME:-}" ]]; then
    args+=(-p "$COMPOSE_PROJECT_NAME")
  fi
  args+=(-f "$COMPOSE_FILE" --env-file "$ENV_FILE")
  docker compose "${args[@]}" "$@"
}

compose_capture() {
  # Same env file as the capture supervisor (repo .env), so a cutover recreate and a
  # supervisor start create the same container.
  docker compose -p "$CAPTURE_PROJECT" -f "$CAPTURE_COMPOSE" --env-file "$REPO_ENV_FILE" "$@"
}

# The release's POM_* values are exported only into this subshell, so compose is validated
# against the new release before any env file is written.
with_release_env() {
  (
    set -a
    # shellcheck disable=SC1090
    source "$BACKEND_IMAGE_ENV"
    set +a
    "$@"
  )
}

# The compose model of the four backend services must name exactly the release image.
compose_err="$SNAP/compose-config.err"
backend_config_json="$(with_release_env compose_backend config --format json 2>"$compose_err")" || {
  sed 's/^/production-remote-cutover: compose: /' "$compose_err" >&2
  fail "preflight: docker compose config failed"
}
rm -f "$compose_err"
printf '%s' "$backend_config_json" | python3 -c '
import json, sys
want = sys.argv[1]
services = json.load(sys.stdin).get("services") or {}
bad = 0
for name in ("migrate", "api", "worker", "historical-replay-worker"):
    svc = services.get(name)
    if svc is None:
        print(f"production-remote-cutover: preflight: compose has no service {name}", file=sys.stderr)
        bad += 1
        continue
    if svc.get("image") != want:
        print(f"production-remote-cutover: preflight: {name} does not use the release image", file=sys.stderr)
        bad += 1
    if "build" in svc:
        print(f"production-remote-cutover: WARN {name} still declares build: (not used: up runs --no-build --pull never)", file=sys.stderr)
sys.exit(1 if bad else 0)
' "$POM_BACKEND_IMAGE" || fail "preflight: backend compose model does not match the release"
echo "production-remote-cutover: preflight compose OK (migrate api worker historical-replay-worker -> ${POM_BACKEND_IMAGE})"

# admin/user: the compose file of this release names ${POM_ADMIN_IMAGE}/${POM_USER_IMAGE}.
# Coolify's stored compose may still be the older one (build: + image pom-market-<app>:prod)
# until Coolify reloads the repository compose; then the release image is tagged with that
# local name before the recreate. Any other name is refused.
declare -A FRONTEND_COMPOSE_REF=()
for app in admin user; do
  up="${app^^}"
  want_var="POM_${up}_IMAGE"
  ref="$(printf '%s' "$backend_config_json" | python3 -c '
import json, sys
print(((json.load(sys.stdin).get("services") or {}).get(sys.argv[1]) or {}).get("image", ""))
' "$app")"
  if [[ "$ref" == "${!want_var}" ]]; then
    FRONTEND_COMPOSE_REF[$app]="$ref"
  elif [[ "$ref" == "pom-market-${app}:prod" ]]; then
    FRONTEND_COMPOSE_REF[$app]="$ref"
    echo "production-remote-cutover: WARN ${app}: stored compose still names ${ref}; the release image will be tagged as ${ref} (verification is by digest)" >&2
  else
    fail "preflight: compose service ${app} uses ${ref:-no image}, neither the release ${!want_var} nor pom-market-${app}:prod"
  fi
done

find_postgres() {
  local pg
  pg="$(docker ps --filter label=com.docker.compose.service=postgres \
    --filter "label=com.docker.compose.project=${COMPOSE_PROJECT_NAME:-ana3vk9g3iwfgwd9ydvxngan}" \
    --format '{{.Names}}' | head -n 1)"
  [[ -n "$pg" ]] || pg="$(docker ps --format '{{.Names}}' | grep -E '^postgres-ana3vk9g3iwfgwd9ydvxngan-' | head -n 1 || true)"
  printf '%s' "$pg"
}
PG_CONTAINER="$(find_postgres)"
[[ -n "$PG_CONTAINER" ]] || fail "preflight: postgres container not found"
docker exec "$PG_CONTAINER" pg_isready -U pommarket -d pommarket >/dev/null \
  || fail "preflight: postgres ${PG_CONTAINER} not ready"
if [[ "$SKIP_BACKUP" != "1" ]]; then
  db_bytes="$(docker exec "$PG_CONTAINER" psql -U pommarket -d pommarket -Atc 'select pg_database_size(current_database())' 2>/dev/null || true)"
  [[ "$db_bytes" =~ ^[0-9]+$ ]] || fail "preflight: cannot read the database size for backup sizing"
  free_kb="$(df -Pk "$SNAP" | awk 'NR==2 {print $4}')"
  [[ "$free_kb" =~ ^[0-9]+$ ]] || fail "preflight: cannot read free space at ${SNAP}"
  # pg_dump -Fc is compressed; requiring the uncompressed size free leaves a margin.
  if (( free_kb * 1024 <= db_bytes )); then
    fail "preflight: not enough space for a backup at ${SNAP} (database ${db_bytes} bytes, free $((free_kb * 1024)) bytes)"
  fi
fi
echo "production-remote-cutover: preflight postgres OK (${PG_CONTAINER})"

# The registry is a network dependency of preflight. Prove it is reachable before the first
# pull (a DNS or TLS failure then fails fast with a clear message, not after a long hang).
registry_probe() {
  local registry="$1" code
  getent hosts "$registry" >/dev/null 2>&1 \
    || fail "preflight: cannot resolve registry ${registry} (DNS/network)"
  code="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 20 "https://${registry}/v2/" 2>/dev/null || true)"
  case "$code" in
    200|401) ;;
    *) fail "preflight: registry ${registry} unreachable (HTTP ${code:-none})" ;;
  esac
  echo "production-remote-cutover: preflight registry OK (${registry}, HTTP ${code})"
}

# Bounded pull with a per-attempt timeout. A stalled registry connection must not abort a
# deploy that has changed nothing yet (2026-12-13: the admin pull stalled for minutes and the
# SSH session was reset). docker resumes completed layers on the next attempt.
pull_with_retry() {
  local ref="$1" attempt=1 max="${POM_PULL_ATTEMPTS:-4}" per_try="${POM_PULL_TIMEOUT_SEC:-900}" pause="${POM_PULL_RETRY_SLEEP_SEC:-20}"
  [[ "$max" =~ ^[0-9]+$ && "$max" -ge 1 ]] || max=4
  while (( attempt <= max )); do
    if timeout "$per_try" docker pull --platform "${POM_PULL_PLATFORM:-linux/amd64}" "$ref"; then
      return 0
    fi
    echo "production-remote-cutover: WARN pull attempt ${attempt}/${max} failed for ${ref}; retrying in ${pause}s" >&2
    attempt=$((attempt + 1))
    (( attempt > max )) || sleep "$pause"
    pause=$((pause * 2))
  done
  return 1
}

registry_probe "$(printf '%s' "$POM_REGISTRY_IMAGE" | cut -d/ -f1)"

# Pull by registry manifest digest (never by tag), then prove the image config digest.
pull_with_retry "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" || fail "preflight: image pull failed after retries"
docker tag "${POM_REGISTRY_IMAGE}@${POM_REGISTRY_MANIFEST_DIGEST}" "${POM_BACKEND_IMAGE}"
got="$(bash scripts/deploy/resolve-image-config-digest.sh "${POM_BACKEND_IMAGE}")"
if [[ "$got" != "${POM_BACKEND_IMAGE_CONFIG_DIGEST}" ]]; then
  fail "preflight: pulled image config $got != expected ${POM_BACKEND_IMAGE_CONFIG_DIGEST}"
fi
echo "production-remote-cutover: image pull OK ${POM_BACKEND_IMAGE} config=${got}"

image_revision() {
  docker image inspect "$1" --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}'
}
[[ "$(image_revision "$POM_BACKEND_IMAGE")" == "$POM_GIT_SHA_FULL" ]] \
  || fail "preflight: ${POM_BACKEND_IMAGE} revision label is not the release commit"
for app in admin user; do
  up="${app^^}"
  img_var="POM_${up}_IMAGE"; repo_var="POM_${up}_REGISTRY_IMAGE"
  man_var="POM_${up}_REGISTRY_MANIFEST_DIGEST"; cfg_var="POM_${up}_IMAGE_CONFIG_DIGEST"
  pull_with_retry "${!repo_var}@${!man_var}" \
    || fail "preflight: ${app} image pull failed after retries (is the GHCR package public?)"
  docker tag "${!repo_var}@${!man_var}" "${!img_var}"
  got="$(bash scripts/deploy/resolve-image-config-digest.sh "${!img_var}")"
  [[ "$got" == "${!cfg_var}" ]] || fail "preflight: ${app} image config $got != expected ${!cfg_var}"
  [[ "$(image_revision "${!img_var}")" == "$POM_GIT_SHA_FULL" ]] \
    || fail "preflight: ${!img_var} revision label is not the release commit"
  echo "production-remote-cutover: image pull OK ${!img_var} config=${got}"
done

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/capture-release-lib.sh"
pom_capture_preflight
echo "production-remote-cutover: preflight passed"

# ===================== APPLY (running services change from here on) =====================
POM_CUTOVER_PHASE="apply-env"
merge_pom_env "$BACKEND_IMAGE_ENV" "$REPO_ENV_FILE"
echo "production-remote-cutover: merged POM_* into $REPO_ENV_FILE"
unset_env_keys "$REPO_ENV_FILE" "${CAPTURE_PIN_KEYS[@]}"
if [[ "$ENV_FILE" != "$REPO_ENV_FILE" ]]; then
  merge_pom_env "$BACKEND_IMAGE_ENV" "$ENV_FILE"
  unset_env_keys "$ENV_FILE" "${CAPTURE_PIN_KEYS[@]}"
  echo "production-remote-cutover: merged POM_* into the Coolify compose env copy (stale capture pin removed)"
fi
if [[ -f "$SUPERVISOR_ENV" ]]; then
  merge_pom_env "$BACKEND_IMAGE_ENV" "$SUPERVISOR_ENV"
  unset_env_keys "$SUPERVISOR_ENV" "${CAPTURE_PIN_KEYS[@]}"
  echo "production-remote-cutover: merged POM_* into supervisor env"
fi

backup_postgres() {
  docker exec "$PG_CONTAINER" pg_dump -U pommarket -d pommarket -Fc --no-owner -f /tmp/pommarket-cutover.dump
  docker cp "$PG_CONTAINER:/tmp/pommarket-cutover.dump" "$SNAP/pommarket.dump"
  chmod 600 "$SNAP/pommarket.dump"
  docker exec "$PG_CONTAINER" rm -f /tmp/pommarket-cutover.dump
  docker run --rm -v "$SNAP:/backup:ro" postgres:16-alpine pg_restore -l /backup/pommarket.dump >/dev/null
  echo "production-remote-cutover: postgres backup $SNAP/pommarket.dump"
}

POM_CUTOVER_PHASE="backup"
if [[ "$SKIP_BACKUP" != "1" ]]; then
  backup_postgres
fi

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/compose-backend-recovery.sh"

POM_CUTOVER_PHASE="migrate"
if [[ "$SKIP_MIGRATE" != "1" ]]; then
  POM_CUTOVER_MUTATED=1
  run_migrate_with_recovery || fail "migrate failed"
  echo "production-remote-cutover: migrate OK"
fi

POM_CUTOVER_PHASE="recreate-backend"
POM_CUTOVER_MUTATED=1
recreate_backend_service api
recreate_backend_service worker
recreate_backend_service historical-replay-worker

POM_CUTOVER_PHASE="capture"
pom_capture_apply
echo "capture_after=$(capture_identity)" >>"$SNAP/release.txt"

POM_CUTOVER_PHASE="frontends"
for app in admin user; do
  img_var="POM_${app^^}_IMAGE"
  if [[ "${FRONTEND_COMPOSE_REF[$app]}" != "${!img_var}" ]]; then
    docker tag "${!img_var}" "${FRONTEND_COMPOSE_REF[$app]}"
  fi
  recreate_backend_service "$app"
done

for c in $(docker ps -a --format '{{.Names}}' | grep -E 'api|worker|migrate|clob-capture|admin|user' || true); do
  docker inspect "$c" --format '{{.Name}} image={{.Image}}' >>"$SNAP/containers-after.txt"
done

POM_CUTOVER_PHASE="verify"
export POM_COMPOSE_PROJECT="${COMPOSE_PROJECT_NAME:-}"
export CAPTURE_PROJECT
export API_HEALTH_URL
export ADMIN_HEALTH_URL="${ADMIN_HEALTH_URL:-https://pommarket-admin.pomvix.com/}"
export USER_HEALTH_URL="${USER_HEALTH_URL:-https://pommarket.pomvix.com/health}"
[[ -n "${POM_COMPOSE_PROJECT:-${COMPOSE_PROJECT_NAME:-}}" ]] \
  || fail "COMPOSE_PROJECT_NAME / POM_COMPOSE_PROJECT required for post-deploy verification"
BACKEND_IMAGE_ENV="$BACKEND_IMAGE_ENV" VERIFY_CAPTURE_DIGEST=1 \
  bash scripts/deploy/post-deploy-verify.sh "$BACKEND_IMAGE_ENV"
# The component table: every component's running commit and digest against the release.
set +e
BACKEND_IMAGE_ENV="$BACKEND_IMAGE_ENV" RELEASE_MANIFEST="$RELEASE_MANIFEST" \
  CAPTURE_SUPERVISOR_ENV="$SUPERVISOR_ENV" CAPTURE_SUPERVISOR_UNIT="$CAPTURE_SUPERVISOR_UNIT" \
  CAPTURE_SUPERVISOR_BIN="$CAPTURE_SUPERVISOR_BIN" SKIP_MIGRATE="$SKIP_MIGRATE" \
  VERIFY_OUT_JSON="$SNAP/components.json" \
  python3 "${SCRIPT_DIR}/verify-release-components.py" >"$SNAP/components.md"
verify_rc=$?
set -e
cat "$SNAP/components.md"
[[ "$verify_rc" == 0 ]] || fail "component verification failed (see $SNAP/components.md)"

POM_CUTOVER_PHASE="coolify-env-sync"
if [[ -n "$COOLIFY_APP_UUID" ]]; then
  POM_COOLIFY_ENV_SYNCED="failed"
  COOLIFY_APP_UUID="$COOLIFY_APP_UUID" bash "$COOLIFY_SYNC" apply "$BACKEND_IMAGE_ENV" \
    || fail "Coolify env sync failed"
  POM_COOLIFY_ENV_SYNCED="yes"
  echo "production-remote-cutover: Coolify stored env now names ${POM_BACKEND_IMAGE}, ${POM_ADMIN_IMAGE}, ${POM_USER_IMAGE}"

  # The Coolify API does not accept docker_compose_raw (only docker_compose_domains and
  # settings fields); rewriting the stored raw needs the application model (post-verify
  # `coolify-compose-sync.sh apply`) or the owner UI. The running fleet already uses the
  # patched copy of this cutover and Coolify auto-deploy is off, so this is not a release
  # blocker and is not attempted here.
  if [[ -n "${POM_MARKET_DOMAIN:-}" ]]; then
    COOLIFY_APP_UUID="$COOLIFY_APP_UUID" COOLIFY_DOMAIN_BACKUP_DIR="$SNAP" \
      POM_MARKET_DOMAIN="$POM_MARKET_DOMAIN" \
      bash "$COOLIFY_DOMAIN_SYNC" apply \
      || fail "Coolify domain sync failed"
  fi
fi

POM_CUTOVER_PHASE="done"
echo "production-remote-cutover: OK snapshot=$SNAP"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  # shellcheck disable=SC1091
  source "${SCRIPT_DIR}/production-deploy-lock-lib.sh"
  pom_deploy_lock_assert_held || fail "direct cutover requires with-production-deploy-lock.sh exec"
  production_remote_cutover_main
fi
