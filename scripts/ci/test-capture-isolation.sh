#!/usr/bin/env bash
# Regression test: a backend release must not recreate or re-image clob-capture by default,
# and post-deploy verification must not demand the release digest from a capture container
# the deploy deliberately left alone. Uses a fake `docker` on PATH; touches nothing real.
#
#   bash scripts/ci/test-capture-isolation.sh
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() {
  echo "test-capture-isolation: FAIL: $*" >&2
  exit 1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin"

# Fake docker: api/worker/replay-worker/migrate on the release image, capture on the old one.
cat >"$work/bin/docker" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
names="pom-api-1 pom-worker-1 pom-historical-replay-worker-1 pom-migrate-1 pom-market-capture-clob-capture-1"
case "$1" in
  ps)
    shift
    svc=""
    for arg in "$@"; do
      case "$arg" in label=com.docker.compose.service=*) svc="${arg#label=com.docker.compose.service=}" ;; esac
    done
    if [[ -z "$svc" ]]; then
      tr ' ' '\n' <<<"$names"
    else
      case "$svc" in
        api) echo pom-api-1 ;;
        worker) echo pom-worker-1 ;;
        historical-replay-worker) echo pom-historical-replay-worker-1 ;;
        migrate) echo pom-migrate-1 ;;
        clob-capture) echo pom-market-capture-clob-capture-1 ;;
      esac
    fi
    ;;
  inspect)
    name="$2"
    if [[ "$name" == *clob-capture* ]]; then echo "${FAKE_CAPTURE_IMAGE:-img-old}"; else echo "${FAKE_API_IMAGE:-img-new}"; fi
    ;;
  save)
    ref="$2"
    digest="$(printf '%s' "$ref" | sha256sum | cut -d' ' -f1)"
    python3 - "$digest" <<'PY'
import io, json, sys, tarfile
digest = sys.argv[1]
data = json.dumps([{"Config": f"blobs/sha256/{digest}"}]).encode()
buf = io.BytesIO()
with tarfile.open(fileobj=buf, mode="w") as tar:
    info = tarfile.TarInfo("manifest.json")
    info.size = len(data)
    tar.addfile(info, io.BytesIO(data))
sys.stdout.buffer.write(buf.getvalue())
PY
    ;;
  *) echo "fake docker: unexpected $*" >&2; exit 2 ;;
esac
FAKE
chmod 700 "$work/bin/docker"

new_digest="sha256:$(printf '%s' img-new | sha256sum | cut -d' ' -f1)"
printf 'POM_BACKEND_IMAGE_CONFIG_DIGEST=%s\n' "$new_digest" >"$work/backend-image.env"

run_fleet() {
  PATH="$work/bin:$PATH" POM_COMPOSE_PROJECT=pom CAPTURE_PROJECT=pom-market-capture \
    bash scripts/deploy/verify-backend-fleet-digest.sh "$work/backend-image.env"
}

# 1. Default (strict) check: capture on the old digest fails, as before.
if out="$(run_fleet 2>&1)"; then
  fail "strict fleet check passed with capture on the old digest: $out"
fi
grep -q "clob-capture" <<<"$out" || fail "strict failure did not name clob-capture: $out"

# 2. Capture not recreated: excluded, the rest of the fleet must still match.
out="$(FLEET_INCLUDE_CAPTURE=0 run_fleet 2>&1)" || fail "fleet check without capture failed: $out"
grep -q "clob-capture excluded" <<<"$out" || fail "capture exclusion not reported: $out"

# 3. Excluding capture never hides a stale api/worker.
if out="$(FLEET_INCLUDE_CAPTURE=0 FAKE_API_IMAGE=img-stale run_fleet 2>&1)"; then
  fail "stale api passed the fleet check: $out"
fi

# 4. Static release guards.
grep -q "CAPTURE_RECORDER" docker-compose.capture.yml \
  && fail "docker-compose.capture.yml sets CAPTURE_RECORDER (Capture V2 is the only recorder)"
grep -qE '"(rtds|data-api|polygon)"' docker-compose.capture.yml \
  && fail "docker-compose.capture.yml defines a retired V1 archive collector"
grep -q "run_drive" backend/src/bin/clob_capture.rs \
  && fail "pom-clob-capture contains the retired V1 recorder loop"
grep -q "RECREATE_CAPTURE=\"\${RECREATE_CAPTURE:-0}\"" scripts/deploy/production-remote-cutover.sh \
  || fail "production-remote-cutover.sh must default RECREATE_CAPTURE to 0"
grep -q "RECREATE_CAPTURE='\${RECREATE_CAPTURE:-0}'" scripts/deploy/ci-ssh-production-deploy.sh \
  || fail "ci-ssh-production-deploy.sh must default RECREATE_CAPTURE to 0"
grep -q 'export RECREATE_CAPTURE="${RECREATE_CAPTURE:-0}"' scripts/deploy/ci-remote-locked-cutover.sh \
  || fail "ci-remote-locked-cutover.sh must default RECREATE_CAPTURE to 0"
grep -q "MANUAL_RECREATE: \${{ inputs.recreate_capture && '1' || '0' }}" .github/workflows/production-deploy.yml \
  || fail "production-deploy.yml must take a manual RECREATE_CAPTURE from the recreate_capture input (default 0)"
grep -q "RECREATE_CAPTURE: \${{ steps.release.outputs.recreate_capture }}" .github/workflows/production-deploy.yml \
  || fail "production-deploy.yml must pass the resolved recreate_capture to the deploy"
grep -q "emit recreate_capture 0" scripts/deploy/resolve-deploy-request.sh \
  || fail "an automatic deploy must never recreate capture"
grep -q "'production-capture' || 'production-deploy'" .github/workflows/production-deploy.yml \
  || fail "a capture release must run in the production-capture environment (approval)"
grep -q 'image: ${POM_CAPTURE_IMAGE:-${POM_BACKEND_IMAGE:?' docker-compose.capture.yml \
  || fail "docker-compose.capture.yml must run the capture pin (POM_CAPTURE_IMAGE) when set"
grep -q 'CAPTURE_PIN_ACTION="pin-previous"' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must pin capture to its previous image on a backend deploy"
if grep -q "PRODUCTION_RECREATE_CAPTURE" .github/workflows/*.yml; then
  fail "a repository variable must not turn capture recreation on for every deploy"
fi
grep -q 'POM_CUTOVER_CALLER_ONLY=(RECREATE_CAPTURE SKIP_BACKUP SKIP_MIGRATE DEPLOY_MODE DEPLOY_ORDER_AT)' scripts/deploy/production-remote-cutover.sh \
  || fail "the host cutover env file must not be able to set RECREATE_CAPTURE"
grep -q 'VERIFY_CAPTURE_DIGEST="$RECREATE_CAPTURE"' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must scope the capture digest check to recreated capture"
grep -q 'clob-capture changed during a deploy that does not recreate it' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must prove capture was left untouched"

echo "test-capture-isolation: OK"
