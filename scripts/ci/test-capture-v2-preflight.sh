#!/usr/bin/env bash
# Tests for scripts/deploy/capture-v2-preflight.sh with a fake mount, findmnt and docker.
# Temp directories only; nothing outside them is read or written, no real container is queried.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
script="${root}/scripts/deploy/capture-v2-preflight.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

uuid=11111111-2222-3333-4444-555555555555
mnt="${work}/mnt"
mkdir -p "${mnt}/market_capture/v2" "${work}/bin"
touch "${mnt}/market_capture/.pommarket_hdd_mounted"
# The HDD check requires the capture directory to be writable by uid 65534.
chmod 777 "${mnt}/market_capture"

cat >"${work}/bin/findmnt" <<EOF
#!/bin/sh
# Every target is on the fake HDD.
case "\$*" in
  *UUID,FSTYPE,SOURCE,TARGET*) echo "${uuid} ext4 /dev/fake ${mnt}" ;;
  *) echo "${uuid} /dev/fake ${mnt}" ;;
esac
EOF
cat >"${work}/bin/docker" <<'EOF'
#!/bin/sh
case "$1" in
  ps) echo pom-market-capture-clob-capture-1 ;;
  inspect)
    case "$*" in
      *State.Status*) echo running ;;
      *Config.Image*) echo "${FAKE_RUNNING_IMAGE:-ghcr.io/x/pom-market-backend:old}" ;;
    esac ;;
  *) echo "unexpected docker $*" >&2; exit 99 ;;
esac
EOF
chmod 700 "${work}/bin/findmnt" "${work}/bin/docker"

fails=0
check() {
  local name=$1 want_rc=$2 want_text=$3 out rc
  shift 3
  set +e
  out=$(env PATH="${work}/bin:${PATH}" CLOB_CAPTURE_HOST_MOUNT="$mnt" CLOB_CAPTURE_DISK_UUID="$uuid" \
    CAPTURE_UID="$(id -u)" "$@" bash "$script" "${work}/env" 2>&1)
  rc=$?
  set -e
  if [[ "$rc" != "$want_rc" ]] || ! grep -qF -- "$want_text" <<<"$out"; then
    echo "FAIL ${name}: rc=${rc} (want ${want_rc}), expected text: ${want_text}" >&2
    echo "$out" >&2
    fails=$((fails + 1))
  else
    echo "ok   ${name}"
  fi
  if grep -qF "not-a-real-secret-value" <<<"$out"; then
    echo "FAIL ${name}: a value of another env key was printed" >&2
    fails=$((fails + 1))
  fi
}

write_env() {
  {
    echo "JWT_SECRET=not-a-real-secret-value"
    echo "POM_BACKEND_IMAGE=ghcr.io/x/pom-market-backend:new"
    [[ -n "${1:-}" ]] && echo "CAPTURE_V2_MAX_BYTES=$1"
    true
  } >"${work}/env"
}

write_env 1048576
check "all checks pass" 0 "capture-v2-preflight: OK"
check "older capture image is reported, not failed" 0 "records with Capture V2 only after a recreate"
check "capture already on the release image" 0 "runs the release image" \
  FAKE_RUNNING_IMAGE=ghcr.io/x/pom-market-backend:new

write_env ""
check "missing budget fails" 1 "CAPTURE_V2_MAX_BYTES is not set"

write_env 0
check "zero budget fails" 1 "must be a positive byte count"

write_env 12GB
check "non-numeric budget fails" 1 "must be a positive byte count"

write_env 999999999999999999
check "budget above the disk share fails" 1 "is above 80% of the HDD"

write_env 1048576
check "wrong owner of the v2 directory fails" 1 "capture runs as" CAPTURE_UID=4242

rm -f "${mnt}/market_capture/.pommarket_hdd_mounted"
check "missing HDD marker fails" 1 "host marker is missing"
touch "${mnt}/market_capture/.pommarket_hdd_mounted"

if (( fails > 0 )); then
  echo "test-capture-v2-preflight: ${fails} failure(s)" >&2
  exit 1
fi
echo "test-capture-v2-preflight: OK"
