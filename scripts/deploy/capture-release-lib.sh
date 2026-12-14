#!/usr/bin/env bash
# Capture + capture supervisor steps of production-remote-cutover.sh (sourced, not executed).
#
# Every deploy moves capture and its host supervisor to the release, the same as api/worker:
#   preflight (no change): the supervisor unit runs CAPTURE_SUPERVISOR_BIN; the release's
#     pom-capture-supervisor is copied out of the pulled release image into the snapshot and
#     must match the sha256 in the release manifest and load on this host (ldd); the
#     supervisor answers /health and /status and capture's desired state is running.
#   apply, in this order:
#     1. install the release supervisor binary (atomic rename; the previous one is kept as
#        <bin>.prev and in the snapshot). The running process is not touched yet.
#     2. stop the supervisor (systemd), so its 30 s reconcile cannot start or stop capture
#        while capture is recreated.
#     3. recreate clob-capture on the release image (compose up --force-recreate: SIGTERM,
#        stop_grace_period 20 s, then start). The V2 store on the HDD is only reopened.
#     4. start the supervisor (now the release binary) and wait until /health is ok and
#        /status shows capture running on the release image without digest_mismatch.
# There is no automatic rollback: a failure leaves the state recorded in deployment-result.json
# (status degraded) for an operator. Nothing here deletes capture data.
#
# Needs from the cutover: SNAP, POM_BACKEND_IMAGE, POM_BACKEND_IMAGE_CONFIG_DIGEST,
# POM_REGISTRY_MANIFEST_DIGEST, RELEASE_MANIFEST, SUPERVISOR_ENV, SCRIPT_DIR, fail(),
# compose_capture(), recreate_compose_service().

CAPTURE_SUPERVISOR_UNIT="${CAPTURE_SUPERVISOR_UNIT:-pom-capture-supervisor}"
CAPTURE_SUPERVISOR_BIN="${CAPTURE_SUPERVISOR_BIN:-$HOME/.local/bin/pom-capture-supervisor}"
CAPTURE_SUPERVISOR_WAIT_SEC="${CAPTURE_SUPERVISOR_WAIT_SEC:-180}"
SYSTEMCTL_BIN="${SYSTEMCTL_BIN:-systemctl}"
# systemctl --user over a non-interactive SSH session needs the user's runtime dir.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"

pom_sup_systemctl() { "$SYSTEMCTL_BIN" --user "$@"; }

pom_sup_status_json() {
  python3 "${SCRIPT_DIR}/supervisor-status.py" "$SUPERVISOR_ENV" "$1"
}

# Prints the field of /status that the deploy needs, as "key=value" lines.
pom_sup_status_fields() {
  pom_sup_status_json status | python3 -c '
import json, sys
d = json.load(sys.stdin)
bi = d.get("backend_image") or {}
c = d.get("container")
# The supervisor returns "container" as the string state ("running") in current builds;
# older builds returned an object. Accept both shapes.
if isinstance(c, dict):
    running = c.get("running", c.get("state") == "running")
else:
    running = c == "running"
print("desired=" + str((d.get("supervisor") or {}).get("desired")))
print("expected_image=" + str(bi.get("expected_image")))
print("running_image=" + str(bi.get("running_container_image")))
print("digest_mismatch=" + str(bi.get("digest_mismatch")).lower())
print("container_running=" + str(bool(running)).lower())
'
}

pom_sup_release_sha256() {
  python3 -c '
import json, sys
exe = (json.load(open(sys.argv[1])).get("executables") or {}).get("pom-capture-supervisor") or {}
print(exe.get("sha256", ""))
' "$RELEASE_MANIFEST"
}

pom_capture_preflight() {
  [[ -n "${RELEASE_MANIFEST:-}" && -f "$RELEASE_MANIFEST" ]] || fail "preflight: release manifest required (capture supervisor identity)"
  [[ -f "$SUPERVISOR_ENV" ]] || fail "preflight: capture supervisor env ${SUPERVISOR_ENV} missing"
  [[ -f "$CAPTURE_COMPOSE" ]] || fail "preflight: ${CAPTURE_COMPOSE} is missing"

  # The capture compose must resolve to the release image (after the env merge).
  local capture_image
  capture_image="$(with_release_env compose_capture config --format json \
    | python3 -c 'import json,sys; print((json.load(sys.stdin).get("services") or {}).get("clob-capture",{}).get("image",""))')" \
    || fail "preflight: capture compose config failed"
  [[ "$capture_image" == "$POM_BACKEND_IMAGE" ]] \
    || fail "preflight: capture compose resolves to ${capture_image:-nothing}, not the release ${POM_BACKEND_IMAGE}"
  if [[ -f scripts/deploy/capture-v2-preflight.sh ]]; then
    bash scripts/deploy/capture-v2-preflight.sh "$REPO_ENV_FILE" || fail "preflight: capture preflight failed"
  fi

  # The unit must run the binary this deploy replaces.
  local exec_start
  exec_start="$(pom_sup_systemctl show "$CAPTURE_SUPERVISOR_UNIT" -p ExecStart 2>/dev/null || true)"
  [[ "$exec_start" == *"path=${CAPTURE_SUPERVISOR_BIN} "* ]] \
    || fail "preflight: systemd user unit ${CAPTURE_SUPERVISOR_UNIT} does not run ${CAPTURE_SUPERVISOR_BIN} (set CAPTURE_SUPERVISOR_BIN / CAPTURE_SUPERVISOR_UNIT in the host cutover env)"

  # The release supervisor comes out of the release image, verified against the manifest.
  POM_SUP_RELEASE_SHA="$(pom_sup_release_sha256)"
  [[ "$POM_SUP_RELEASE_SHA" =~ ^[0-9a-f]{64}$ ]] || fail "preflight: release manifest has no pom-capture-supervisor sha256"
  POM_SUP_NEW="$SNAP/pom-capture-supervisor.release"
  local cid
  cid="$(docker create "$POM_BACKEND_IMAGE")" || fail "preflight: cannot create a container from the release image"
  docker cp "${cid}:/usr/local/bin/pom-capture-supervisor" "$POM_SUP_NEW" >/dev/null \
    || { docker rm -f "$cid" >/dev/null 2>&1 || true; fail "preflight: release image has no pom-capture-supervisor"; }
  docker rm -f "$cid" >/dev/null 2>&1 || true
  local got
  got="$(sha256sum "$POM_SUP_NEW" | awk '{print $1}')"
  [[ "$got" == "$POM_SUP_RELEASE_SHA" ]] \
    || fail "preflight: pom-capture-supervisor from the image (${got}) != release manifest (${POM_SUP_RELEASE_SHA})"
  chmod 0755 "$POM_SUP_NEW"
  local ldd_out
  ldd_out="$(ldd "$POM_SUP_NEW" 2>&1 || true)"
  if grep -q "not found" <<<"$ldd_out"; then
    fail "preflight: the release pom-capture-supervisor does not load on this host (missing libraries or glibc version)"
  fi

  # The supervisor must be up and capture must be meant to run: the deploy stops and starts
  # both, and must not start a capture that an operator stopped on purpose.
  pom_sup_status_json health >/dev/null || fail "preflight: capture supervisor /health unreachable"
  local fields
  fields="$(pom_sup_status_fields)" || fail "preflight: capture supervisor /status unreachable (token in ${SUPERVISOR_ENV})"
  grep -qx "desired=running" <<<"$fields" \
    || fail "preflight: capture desired state is not running ($(grep '^desired=' <<<"$fields")); start capture through the supervisor first, or wait until the planned capture stop is over"
  echo "production-remote-cutover: preflight capture OK (supervisor ${CAPTURE_SUPERVISOR_UNIT}, release supervisor sha256 ${POM_SUP_RELEASE_SHA})"
}

pom_supervisor_install() {
  local dir
  dir="$(dirname "$CAPTURE_SUPERVISOR_BIN")"
  mkdir -p "$dir"
  if [[ -f "$CAPTURE_SUPERVISOR_BIN" ]]; then
    cp -p "$CAPTURE_SUPERVISOR_BIN" "$SNAP/pom-capture-supervisor.previous"
    cp -p "$CAPTURE_SUPERVISOR_BIN" "${CAPTURE_SUPERVISOR_BIN}.prev"
  fi
  install -m 0755 "$POM_SUP_NEW" "${CAPTURE_SUPERVISOR_BIN}.new"
  mv -f "${CAPTURE_SUPERVISOR_BIN}.new" "$CAPTURE_SUPERVISOR_BIN"
  [[ "$(sha256sum "$CAPTURE_SUPERVISOR_BIN" | awk '{print $1}')" == "$POM_SUP_RELEASE_SHA" ]] \
    || fail "installed supervisor binary does not match the release"
  echo "production-remote-cutover: installed release supervisor at ${CAPTURE_SUPERVISOR_BIN} (previous kept as ${CAPTURE_SUPERVISOR_BIN}.prev)"
}

pom_supervisor_wait_ready() {
  local deadline=$((SECONDS + CAPTURE_SUPERVISOR_WAIT_SEC)) fields=""
  while (( SECONDS < deadline )); do
    if pom_sup_status_json health >/dev/null 2>&1 && fields="$(pom_sup_status_fields 2>/dev/null)"; then
      if grep -qx "desired=running" <<<"$fields" \
        && grep -qx "expected_image=${POM_BACKEND_IMAGE}" <<<"$fields" \
        && grep -qx "digest_mismatch=false" <<<"$fields" \
        && grep -qxE "running_image=(${POM_BACKEND_IMAGE_CONFIG_DIGEST}|${POM_REGISTRY_MANIFEST_DIGEST})" <<<"$fields"; then
        echo "production-remote-cutover: capture supervisor ready; capture runs the release"
        return 0
      fi
    fi
    sleep "${CAPTURE_SUPERVISOR_POLL_SEC:-5}"
  done
  echo "production-remote-cutover: capture supervisor last /status: $(tr '\n' ' ' <<<"$fields")" >&2
  return 1
}

# Steps 1-4 above. Requires preflight to have run in this process.
pom_capture_apply() {
  [[ -n "${POM_SUP_NEW:-}" && -f "$POM_SUP_NEW" ]] || fail "capture apply without preflight"
  pom_supervisor_install
  pom_sup_systemctl stop "$CAPTURE_SUPERVISOR_UNIT" || fail "cannot stop ${CAPTURE_SUPERVISOR_UNIT}"
  echo "production-remote-cutover: capture supervisor stopped for the capture recreate"
  if ! recreate_compose_service compose_capture clob-capture; then
    # Start the supervisor anyway: it is desired running and reconciles capture itself.
    pom_sup_systemctl start "$CAPTURE_SUPERVISOR_UNIT" || true
    fail "clob-capture recreate failed"
  fi
  pom_sup_systemctl start "$CAPTURE_SUPERVISOR_UNIT" || fail "cannot start ${CAPTURE_SUPERVISOR_UNIT}"
  pom_supervisor_wait_ready || fail "capture supervisor did not report capture on the release within ${CAPTURE_SUPERVISOR_WAIT_SEC}s"
}
