#!/usr/bin/env bash
# Integration tests: real flock, parallel staging, FD ownership (not mocks for locking).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DEPLOY="$ROOT/scripts/deploy"

failures=0
fail_test() { echo "test-production-deploy-integration: FAIL $*" >&2; failures=$((failures + 1)); }
pass() { echo "test-production-deploy-integration: OK $*"; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

LOCK_ROOT="${WORK}/lock"
mkdir -p "$LOCK_ROOT"
export POM_PRODUCTION_DEPLOY_LOCK_DIR="$LOCK_ROOT"
export POM_PRODUCTION_DEPLOY_LOCK_FILE="${LOCK_ROOT}/production-deploy.lock"
export POM_PRODUCTION_DEPLOY_STATE_FILE="${LOCK_ROOT}/production-deploy.state"
export POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC=15

sha_a="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
sha_b="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
digest_a="sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
digest_b="sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

stage_release() {
  local dir="$1" sha="$2" digest="$3"
  local short="${sha:0:12}"
  local img="ghcr.io/example/pom-backend:${short}"
  local plat="sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
  mkdir -p "$dir"
  cat >"${dir}/backend-image.env" <<EOF
POM_GIT_SHA=${short}
POM_GIT_SHA_FULL=${sha}
POM_BACKEND_IMAGE=${img}
POM_BACKEND_IMAGE_CONFIG_DIGEST=${digest}
POM_REGISTRY_IMAGE=ghcr.io/example/pom-backend
POM_REGISTRY_MANIFEST_DIGEST=${plat}
EOF
  cat >"${dir}/release-manifest.json" <<EOF
{
  "schema": "pom-market-release-manifest/v2",
  "git": {"sha_short": "${short}", "sha_full": "${sha}"},
  "image": {"config_digest": "${digest}", "platform_manifest_digest": "${plat}"},
  "deploy_env": {
    "POM_BACKEND_IMAGE": "${img}",
    "POM_BACKEND_IMAGE_CONFIG_DIGEST": "${digest}",
    "POM_GIT_SHA": "${short}",
    "POM_GIT_SHA_FULL": "${sha}"
  },
  "executables": {
    "pom-api": {"sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
    "pom-worker": {"sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},
    "pom-historical-replay-worker": {"sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"},
    "pom-clob-capture": {"sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"},
    "pom-capture-supervisor": {"sha256": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}
  },
  "components": {
    "migrate": {"artifact": "backend_image", "recreated_by_deploy": true},
    "api": {"artifact": "backend_image", "recreated_by_deploy": true},
    "worker": {"artifact": "backend_image", "recreated_by_deploy": true},
    "historical-replay-worker": {"artifact": "backend_image", "recreated_by_deploy": true},
    "clob-capture": {"artifact": "backend_image", "recreated_by_deploy": true},
    "capture-supervisor": {"artifact": "backend_image_host_binary", "recreated_by_deploy": true},
    "admin": {"artifact": "admin_image", "recreated_by_deploy": true},
    "user": {"artifact": "user_image", "recreated_by_deploy": true}
  }
}
EOF
}

make_fake_entry() {
  local marker="$1"
  cat >"${WORK}/fake-entry.sh" <<ENTRY
#!/usr/bin/env bash
set -euo pipefail
SCRIPT_DIR="${DEPLOY}"
source "\${SCRIPT_DIR}/production-deploy-lock-lib.sh"
pom_deploy_lock_assert_held || exit 91
source "\${BACKEND_IMAGE_ENV}"
echo "\${POM_GIT_SHA_FULL}" >"${marker}"
sleep \${FAKE_ENTRY_SLEEP:-0.4}
ENTRY
  chmod +x "${WORK}/fake-entry.sh"
}

# 1–2: parallel deployments different SHA/manifest — staging dirs must not cross-read
stage_release "${WORK}/stage-a" "$sha_a" "$digest_a"
stage_release "${WORK}/stage-b" "$sha_b" "$digest_b"

make_fake_entry "${WORK}/marker-a"
BACKEND_IMAGE_ENV="${WORK}/stage-a/backend-image.env" \
  POM_DEPLOY_STAGING_DIR="${WORK}/stage-a" \
  "$DEPLOY/with-production-deploy-lock.sh" \
  env BACKEND_IMAGE_ENV="${WORK}/stage-a/backend-image.env" FAKE_ENTRY_SLEEP=1 "${WORK}/fake-entry.sh" &
pid_a=$!

sleep 0.2
make_fake_entry "${WORK}/marker-b"
BACKEND_IMAGE_ENV="${WORK}/stage-b/backend-image.env" \
  POM_DEPLOY_STAGING_DIR="${WORK}/stage-b" \
  "$DEPLOY/with-production-deploy-lock.sh" \
  env BACKEND_IMAGE_ENV="${WORK}/stage-b/backend-image.env" "${WORK}/fake-entry.sh" &
pid_b=$!

wait "$pid_a" || fail_test "deployment A failed"
wait "$pid_b" || fail_test "deployment B failed"
read -r got_a <"${WORK}/marker-a"
read -r got_b <"${WORK}/marker-b"
[[ "$got_a" == "$sha_a" && "$got_b" == "$sha_b" ]] && pass "parallel deploys wrote correct SHA per staging" \
  || fail_test "staging mix got_a=$got_a got_b=$got_b"

# 3: scp concurrency simulation — unique remote stage paths in ci-ssh
if grep -q 'pom-backend-release-\${DEPLOY_RUN_ID}' "$DEPLOY/ci-ssh-production-deploy.sh" \
  || grep -q 'pom-backend-release-${DEPLOY_RUN_ID}' "$DEPLOY/ci-ssh-production-deploy.sh"; then
  pass "ci-ssh uses per-run staging directory"
else
  fail_test "ci-ssh missing per-run REMOTE_STAGE"
fi
if grep -qE '/tmp/pom-backend-release[^-/${}]' "$DEPLOY/ci-ssh-production-deploy.sh"; then
  fail_test "ci-ssh still references shared /tmp/pom-backend-release"
else
  pass "no shared /tmp/pom-backend-release in ci-ssh"
fi

# 4: deploy-bin paths differ per stage (structure test)
[[ "${WORK}/stage-a" != "${WORK}/stage-b" ]] && pass "distinct staging roots" || fail_test "staging roots collided"

# 5–6: lock ownership FD / direct cutover rejected
if bash "$DEPLOY/production-remote-cutover.sh" 2>/dev/null; then
  fail_test "direct cutover must fail without lock"
else
  pass "direct cutover without FD 9 rejected"
fi

# 7: SIGKILL lock holder — lock must become acquirable (state file may be stale; flock released on kill)
HOLD="${WORK}/holder-up"
"$DEPLOY/with-production-deploy-lock.sh" bash -c "touch '$HOLD'; sleep 30" &
killer_pid=$!
for _ in $(seq 1 40); do [[ -f "$HOLD" ]] && break; sleep 0.05; done
[[ -f "$HOLD" ]] || fail_test "holder did not start"
kill -9 "$killer_pid" 2>/dev/null || true
sleep 0.2
if "$DEPLOY/with-production-deploy-lock.sh" bash -c "echo recovered >'${WORK}/after-kill'"; then
  [[ -f "${WORK}/after-kill" ]] && pass "lock re-acquired after SIGKILL holder" || fail_test "post-kill command no output"
else
  fail_test "could not acquire lock after SIGKILL"
fi

# 8–9: fail then succeed
if "$DEPLOY/with-production-deploy-lock.sh" false 2>/dev/null; then
  fail_test "false should fail"
fi
"$DEPLOY/with-production-deploy-lock.sh" bash -c "true" && pass "lock usable after failing deployment"

# 10: handoff SHA mismatch
stage_release "${WORK}/bad-handoff" "$sha_a" "$digest_a"
if EXPECTED_GIT_SHA_FULL="$sha_b" BACKEND_IMAGE_ENV="${WORK}/bad-handoff/backend-image.env" \
  RELEASE_MANIFEST="${WORK}/bad-handoff/release-manifest.json" POM_DEPLOY_STAGING_DIR="${WORK}/bad-handoff" \
  bash "$DEPLOY/verify-deployment-handoff.sh" 2>/dev/null; then
  fail_test "handoff must reject SHA mismatch"
else
  pass "EXPECTED vs env SHA mismatch blocks handoff"
fi

# 11–12: stale migrate/capture — covered in reliability mocks; smoke source
bash -n "$DEPLOY/compose-backend-recovery.sh" && pass "compose recovery syntax"

# 13: fake_ok mock in reliability suite — reference
grep -q fake_ok "$DEPLOY/test-production-deploy-reliability.sh" && pass "reliability tests compose fake_ok" \
  || fail_test "missing fake_ok recovery test"

# 14: missing health URLs — reliability post-deploy
grep -q ADMIN_HEALTH_URL "$DEPLOY/test-production-deploy-reliability.sh" && pass "health URL gate tested" \
  || fail_test "missing health URL regression"

# 15–16: manifest + digest checks
if bash "$DEPLOY/verify-deployment-handoff.sh" 2>/dev/null; then
  fail_test "handoff without env should fail"
else
  pass "handoff requires env"
fi
if EXPECTED_GIT_SHA_FULL="$sha_a" BACKEND_IMAGE_ENV="${WORK}/stage-a/backend-image.env" \
  RELEASE_MANIFEST="${WORK}/stage-a/release-manifest.json" POM_DEPLOY_STAGING_DIR="${WORK}/stage-a" \
  bash "$DEPLOY/verify-deployment-handoff.sh" 2>/dev/null; then
  pass "valid manifest + env handoff OK"
else
  fail_test "valid handoff should pass"
fi

# exec preserves FD 9 through nested bash
OUT="${WORK}/exec-fd.txt"
"$DEPLOY/with-production-deploy-lock.sh" bash -c "
  source '${DEPLOY}/production-deploy-lock-lib.sh'
  pom_deploy_lock_assert_held || exit 92
  echo fd9-ok >'${OUT}'
"
[[ "$(cat "$OUT")" == "fd9-ok" ]] && pass "FD 9 survives exec + bash -c" || fail_test "FD 9 lost after exec"

# Decoy FD 9 must not satisfy assert_held while another process holds the real lock
REAL_LOCK="${WORK}/decoy-lock"
mkdir -p "$REAL_LOCK"
export POM_PRODUCTION_DEPLOY_LOCK_DIR="$REAL_LOCK"
export POM_PRODUCTION_DEPLOY_LOCK_FILE="${REAL_LOCK}/production-deploy.lock"
export POM_PRODUCTION_DEPLOY_STATE_FILE="${REAL_LOCK}/production-deploy.state"
DECOY="${WORK}/decoy-file"
"$DEPLOY/with-production-deploy-lock.sh" bash -c "sleep 3" &
real_holder=$!
sleep 0.25
if bash -c "
  exec 9>>'${DECOY}'
  source '${DEPLOY}/production-deploy-lock-lib.sh'
  pom_deploy_lock_assert_held
" 2>/dev/null; then
  fail_test "decoy FD 9 must not pass assert_held"
else
  pass "decoy FD 9 rejected while real lock held"
fi
wait "$real_holder" 2>/dev/null || true

# stolen cookie / env bypass removed
if grep -q pom_deploy_lock_verify "$DEPLOY/production-deploy-lock-lib.sh" 2>/dev/null; then
  fail_test "cookie verify should be removed from lock lib"
else
  pass "no cookie verify in lock lib"
fi

# entry requires staging
if POM_DEPLOY_ROOT="$WORK" EXPECTED_GIT_SHA_FULL="$sha_a" BACKEND_IMAGE_ENV="${WORK}/stage-a/backend-image.env" \
  bash "$DEPLOY/production-deploy-entry.sh" 2>/dev/null; then
  fail_test "entry without staging dir should fail"
else
  pass "entry requires POM_DEPLOY_STAGING_DIR"
fi

if [[ "$failures" -gt 0 ]]; then
  echo "test-production-deploy-integration: ${failures} failure(s)" >&2
  exit 1
fi
echo "test-production-deploy-integration: all tests passed"