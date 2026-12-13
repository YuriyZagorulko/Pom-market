#!/usr/bin/env bash
# Read-only preflight for activating Capture V2 on the production capture host.
#
# Run it on the capture host from the deploy root BEFORE capture is recreated on a V2 image
# (docs/deployment/CAPTURE_V2_RELEASE.md, "Activating production recording"). It never
# starts, stops or recreates a container, never creates a directory or marker, and never
# writes a file. From the env file it reads only CAPTURE_V2_MAX_BYTES and POM_BACKEND_IMAGE;
# no other key is read and no value other than those two is printed.
#
# Usage: scripts/deploy/capture-v2-preflight.sh [ENV_FILE]   (default: ./.env)
# Exit 0 when every check passes (WARN lines allowed), 1 when any check FAILs.
#
# Checks
#   hdd      scripts/clob-capture-hdd-check.sh (UUID, ext4, mount point, marker)
#   budget   CAPTURE_V2_MAX_BYTES is a positive byte count and at most
#            CAPTURE_V2_MAX_BUDGET_PERCENT (default 80) % of the HDD size, so compaction
#            (needs source_bytes * 3 + 64 MiB free per batch) and other data keep headroom
#   space    the current V2 store plus free space can hold the budget (WARN otherwise)
#   v2dir    <mount>/market_capture/v2 exists and is owned by the capture user (65534), or
#            does not exist yet and its parent is writable by that user
#   image    POM_BACKEND_IMAGE is set (the caller's value wins: the deploy passes the release);
#            reports the image the running clob-capture container
#            uses and whether it differs (a recreate is then needed to record with V2)
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ENV_FILE="${1:-${ROOT}/.env}"
MOUNT="${CLOB_CAPTURE_HOST_MOUNT:-/mnt/pommarket-clob}"
DATA="${MOUNT}/market_capture"
V2="${DATA}/v2"
CAPTURE_UID="${CAPTURE_UID:-65534}"
MAX_PERCENT="${CAPTURE_V2_MAX_BUDGET_PERCENT:-80}"
CAPTURE_PROJECT="${CAPTURE_PROJECT:-pom-market-capture}"
HDD_CHECK="${CAPTURE_HDD_CHECK_SCRIPT:-${ROOT}/scripts/clob-capture-hdd-check.sh}"

failures=0
pass() { echo "PASS  $*"; }
warn() { echo "WARN  $*"; }
fail() { echo "FAIL  $*"; failures=$((failures + 1)); }

# One key from the env file, without sourcing it (the file also holds credentials).
env_value() {
  local key=$1
  if [[ -n "${!key:-}" ]]; then
    printf '%s' "${!key}"
    return 0
  fi
  [[ -r "$ENV_FILE" ]] || return 0
  grep -E "^${key}=" "$ENV_FILE" | tail -n 1 | cut -d= -f2- | sed -E 's/^"(.*)"$/\1/; s/^'"'"'(.*)'"'"'$/\1/'
}

human() { numfmt --to=iec --suffix=B "$1" 2>/dev/null || echo "${1}B"; }

# hdd
if [[ ! -x "$HDD_CHECK" && ! -r "$HDD_CHECK" ]]; then
  fail "hdd: check script not found: $HDD_CHECK"
elif out="$(sh "$HDD_CHECK" 2>&1)"; then
  pass "hdd: ${MOUNT} has the expected UUID, ext4 and marker"
else
  fail "hdd: ${out:-check failed}"
fi

# budget + space
budget="$(env_value CAPTURE_V2_MAX_BYTES)"
size=""
avail=""
if read -r size avail < <(df -B1 --output=size,avail "$MOUNT" 2>/dev/null | tail -n 1); then
  :
fi
if [[ -z "$budget" ]]; then
  fail "budget: CAPTURE_V2_MAX_BYTES is not set in ${ENV_FILE}; Capture V2 refuses to start on the HDD without it"
elif ! [[ "$budget" =~ ^[0-9]+$ ]] || (( budget == 0 )); then
  fail "budget: CAPTURE_V2_MAX_BYTES must be a positive byte count (got a non-numeric or zero value)"
elif [[ -z "$size" || ! "$size" =~ ^[0-9]+$ ]]; then
  fail "budget: cannot read the size of ${MOUNT}"
else
  limit=$(( size / 100 * MAX_PERCENT ))
  if (( budget > limit )); then
    fail "budget: $(human "$budget") is above ${MAX_PERCENT}% of the HDD ($(human "$limit") of $(human "$size"))"
  else
    pass "budget: $(human "$budget") (<= ${MAX_PERCENT}% of $(human "$size"))"
  fi
  used_v2=0
  if [[ -d "$V2" ]]; then
    used_v2="$(du -sB1 "$V2" 2>/dev/null | cut -f1)"
    used_v2="${used_v2:-0}"
  fi
  if [[ "$avail" =~ ^[0-9]+$ ]] && (( used_v2 + avail < budget )); then
    warn "space: V2 store $(human "$used_v2") + free $(human "$avail") is below the budget; other data on the HDD fills it first"
  else
    pass "space: V2 store $(human "$used_v2"), free $(human "${avail:-0}")"
  fi
fi

# v2dir
if [[ -d "$V2" ]]; then
  owner="$(stat -c %u "$V2" 2>/dev/null || echo "?")"
  if [[ "$owner" == "$CAPTURE_UID" ]]; then
    pass "v2dir: ${V2} exists, owner uid ${owner}"
  else
    fail "v2dir: ${V2} is owned by uid ${owner}, capture runs as ${CAPTURE_UID}"
  fi
elif [[ -d "$DATA" ]]; then
  owner="$(stat -c %u "$DATA" 2>/dev/null || echo "?")"
  mode="$(stat -c %a "$DATA" 2>/dev/null || echo "?")"
  if [[ "$owner" == "$CAPTURE_UID" ]]; then
    pass "v2dir: ${V2} does not exist yet; ${DATA} is owned by uid ${CAPTURE_UID} (it will create v2)"
  elif [[ "$mode" =~ [2367]$ ]]; then
    warn "v2dir: ${V2} does not exist yet; ${DATA} (uid ${owner}, mode ${mode}) is world-writable"
  else
    fail "v2dir: ${V2} does not exist and ${DATA} (uid ${owner}, mode ${mode}) is not writable by uid ${CAPTURE_UID}"
  fi
else
  fail "v2dir: ${DATA} does not exist"
fi

# image
# Capture runs POM_BACKEND_IMAGE, the same release as api/worker (there is no capture pin).
# The deploy passes the release in the environment before it is merged into the env file.
want="${POM_BACKEND_IMAGE:-}"
want_source="release (environment)"
if [[ -z "$want" ]]; then
  want="$(env_value POM_BACKEND_IMAGE)"
  want_source="POM_BACKEND_IMAGE in ${ENV_FILE}"
fi
if [[ -z "$want" ]]; then
  fail "image: POM_BACKEND_IMAGE is not set in ${ENV_FILE}"
else
  pass "image: capture image ${want} (${want_source})"
fi
if command -v docker >/dev/null 2>&1; then
  name="$(docker ps -a --filter "label=com.docker.compose.project=${CAPTURE_PROJECT}" \
    --filter "label=com.docker.compose.service=clob-capture" --format '{{.Names}}' | head -n 1)"
  if [[ -z "$name" ]]; then
    warn "image: no clob-capture container in project ${CAPTURE_PROJECT}"
  else
    state="$(docker inspect "$name" --format '{{.State.Status}}' 2>/dev/null)"
    running_image="$(docker inspect "$name" --format '{{.Config.Image}}' 2>/dev/null)"
    if [[ -n "$want" && "$running_image" != "$want" ]]; then
      warn "image: clob-capture (${state}) runs ${running_image}; it records with Capture V2 only after a recreate on ${want}"
    else
      pass "image: clob-capture (${state}) runs the release image"
    fi
  fi
else
  warn "image: docker CLI not available; running capture image not checked"
fi

if (( failures > 0 )); then
  echo "capture-v2-preflight: ${failures} check(s) failed; do not activate Capture V2"
  exit 1
fi
echo "capture-v2-preflight: OK"
