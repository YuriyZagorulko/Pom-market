#!/usr/bin/env bash
# Regression test: Capture V2 is part of every release. The fleet check fails a capture
# container on another digest, and the static guards prove that no deploy path can skip or
# pin capture (no RECREATE_CAPTURE switch, no POM_CAPTURE_IMAGE pin). Capture V2 only: no V1
# recorder or collector. Uses a fake `docker` on PATH; touches nothing real.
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
# Every deploy updates capture: there is no switch anywhere in the deploy path.
if grep -rqE 'RECREATE_CAPTURE|recreate_capture|MANUAL_RECREATE' .github/workflows/production-deploy.yml \
  scripts/deploy/resolve-deploy-request.sh scripts/deploy/verify-deploy-authorization.sh \
  scripts/deploy/ci-remote-locked-cutover.sh; then
  fail "a capture switch is back in the deploy path"
fi
grep -q "RECREATE_CAPTURE=" scripts/deploy/ci-ssh-production-deploy.sh \
  && fail "ci-ssh-production-deploy.sh passes RECREATE_CAPTURE to the host"
grep -q 'unset RECREATE_CAPTURE' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must ignore a leftover RECREATE_CAPTURE"
grep -q '^pom_capture_apply$' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must always run the capture phase"
grep -q 'VERIFY_CAPTURE_DIGEST=1' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must always verify the capture digest"
grep -q 'verify-release-components.py' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must verify every component against the release"
# No capture pin: compose, supervisor, start script and preflight follow POM_BACKEND_IMAGE.
grep -q 'image: ${POM_BACKEND_IMAGE:?' docker-compose.capture.yml \
  || fail "docker-compose.capture.yml must run POM_BACKEND_IMAGE"
grep -q 'POM_CAPTURE_IMAGE' docker-compose.capture.yml \
  && fail "docker-compose.capture.yml still reads a capture pin"
grep -q 'CAPTURE_PIN_ACTION' scripts/deploy/production-remote-cutover.sh \
  && fail "cutover still pins capture"
grep -q 'unset_env_keys "$REPO_ENV_FILE" "${CAPTURE_PIN_KEYS\[@\]}"' scripts/deploy/production-remote-cutover.sh \
  || fail "cutover must remove stale capture pins from the repo .env"
grep -q 'env_assignment(&cfg.env_file, "POM_CAPTURE_IMAGE") {' backend/src/capture_supervisor/docker.rs \
  && fail "the supervisor still follows a capture pin"
grep -q 'env_image POM_CAPTURE_IMAGE' scripts/clob-capture-up.sh \
  && fail "clob-capture-up.sh still follows a capture pin"
if grep -q "PRODUCTION_RECREATE_CAPTURE" .github/workflows/*.yml; then
  fail "a repository variable must not control capture recreation"
fi
# The supervisor executable ships in the release image.
grep -q 'pom-capture-supervisor' docker/backend.Dockerfile \
  && grep -q 'pom-capture-supervisor' docker/backend-image-verify.sh \
  || fail "the backend image must contain pom-capture-supervisor"

echo "test-capture-isolation: OK"
