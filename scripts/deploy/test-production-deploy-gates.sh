#!/usr/bin/env bash
# Regression tests for the production release/deploy gates. No network, no real docker:
# every docker call goes to a fake on PATH that records what it was asked to do.
#
#   A. workflows: publishing never deploys; deploy is manual and needs a confirmed SHA
#   B. verify-deploy-authorization.sh and verify-release-manifest.sh REQUIRE_PUBLISHED
#   C. check-production-env.sh (names only, never values)
#   D. validate-backend-image-compose.sh refuses build: / pull_policy on backend services
#   E. push-backend-image.sh tag immutability
#   F. production-remote-cutover.sh: host env cannot turn on capture/skip flags, preflight
#      fails before anything running changes, success path order, deployment-result.json
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DEPLOY="${ROOT}/scripts/deploy"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

failures=0
fail_test() {
  echo "test-production-deploy-gates: FAIL $*" >&2
  failures=$((failures + 1))
}
pass() {
  echo "test-production-deploy-gates: OK $*"
}
expect_ok() {
  local label="$1"
  shift
  if "$@" >"$WORK/last.out" 2>&1; then pass "$label"; else fail_test "$label"; sed 's/^/    /' "$WORK/last.out" >&2; fi
}
expect_fail() {
  local label="$1"
  shift
  if "$@" >"$WORK/last.out" 2>&1; then fail_test "$label (unexpectedly passed)"; sed 's/^/    /' "$WORK/last.out" >&2; else pass "$label"; fi
}

SHA_FULL="0123456789abcdef0123456789abcdef01234567"
SHA_SHORT="${SHA_FULL:0:12}"
CONFIG="sha256:$(printf 'c%.0s' {1..64})"
MANIFEST_DIGEST="sha256:$(printf 'e%.0s' {1..64})"
OTHER_CONFIG="sha256:$(printf 'd%.0s' {1..64})"
REPO_IMAGE="ghcr.io/example/pom-market-backend"
SECRET_MARKER="TEST-ONLY-NOT-A-SECRET-7f3a"

# ---------------------------------------------------------------- A. workflows
python3 - "$ROOT/.github/workflows/backend-image.yml" "$ROOT/.github/workflows/production-deploy.yml" <<'PY' \
  && pass "workflow gates: publish never deploys; deploy is manual + confirmed" \
  || fail_test "workflow gates"
import re
import sys

try:
    import yaml  # type: ignore
except ImportError:
    yaml = None

backend_text = open(sys.argv[1]).read()
deploy_text = open(sys.argv[2]).read()
errors = []

if "ci-ssh-production-deploy" in backend_text:
    errors.append("backend-image.yml must not run the SSH deploy")
if re.search(r"^\s+environment:\s*production-deploy\s*$", backend_text, re.M):
    errors.append("backend-image.yml must not use the production-deploy environment")
if re.search(r"^  deploy-production:", backend_text, re.M):
    errors.append("backend-image.yml must not define a deploy-production job")

if yaml is not None:
    deploy = yaml.safe_load(deploy_text)
    backend = yaml.safe_load(backend_text)
    on = deploy.get("on", deploy.get(True))
    if set(on.keys()) != {"workflow_dispatch"}:
        errors.append(f"production-deploy.yml triggers must be workflow_dispatch only, got {sorted(on)}")
    inputs = on["workflow_dispatch"]["inputs"]
    for name in ("release_run_id", "confirm_git_sha"):
        if not inputs.get(name, {}).get("required"):
            errors.append(f"input {name} must be required")
    if inputs.get("recreate_capture", {}).get("default") is not False:
        errors.append("recreate_capture must default to false")
    job = deploy["jobs"]["deploy-production"]
    if job.get("environment") != "production-deploy":
        errors.append("deploy job must use the production-deploy environment")
    cond = " ".join(str(job.get("if", "")).split())
    for needle in ("github.event_name == 'workflow_dispatch'", "github.ref == 'refs/heads/main'",
                   "vars.PRODUCTION_MANUAL_DEPLOY_ENABLED == 'true'"):
        if needle not in cond:
            errors.append(f"deploy job if: missing {needle}")
    if "PRODUCTION_DEPLOY_ENABLED" in cond.replace("PRODUCTION_MANUAL_DEPLOY_ENABLED", ""):
        errors.append("deploy job must not reuse PRODUCTION_DEPLOY_ENABLED (old runs re-run on it)")
    if (deploy.get("concurrency") or {}).get("group") != "pom-market-production-deploy":
        errors.append("deploy workflow must use the pom-market-production-deploy concurrency group")
    names = [s.get("name", "") for s in job["steps"]]
    try:
        auth = names.index("Verify deploy authorization and release identity")
        ssh = names.index("Deploy over SSH")
        if auth > ssh:
            errors.append("authorization must run before the SSH deploy")
    except ValueError as exc:
        errors.append(f"missing step: {exc}")
    for step in job["steps"]:
        env = step.get("env") or {}
        if "RECREATE_CAPTURE" in env and env["RECREATE_CAPTURE"] != "${{ inputs.recreate_capture && '1' || '0' }}":
            errors.append(f"step {step.get('name')} RECREATE_CAPTURE must come from the input, default 0")
    for wf_name, wf in (("backend-image.yml", backend), ("production-deploy.yml", deploy)):
        for jname, j in (wf.get("jobs") or {}).items():
            for step in j.get("steps") or []:
                if "ci-ssh-production-deploy.sh" in str(step.get("run", "")) and wf_name != "production-deploy.yml":
                    errors.append(f"{wf_name}:{jname} runs the SSH deploy")
else:
    print("WARN: PyYAML not installed; structural workflow checks reduced", file=sys.stderr)
    if "workflow_dispatch:" not in deploy_text or re.search(r"^\s+(push|schedule|workflow_run|pull_request):", deploy_text, re.M):
        errors.append("production-deploy.yml must be workflow_dispatch only")

if errors:
    for e in errors:
        print("ERROR:", e)
    sys.exit(1)
PY

# ---------------------------------------------------------------- B. release identity
make_release() {
  local dir="$1" run_id="${2:-111}" manifest_digest="${3:-$MANIFEST_DIGEST}"
  mkdir -p "$dir"
  cat >"$dir/backend-image.env" <<EOF
POM_REGISTRY_IMAGE=${REPO_IMAGE}
POM_BACKEND_IMAGE=${REPO_IMAGE}:${SHA_SHORT}
POM_BACKEND_IMAGE_CONFIG_DIGEST=${CONFIG}
POM_BACKEND_IMAGE_DIGEST=${CONFIG}
POM_REGISTRY_MANIFEST_DIGEST=${manifest_digest}
POM_GIT_SHA=${SHA_SHORT}
POM_GIT_SHA_FULL=${SHA_FULL}
POM_BUILD_TIME=2026-12-12T00:00:00Z
POM_PULL_PLATFORM=linux/amd64
EOF
  python3 - "$dir/release-manifest.json" "$run_id" "$manifest_digest" <<PY
import json, sys
out, run_id, md = sys.argv[1:4]
exe = {n: {"sha256": "a" * 64} for n in ("pom-api", "pom-worker", "pom-historical-replay-worker", "pom-clob-capture")}
doc = {
  "schema": "pom-market-release-manifest/v1",
  "git": {"sha_full": "${SHA_FULL}", "sha_short": "${SHA_SHORT}"},
  "image": {"reference": "${REPO_IMAGE}:${SHA_SHORT}", "registry_repository": "${REPO_IMAGE}",
            "config_digest": "${CONFIG}", "platform_manifest_digest": md or None},
  "executables": exe,
  "deploy_env": {"POM_BACKEND_IMAGE": "${REPO_IMAGE}:${SHA_SHORT}", "POM_BACKEND_IMAGE_CONFIG_DIGEST": "${CONFIG}",
                 "POM_BACKEND_IMAGE_DIGEST": "${CONFIG}", "POM_REGISTRY_MANIFEST_DIGEST": md,
                 "POM_GIT_SHA": "${SHA_SHORT}", "POM_GIT_SHA_FULL": "${SHA_FULL}"},
  "components": {r: {"artifact": "backend_image"} for r in ("migrate", "api", "worker", "historical-replay-worker")},
  "ci": {"workflow_run_id": run_id},
}
json.dump(doc, open(out, "w"), indent=2)
PY
}

make_release "$WORK/rel"
make_release "$WORK/rel-unpublished" 111 ""
sed -i 's/^POM_REGISTRY_MANIFEST_DIGEST=.*/POM_REGISTRY_MANIFEST_DIGEST=/' "$WORK/rel-unpublished/backend-image.env"

auth() { DEPLOY_DIR="$1" RELEASE_RUN_ID="$2" CONFIRM_GIT_SHA="$3" RECREATE_CAPTURE="${4:-0}" bash "$DEPLOY/verify-deploy-authorization.sh"; }
expect_ok "authorization: matching run id + full sha" auth "$WORK/rel" 111 "$SHA_FULL"
expect_fail "authorization: wrong sha refused" auth "$WORK/rel" 111 "fedcba9876543210fedcba9876543210fedcba98"
expect_fail "authorization: short sha refused" auth "$WORK/rel" 111 "$SHA_SHORT"
expect_fail "authorization: non-numeric run id refused" auth "$WORK/rel" "latest" "$SHA_FULL"
expect_fail "authorization: run id not the publishing run refused" auth "$WORK/rel" 222 "$SHA_FULL"
expect_fail "authorization: RECREATE_CAPTURE=yes refused" auth "$WORK/rel" 111 "$SHA_FULL" yes
expect_fail "authorization: unpublished release (no manifest digest) refused" auth "$WORK/rel-unpublished" 111 "$SHA_FULL"
expect_fail "authorization: missing artifact refused" auth "$WORK/nothing" 111 "$SHA_FULL"

expect_ok "manifest: qualified mode accepts an unpublished release" \
  bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-unpublished/release-manifest.json" "$WORK/rel-unpublished/backend-image.env"
expect_fail "manifest: REQUIRE_PUBLISHED refuses an unpublished release" \
  env REQUIRE_PUBLISHED=1 bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-unpublished/release-manifest.json" "$WORK/rel-unpublished/backend-image.env"
make_release "$WORK/rel-confused" 111 "$CONFIG"
expect_fail "manifest: config digest == manifest digest refused" \
  env REQUIRE_PUBLISHED=1 bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-confused/release-manifest.json" "$WORK/rel-confused/backend-image.env"
make_release "$WORK/rel-alias"
python3 - "$WORK/rel-alias/release-manifest.json" "$OTHER_CONFIG" <<'PY'
import json, sys
p, other = sys.argv[1:3]
d = json.load(open(p)); d["deploy_env"]["POM_BACKEND_IMAGE_DIGEST"] = other; json.dump(d, open(p, "w"))
PY
expect_fail "manifest: POM_BACKEND_IMAGE_DIGEST must equal the config digest" \
  bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-alias/release-manifest.json" "$WORK/rel-alias/backend-image.env"

# ---------------------------------------------------------------- C. env inventory
write_env() {
  local f="$1"
  shift
  : >"$f"
  local n
  for n in MIGRATION_DATABASE_URL APP_DATABASE_URL WORKER_DATABASE_URL POSTGRES_PASSWORD JWT_SECRET \
    ENCRYPTION_MASTER_KEY CAPTURE_SUPERVISOR_URL; do
    echo "${n}=${SECRET_MARKER}" >>"$f"
  done
  echo "CAPTURE_SUPERVISOR_TOKEN=${SECRET_MARKER}" >>"$f"
  echo "CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS=600" >>"$f"
  for n in "$@"; do sed -i "/^${n%%=*}=/d" "$f"; [[ "$n" == *=* ]] && echo "$n" >>"$f"; done
  return 0
}
write_env "$WORK/env-ok"
write_env "$WORK/env-no-token" CAPTURE_SUPERVISOR_TOKEN
write_env "$WORK/env-short-timeout" CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS=120
write_env "$WORK/env-no-timeout" CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS
expect_ok "env: complete env passes" bash "$DEPLOY/check-production-env.sh" "$WORK/env-ok"
expect_fail "env: missing CAPTURE_SUPERVISOR_TOKEN fails" bash "$DEPLOY/check-production-env.sh" "$WORK/env-no-token"
expect_fail "env: CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS=120 fails" bash "$DEPLOY/check-production-env.sh" "$WORK/env-short-timeout"
expect_fail "env: missing CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS fails" bash "$DEPLOY/check-production-env.sh" "$WORK/env-no-timeout"
expect_fail "env: --with-release requires POM_* identity" bash "$DEPLOY/check-production-env.sh" --with-release "$WORK/env-ok"
cat "$WORK/env-ok" "$WORK/rel/backend-image.env" >"$WORK/env-merged"
expect_ok "env: --with-release passes after merge" bash "$DEPLOY/check-production-env.sh" --with-release "$WORK/env-merged"
echo "CAPTURE_SUPERVISOR_TOKEN=other-${SECRET_MARKER}" >"$WORK/sup-env"
bash "$DEPLOY/check-production-env.sh" "$WORK/env-ok" "$WORK/sup-env" >"$WORK/env-out" 2>&1 || true
bash "$DEPLOY/check-production-env.sh" "$WORK/env-no-token" >>"$WORK/env-out" 2>&1 || true
if grep -q "WARN MISMATCH CAPTURE_SUPERVISOR_TOKEN" "$WORK/env-out"; then pass "env: supervisor token mismatch reported"; else fail_test "env: supervisor token mismatch not reported"; fi
if grep -qF "$SECRET_MARKER" "$WORK/env-out"; then fail_test "env: checker printed a value"; else pass "env: checker never prints values"; fi
printf 'CAPTURE_SUPERVISOR_TOKEN=%s\nCAPTURE_SUPERVISOR_BIND=0.0.0.0:9471\n' "$SECRET_MARKER" >"$WORK/sup-env-wild"
printf 'CAPTURE_SUPERVISOR_TOKEN=%s\nCAPTURE_SUPERVISOR_BIND=127.0.0.1:9471,172.17.0.1:9471\n' "$SECRET_MARKER" >"$WORK/sup-env-narrow"
bash "$DEPLOY/check-production-env.sh" "$WORK/env-ok" "$WORK/sup-env-wild" >"$WORK/env-wild" 2>&1 || true
bash "$DEPLOY/check-production-env.sh" "$WORK/env-ok" "$WORK/sup-env-narrow" >"$WORK/env-narrow" 2>&1 || true
if grep -q "WARN CAPTURE_SUPERVISOR_BIND" "$WORK/env-wild" && ! grep -q "WARN CAPTURE_SUPERVISOR_BIND" "$WORK/env-narrow"; then
  pass "env: wildcard supervisor bind warned, loopback + bridge list accepted"
else
  fail_test "env: supervisor bind warning wrong"
fi

# ---------------------------------------------------------------- D. compose has no backend build
if command -v docker >/dev/null 2>&1 && docker compose version >/dev/null 2>&1; then
  expect_ok "compose: prod + capture backend services are image-only" \
    env POM_BACKEND_IMAGE="pom-market-backend:${SHA_SHORT}" bash "$DEPLOY/validate-backend-image-compose.sh"
  mkdir -p "$WORK/compose-bad"
  python3 - "$ROOT/docker-compose.prod.yml" "$WORK/compose-bad/docker-compose.prod.yml" <<'PY'
import sys
s = open(sys.argv[1]).read()
s = s.replace("  pull_policy: never\n", "  build:\n    context: .\n    dockerfile: docker/backend.Dockerfile\n", 1)
open(sys.argv[2], "w").write(s)
PY
  cp "$ROOT/docker-compose.capture.yml" "$WORK/compose-bad/"
  expect_fail "compose: build: on backend services refused" \
    env COMPOSE_FILE="$WORK/compose-bad/docker-compose.prod.yml" CAPTURE_COMPOSE_FILE="$WORK/compose-bad/docker-compose.capture.yml" \
    POM_BACKEND_IMAGE="pom-market-backend:${SHA_SHORT}" bash "$DEPLOY/validate-backend-image-compose.sh"
else
  echo "test-production-deploy-gates: SKIP compose checks (docker compose not available)"
fi

# ---------------------------------------------------------------- fake docker
FAKEBIN="$WORK/bin"
mkdir -p "$FAKEBIN"
cat >"$FAKEBIN/docker" <<'FAKE'
#!/usr/bin/env bash
# Fake docker for deploy tests. Logs every call to $FAKE_LOG.
echo "docker $*" >>"$FAKE_LOG"
state="${FAKE_STATE:-/dev/null}"
args=" $* "
case "$1" in
  buildx)
    if [[ "$2" == "version" ]]; then exit 0; fi
    # buildx imagetools inspect REF [--raw|--format ...]
    ref="$4"
    remote="${FAKE_REMOTE:-absent}"
    if grep -qx pushed "$state" 2>/dev/null; then remote=same; fi
    case "$remote" in
      absent) echo "ERROR: ${ref}: not found" >&2; exit 1 ;;
      error) echo "ERROR: unexpected status 401 Unauthorized" >&2; exit 1 ;;
      same) cfg="$FAKE_CONFIG" ;;
      different) cfg="$FAKE_OTHER_CONFIG" ;;
    esac
    if [[ "$args" == *" --raw "* ]]; then
      printf '{"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"digest":"%s"}}\n' "$cfg"
    else
      printf '{"manifest":{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"%s"}}\n' "$FAKE_MANIFEST"
    fi
    exit 0 ;;
  push) echo pushed >>"$state"; exit 0 ;;
  save) exit 1 ;;
  image)
    if [[ "$args" == *"{{.Id}}"* ]]; then echo "$FAKE_CONFIG"; fi
    exit 0 ;;
  tag|pull|run|wait) [[ "$1" == wait ]] && echo 0; exit 0 ;;
  cp)
    dest="${!#}"; mkdir -p "$(dirname "$dest")"
    if [[ "$2" == coolify:*/.env && -n "${FAKE_COOLIFY_ENV:-}" ]]; then cat "$FAKE_COOLIFY_ENV" >"$dest"
    elif [[ "$2" == coolify:*/docker-compose.yaml ]]; then echo "services: {}" >"$dest"
    else : >"$dest"; fi
    exit 0 ;;
  ps)
    if [[ "$args" == *"label=coolify.managed=true"* ]]; then
      [[ "${FAKE_COOLIFY_MANAGED:-0}" == 1 ]] && echo "api-coolify-managed"
      exit 0
    fi
    if [[ "$args" == *"service=clob-capture"* ]]; then echo "pom-market-capture-clob-capture-1"; exit 0; fi
    if [[ "$args" == *"service=postgres"* ]]; then echo "postgres-test-1"; exit 0; fi
    printf 'api-1\nworker-1\npom-market-capture-clob-capture-1\n'; exit 0 ;;
  inspect)
    if [[ "$args" == *"{{.Id}} {{.Image}}"* ]]; then
      if grep -qx capture-recreated "$state" 2>/dev/null; then echo "capture-new img"; else echo "capture-old img"; fi
      exit 0
    fi
    if [[ "$args" == *"State.Status"* ]]; then echo running; exit 0; fi
    echo "/$2 image=sha256:old"; exit 0 ;;
  exec)
    if [[ "$args" == *" psql "* ]]; then echo 1000; fi
    if [[ "$args" == *" pg_isready "* && "${FAKE_PG_DOWN:-0}" == 1 ]]; then exit 1; fi
    exit 0 ;;
  compose)
    if [[ "$args" == *" config --format json"* ]]; then
      img="${FAKE_COMPOSE_IMAGE:-$POM_BACKEND_IMAGE}"
      printf '{"services":{"migrate":{"image":"%s"},"api":{"image":"%s"},"worker":{"image":"%s"},"historical-replay-worker":{"image":"%s"}}}\n' \
        "$img" "$img" "$img" "$img"
      exit 0
    fi
    if [[ "$args" == *" config -q"* ]]; then exit 0; fi
    if [[ "$args" == *" up "* ]]; then
      [[ "$args" == *" clob-capture "* ]] && echo capture-recreated >>"$state"
      [[ "$args" == *" clob-capture "* && "${FAKE_CAPTURE_DRIFT:-0}" == 1 ]] && true
      exit 0
    fi
    if [[ "$args" == *" ps "* ]]; then svc="${!#}"; echo "cid-${svc}"; exit 0; fi
    exit 0 ;;
esac
exit 0
FAKE
chmod +x "$FAKEBIN/docker"

# ---------------------------------------------------------------- E. push tag immutability
mkdir -p "$WORK/push/scripts/deploy" "$WORK/push/.deploy"
cp "$DEPLOY/push-backend-image.sh" "$WORK/push/scripts/deploy/"
push_case() {
  local remote="$1"
  cat >"$WORK/push/.deploy/backend-image.env" <<EOF
POM_BACKEND_IMAGE=pom-market-backend:${SHA_SHORT}
POM_BACKEND_IMAGE_CONFIG_DIGEST=${CONFIG}
POM_GIT_SHA=${SHA_SHORT}
POM_GIT_SHA_FULL=${SHA_FULL}
EOF
  : >"$WORK/push.log"
  : >"$WORK/push.state"
  PATH="$FAKEBIN:$PATH" FAKE_LOG="$WORK/push.log" FAKE_STATE="$WORK/push.state" FAKE_REMOTE="$remote" \
    FAKE_CONFIG="$CONFIG" FAKE_OTHER_CONFIG="$OTHER_CONFIG" FAKE_MANIFEST="$MANIFEST_DIGEST" \
    REGISTRY_IMAGE="$REPO_IMAGE" bash "$WORK/push/scripts/deploy/push-backend-image.sh"
}
expect_ok "push: new tag is pushed" push_case absent
grep -q "^docker push ${REPO_IMAGE}:${SHA_SHORT}$" "$WORK/push.log" && pass "push: docker push ran for a new tag" || fail_test "push: no docker push for a new tag"
grep -q "^POM_REGISTRY_MANIFEST_DIGEST=${MANIFEST_DIGEST}$" "$WORK/push/.deploy/backend-image.env" \
  && pass "push: env records the registry manifest digest" || fail_test "push: manifest digest not recorded"
expect_ok "push: same content under existing tag is idempotent" push_case same
if grep -q "^docker push" "$WORK/push.log"; then fail_test "push: re-pushed an existing identical tag"; else pass "push: existing identical tag not re-pushed"; fi
expect_fail "push: different content under existing tag refused" push_case different
if grep -q "^docker push" "$WORK/push.log"; then fail_test "push: pushed over an existing tag"; else pass "push: nothing pushed over an existing tag"; fi
expect_fail "push: unreadable registry refused (fail closed)" push_case error

# ---------------------------------------------------------------- F. cutover
make_deploy_root() {
  local root="$1"
  mkdir -p "$root/scripts/deploy"
  git -C "$root" init -q
  echo "services: {}" >"$root/docker-compose.prod.yml"
  echo "services: {}" >"$root/docker-compose.capture.yml"
  cat >"$root/scripts/deploy/resolve-image-config-digest.sh" <<'EOF'
#!/usr/bin/env bash
echo "${FAKE_PULLED_CONFIG}"
EOF
  cat >"$root/scripts/deploy/post-deploy-verify.sh" <<'EOF'
#!/usr/bin/env bash
echo "post-deploy-verify VERIFY_CAPTURE_DIGEST=${VERIFY_CAPTURE_DIGEST}" >>"$FAKE_LOG"
EOF
  git -C "$root" -c user.email=t@t -c user.name=t add -A
  git -C "$root" -c user.email=t@t -c user.name=t commit -qm init
}

# Runs one cutover in a fresh deploy root.
# Args: case name, HOME template dir, env file for the deploy root, then extra env assignments.
run_cutover_full() {
  local name="$1" home_src="$2" envsrc="$3"
  shift 3
  local dir="$WORK/cut-$name"
  rm -rf "$dir"
  mkdir -p "$dir/lock"
  cp -R "$home_src" "$dir/home"
  make_deploy_root "$dir/root"
  local head
  head="$(git -C "$dir/root" rev-parse HEAD)"
  make_release "$dir/rel"
  sed -i "s/${SHA_FULL}/${head}/g" "$dir/rel/backend-image.env" "$dir/rel/release-manifest.json"
  cp "$envsrc" "$dir/root/.env"
  : >"$dir/docker.log"
  : >"$dir/state"
  set +e
  env -i PATH="$FAKEBIN:/usr/local/bin:/usr/bin:/bin" HOME="$dir/home" \
    FAKE_LOG="$dir/docker.log" FAKE_STATE="$dir/state" FAKE_PULLED_CONFIG="$CONFIG" \
    POM_PRODUCTION_DEPLOY_LOCK_DIR="$dir/lock" POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC=5 \
    POM_DEPLOY_ROOT="$dir/root" EXPECTED_GIT_SHA_FULL="$head" \
    BACKEND_IMAGE_ENV="$dir/rel/backend-image.env" RELEASE_MANIFEST="$dir/rel/release-manifest.json" \
    POM_DEPLOY_SNAPSHOT_DIR="$dir/snap" COMPOSE_PROJECT_NAME=testproj \
    "$@" \
    bash "$DEPLOY/with-production-deploy-lock.sh" bash "$DEPLOY/production-remote-cutover.sh" \
    >"$dir/out" 2>&1
  echo $? >"$dir/rc"
  set -e
}
mkdir -p "$WORK/empty-home"
run_cutover() { local name="$1"; shift; run_cutover_full "$name" "$WORK/empty-home" "$WORK/env-ok" "$@"; }
run_cutover_envcase() { local name="$1" envsrc="$2"; shift 2; run_cutover_full "$name" "$WORK/empty-home" "$envsrc" "$@"; }
cut_rc() { cat "$WORK/cut-$1/rc"; }
cut_result() { python3 -c 'import json,sys,glob; p=glob.glob(sys.argv[1]+"/snap/*/deployment-result.json"); d=json.load(open(p[0])); print(d["status"], d["phase"], d["running_services_changed"])' "$WORK/cut-$1"; }
show_out() { sed 's/^/    /' "$WORK/cut-$1/out" >&2; }

# F1: host env tries to turn capture recreation and the skip flags on; the caller says 0.
mkdir -p "$WORK/hostenv-home/.config/pommarket"
cat >"$WORK/hostenv-home/.config/pommarket/production-cutover.env" <<'EOF'
RECREATE_CAPTURE=1
SKIP_BACKUP=1
SKIP_MIGRATE=1
EOF
run_cutover_full hostenv "$WORK/hostenv-home" "$WORK/env-ok" RECREATE_CAPTURE=0
d="$WORK/cut-hostenv"
if [[ "$(cut_rc hostenv)" == 0 ]]; then pass "cutover: success path with hostile host env"; else fail_test "cutover: hostile host env run failed"; show_out hostenv; fi
grep -q "host cutover env sets RECREATE_CAPTURE; ignored" "$d/out" && pass "cutover: host RECREATE_CAPTURE ignored with a warning" \
  || fail_test "cutover: no warning for host RECREATE_CAPTURE"
if grep -q "up .* clob-capture" "$d/docker.log"; then fail_test "cutover: capture recreated although the caller said 0"; else pass "cutover: capture left alone"; fi
grep -q "pg_dump" "$d/docker.log" && pass "cutover: host SKIP_BACKUP ignored (backup ran)" || fail_test "cutover: host SKIP_BACKUP honoured"
grep -q "up -d --no-deps --no-build --pull never migrate" "$d/docker.log" && pass "cutover: host SKIP_MIGRATE ignored (migrate ran)" \
  || fail_test "cutover: host SKIP_MIGRATE honoured"
grep -q "post-deploy-verify VERIFY_CAPTURE_DIGEST=0" "$d/docker.log" && pass "cutover: capture digest not demanded when not recreated" \
  || fail_test "cutover: VERIFY_CAPTURE_DIGEST wrong"
[[ "$(cut_result hostenv)" == "success done False" || "$(cut_result hostenv)" == "success done True" ]] \
  && pass "cutover: deployment-result.json success" || fail_test "cutover: result json $(cut_result hostenv)"
# Order: pull + config before env merge, backup, migrate, recreate.
python3 - "$d/docker.log" <<'PY' && pass "cutover: preflight (config, pg_isready, pull) precedes backup/migrate/up" || fail_test "cutover: wrong phase order"
import sys
log = open(sys.argv[1]).read().splitlines()
def first(pred):
    for i, l in enumerate(log):
        if pred(l):
            return i
    raise SystemExit(f"missing step")
cfg = first(lambda l: "config --format json" in l)
ready = first(lambda l: "pg_isready" in l)
pull = first(lambda l: l.startswith("docker pull "))
dump = first(lambda l: "pg_dump" in l)
mig = first(lambda l: " up " in l and l.endswith(" migrate"))
api = first(lambda l: " up " in l and l.endswith(" api"))
if not (cfg < dump and ready < dump and pull < dump < mig < api):
    raise SystemExit(f"order cfg={cfg} ready={ready} pull={pull} dump={dump} migrate={mig} api={api}")
pulls = [l for l in log if l.startswith("docker pull ")]
if any("@sha256:" not in l for l in pulls):
    raise SystemExit("pulled by tag")
PY
grep -q "^POM_BACKEND_IMAGE=" "$d/root/.env" && pass "cutover: release merged into .env after preflight" || fail_test "cutover: .env not merged"
snap_dir="$(compgen -G "$d/snap/*/pommarket.dump" | head -n1 | xargs -r dirname)"
if [[ -n "$snap_dir" && "$(stat -c %a "$snap_dir")" == 700 && "$(stat -c %a "$snap_dir/pommarket.dump")" == 600 ]]; then
  pass "cutover: snapshot directory 0700 and database dump 0600"
else
  fail_test "cutover: snapshot/dump modes wrong (${snap_dir:-no dump})"
fi

# F2: explicit capture release recreates capture and verifies its digest.
run_cutover capture RECREATE_CAPTURE=1
if [[ "$(cut_rc capture)" == 0 ]]; then pass "cutover: approved capture release runs"; else fail_test "cutover: capture release failed"; show_out capture; fi
grep -q "up -d --no-deps --no-build --pull never clob-capture" "$WORK/cut-capture/docker.log" \
  && pass "cutover: capture recreated only with RECREATE_CAPTURE=1 (no build, no pull)" || fail_test "cutover: capture not recreated"
grep -q "post-deploy-verify VERIFY_CAPTURE_DIGEST=1" "$WORK/cut-capture/docker.log" \
  && pass "cutover: capture digest verified when recreated" || fail_test "cutover: capture digest not verified"

# F3-F6: preflight failures leave everything as it was.
assert_untouched() {
  local name="$1" why="$2"
  local d="$WORK/cut-$name"
  if [[ "$(cut_rc "$name")" == 0 ]]; then fail_test "cutover: $why should fail"; show_out "$name"; return; fi
  if grep -qE " up |pg_dump| rm -sf " "$d/docker.log"; then fail_test "cutover: $why changed services"; else pass "cutover: $why fails before any service change"; fi
  if grep -q "^POM_" "$d/root/.env"; then fail_test "cutover: $why wrote the env file"; else pass "cutover: $why leaves .env untouched"; fi
  [[ "$(cut_result "$name")" == "failed preflight False" ]] && pass "cutover: $why recorded as failed preflight" \
    || fail_test "cutover: $why result $(cut_result "$name")"
  grep -q "no running service was changed" "$d/out" && pass "cutover: $why says the release keeps running" \
    || fail_test "cutover: $why missing preserve message"
  if grep -qF "$SECRET_MARKER" "$d/out" "$d/docker.log"; then fail_test "cutover: $why printed an env value"; fi
}
run_cutover_envcase missing-token "$WORK/env-no-token"
assert_untouched missing-token "missing CAPTURE_SUPERVISOR_TOKEN"
run_cutover_envcase short-timeout "$WORK/env-short-timeout"
assert_untouched short-timeout "supervisor timeout below 600"
run_cutover_envcase wrong-image "$WORK/env-ok" FAKE_COMPOSE_IMAGE=pom-market-backend:prod
assert_untouched wrong-image "compose image not the release image"
run_cutover_envcase wrong-digest "$WORK/env-ok" FAKE_PULLED_CONFIG="$OTHER_CONFIG"
assert_untouched wrong-digest "pulled config digest mismatch"
run_cutover_envcase pg-down "$WORK/env-ok" FAKE_PG_DOWN=1
assert_untouched pg-down "postgres not ready"

# ---------------------------------------------------------------- fake Coolify API
# Stand-in for curl as used by coolify-env-sync.sh (COOLIFY_CURL). Stored envs live in
# $FAKE_COOLIFY_STATE (JSON key -> value). FAKE_COOLIFY_MODE: ok | unauthorized | patch_fail
# | patch_noop. The bearer token must arrive on stdin (--config -), never in argv.
TOKEN_MARKER="coolify-token-must-never-print-7f3a"
cat >"$FAKEBIN/fake-coolify-curl" <<'FAKE'
#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
log = open(os.environ["FAKE_LOG"], "a")
if any(os.environ["FAKE_TOKEN_MARKER"] in a for a in args):
    log.write("coolify-curl TOKEN IN ARGV\n"); sys.exit(2)
cfg = sys.stdin.read() if "--config" in args else ""
authed = os.environ["FAKE_TOKEN_MARKER"] in cfg
out = args[args.index("-o") + 1]
method = args[args.index("-X") + 1] if "-X" in args else "GET"
url = args[-1]
mode = os.environ.get("FAKE_COOLIFY_MODE", "ok")
state_path = os.environ["FAKE_COOLIFY_STATE"]
state = json.load(open(state_path)) if os.path.exists(state_path) else {}
log.write(f"coolify-curl {method} {url}\n")
def reply(code, body):
    open(out, "w").write(json.dumps(body)); sys.stdout.write(str(code)); sys.exit(0)
if not authed or mode == "unauthorized":
    reply(401, {"message": "Unauthenticated."})
if not url.endswith("/api/v1/applications/testapp/envs") and not url.endswith("/api/v1/applications/testapp/envs/bulk"):
    reply(404, {"message": "not found"})
if method == "GET":
    rows = [{"key": k, "value": v, "is_preview": False} for k, v in state.items()]
    rows.append({"key": "POM_BACKEND_IMAGE", "value": "preview-only:x", "is_preview": True})
    if mode == "stale_duplicate":
        rows.append({"key": "POM_BACKEND_IMAGE", "value": "ghcr.io/x/pom-market-backend:0000000000aa", "is_preview": False})
    reply(200, rows)
if method == "PATCH":
    if mode == "patch_fail":
        reply(500, {"message": "boom"})
    body = json.load(open(args[args.index("--data-binary") + 1][1:]))
    if mode != "patch_noop":
        for r in body["data"]:
            state[r["key"]] = r["value"]
        json.dump(state, open(state_path, "w"))
    reply(201, {"message": "Environment variables updated."})
reply(405, {})
FAKE
chmod +x "$FAKEBIN/fake-coolify-curl"
mkdir -p "$WORK/coolify-home/.config/pommarket"
printf '%s\n' "$TOKEN_MARKER" >"$WORK/coolify-home/.config/pommarket/coolify-api-token"
chmod 600 "$WORK/coolify-home/.config/pommarket/coolify-api-token"
# Coolify's stored env before a deploy: the previous release.
printf '{"POM_BACKEND_IMAGE":"ghcr.io/x/pom-market-backend:0000000000aa","POM_GIT_SHA_FULL":"%s"}\n' \
  "0000000000000000000000000000000000000000" >"$WORK/coolify-state-template.json"
# run_coolify NAME HOME_TEMPLATE ENV_FILE extra...: Coolify mode with the API configured.
run_coolify() {
  local name="$1" home_src="$2" envsrc="$3"
  shift 3
  local st="$WORK/coolify-state-$name.json"
  cp "$WORK/coolify-state-template.json" "$st"
  run_cutover_full "$name" "$home_src" "$envsrc" COOLIFY_APP_UUID=testapp FAKE_COOLIFY_ENV="$envsrc" \
    COOLIFY_API_URL=http://127.0.0.1:8000 COOLIFY_CURL="$FAKEBIN/fake-coolify-curl" \
    COOLIFY_API_TOKEN_FILE="$WORK/cut-$name/home/.config/pommarket/coolify-api-token" \
    FAKE_COOLIFY_STATE="$st" FAKE_TOKEN_MARKER="$TOKEN_MARKER" "$@"
}
no_token_leak() {
  local name="$1"
  if grep -qF "$TOKEN_MARKER" "$WORK/cut-$name/out" "$WORK/cut-$name/docker.log" 2>/dev/null \
    || grep -rqF "$TOKEN_MARKER" "$WORK/cut-$name/snap" 2>/dev/null; then
    fail_test "cutover: $name leaked the Coolify token"
  else
    pass "cutover: $name never prints or stores the Coolify token"
  fi
}
cut_synced() { python3 -c 'import json,sys,glob; p=glob.glob(sys.argv[1]+"/snap/*/deployment-result.json"); print(json.load(open(p[0])).get("coolify_env_synced"))' "$WORK/cut-$1"; }

# F8: Coolify mode uses the Coolify env for the env check, removes its copy afterwards and
# writes the release into Coolify's stored env (its API) after post-deploy verification.
run_coolify coolify "$WORK/coolify-home" "$WORK/env-ok"
d="$WORK/cut-coolify"
if [[ "$(cut_rc coolify)" == 0 ]]; then pass "cutover: Coolify compose path succeeds"; else fail_test "cutover: Coolify path failed"; show_out coolify; fi
if compgen -G "$d/snap/*/coolify-compose/.env" >/dev/null; then fail_test "cutover: Coolify env copy left in the snapshot"; else pass "cutover: Coolify env copy removed from the snapshot"; fi
compgen -G "$d/snap/*/coolify-compose/docker-compose.yaml" >/dev/null && pass "cutover: Coolify compose copy kept for audit" || fail_test "cutover: Coolify compose copy missing"
run_coolify coolify-noenv "$WORK/coolify-home" "$WORK/env-no-token"
assert_untouched coolify-noenv "Coolify env missing CAPTURE_SUPERVISOR_TOKEN"
if compgen -G "$WORK/cut-coolify-noenv/snap/*/coolify-compose/.env" >/dev/null; then fail_test "cutover: Coolify env copy left after failed preflight"; else pass "cutover: Coolify env copy removed after failed preflight"; fi


# F9: Coolify's stored env follows the release (root cause of a silent rollback on Coolify Deploy).
d="$WORK/cut-coolify"
python3 - "$WORK/coolify-state-coolify.json" "$d/rel/backend-image.env" <<'PY' && pass "cutover: Coolify stored env holds every release key after deploy" || fail_test "cutover: Coolify stored env not on the release"
import json, sys
state = json.load(open(sys.argv[1]))
rel = dict(l.strip().split("=", 1) for l in open(sys.argv[2]) if "=" in l and not l.startswith("#"))
keys = ["POM_BACKEND_IMAGE", "POM_BACKEND_IMAGE_CONFIG_DIGEST", "POM_BACKEND_IMAGE_DIGEST",
        "POM_REGISTRY_IMAGE", "POM_REGISTRY_MANIFEST_DIGEST", "POM_GIT_SHA", "POM_GIT_SHA_FULL"]
bad = [k for k in keys if state.get(k) != rel.get(k)]
if bad:
    raise SystemExit(f"differs: {bad}")
PY
[[ "$(cut_synced coolify)" == "yes" ]] && pass "cutover: deployment-result.json records coolify_env_synced=yes" || fail_test "cutover: coolify_env_synced $(cut_synced coolify)"
python3 - "$d/docker.log" <<'PY' && pass "cutover: Coolify API checked in preflight, written only after post-deploy verify" || fail_test "cutover: Coolify sync order wrong"
import sys
log = open(sys.argv[1]).read().splitlines()
idx = lambda pred: next(i for i, l in enumerate(log) if pred(l))
first_get = idx(lambda l: l.startswith("coolify-curl GET"))
dump = idx(lambda l: "pg_dump" in l)
verify = idx(lambda l: l.startswith("post-deploy-verify"))
patch = idx(lambda l: l.startswith("coolify-curl PATCH"))
if not (first_get < dump < verify < patch):
    raise SystemExit(f"order get={first_get} dump={dump} verify={verify} patch={patch}")
PY
no_token_leak coolify

# F10: Coolify mode without a usable API fails in preflight and changes nothing.
mkdir -p "$WORK/coolify-home-badperm/.config/pommarket"
printf '%s\n' "$TOKEN_MARKER" >"$WORK/coolify-home-badperm/.config/pommarket/coolify-api-token"
chmod 644 "$WORK/coolify-home-badperm/.config/pommarket/coolify-api-token"
run_cutover coolify-noapi COOLIFY_APP_UUID=testapp FAKE_COOLIFY_ENV="$WORK/env-ok"
assert_untouched coolify-noapi "Coolify mode without COOLIFY_API_URL / token file"
run_coolify coolify-401 "$WORK/coolify-home" "$WORK/env-ok" FAKE_COOLIFY_MODE=unauthorized
assert_untouched coolify-401 "Coolify API refusing the token"
no_token_leak coolify-401
run_coolify coolify-badperm "$WORK/coolify-home-badperm" "$WORK/env-ok"
assert_untouched coolify-badperm "Coolify token file readable by others"

run_cutover coolify-unset FAKE_COOLIFY_MANAGED=1
assert_untouched coolify-unset "Coolify-managed project without COOLIFY_APP_UUID"
grep -q "is managed by Coolify" "$WORK/cut-coolify-unset/out" && pass "cutover: Coolify-managed project without COOLIFY_APP_UUID names the cause" \
  || fail_test "cutover: Coolify-managed message missing"

# F11: a Coolify write that fails after the backend was replaced is a failed deploy that says
# not to roll back and not to use Coolify Deploy.
for m in patch_fail patch_noop stale_duplicate; do
  run_coolify "coolify-$m" "$WORK/coolify-home" "$WORK/env-ok" FAKE_COOLIFY_MODE="$m"
  d="$WORK/cut-coolify-$m"
  [[ "$(cut_rc "coolify-$m")" != 0 ]] && pass "cutover: Coolify $m fails the deploy" || fail_test "cutover: Coolify $m reported success"
  [[ "$(cut_result "coolify-$m")" == "failed coolify-env-sync True" ]] && pass "cutover: Coolify $m recorded in phase coolify-env-sync" \
    || fail_test "cutover: Coolify $m result $(cut_result "coolify-$m")"
  [[ "$(cut_synced "coolify-$m")" == "failed" ]] && pass "cutover: Coolify $m records coolify_env_synced=failed" || fail_test "cutover: Coolify $m synced=$(cut_synced "coolify-$m")"
  grep -q "Do NOT roll back and do NOT press Deploy/Redeploy in Coolify" "$d/out" \
    && pass "cutover: Coolify $m tells the operator not to roll back or redeploy" || { fail_test "cutover: Coolify $m message"; show_out "coolify-$m"; }
  no_token_leak "coolify-$m"
done

# F12: coolify-env-sync refuses a floating release tag before calling the API.
mkdir -p "$WORK/sync-float"
make_release "$WORK/sync-float"
sed -i 's#^POM_BACKEND_IMAGE=\(.*\):[^:]*$#POM_BACKEND_IMAGE=\1:latest#' "$WORK/sync-float/backend-image.env"
: >"$WORK/sync-float/log"
set +e
env -i PATH="/usr/local/bin:/usr/bin:/bin" COOLIFY_APP_UUID=testapp COOLIFY_API_URL=http://127.0.0.1:8000 \
  COOLIFY_API_TOKEN_FILE="$WORK/coolify-home/.config/pommarket/coolify-api-token" COOLIFY_CURL="$FAKEBIN/fake-coolify-curl" \
  FAKE_LOG="$WORK/sync-float/log" FAKE_COOLIFY_STATE="$WORK/sync-float/state.json" FAKE_TOKEN_MARKER="$TOKEN_MARKER" \
  bash "$DEPLOY/coolify-env-sync.sh" apply "$WORK/sync-float/backend-image.env" >"$WORK/sync-float/out" 2>&1
rc=$?
set -e
if [[ "$rc" != 0 ]] && grep -q "not an immutable release tag" "$WORK/sync-float/out" && ! grep -q PATCH "$WORK/sync-float/log"; then
  pass "coolify-env-sync: floating release tag refused, nothing written"
else
  fail_test "coolify-env-sync: floating tag not refused"; sed 's/^/    /' "$WORK/sync-float/out" >&2
fi

# F7: an unpublished release env (no manifest digest) is refused before a snapshot exists.
run_cutover unpublished
d="$WORK/cut-unpublished"
sed -i 's/^POM_REGISTRY_MANIFEST_DIGEST=.*/POM_REGISTRY_MANIFEST_DIGEST=/' "$d/rel/backend-image.env"
: >"$d/docker.log"
set +e
env -i PATH="$FAKEBIN:/usr/local/bin:/usr/bin:/bin" HOME="$d/home" FAKE_LOG="$d/docker.log" FAKE_STATE="$d/state" \
  POM_PRODUCTION_DEPLOY_LOCK_DIR="$d/lock" POM_DEPLOY_ROOT="$d/root" \
  BACKEND_IMAGE_ENV="$d/rel/backend-image.env" POM_DEPLOY_SNAPSHOT_DIR="$d/snap2" \
  bash "$DEPLOY/with-production-deploy-lock.sh" bash "$DEPLOY/production-remote-cutover.sh" >"$d/out" 2>&1
rc=$?
set -e
if [[ "$rc" != 0 ]] && grep -q "not a published release" "$d/out" && ! grep -qE " up |pull " "$d/docker.log"; then
  pass "cutover: release without a registry manifest digest refused"
else
  fail_test "cutover: unpublished release not refused"; show_out unpublished
fi

# ---------------------------------------------------------------- capture supervisor image check
# verify-capture-supervisor-image.sh: token on stdin only; config or manifest digest accepted.
CS="$WORK/capture-status"
mkdir -p "$CS/bin"
CS_TOKEN="TEST-ONLY-SUPERVISOR-TOKEN-91c2"
cat >"$CS/bin/fake-curl" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CS_LOG.argv"
cat >>"$CS_LOG.stdin"
cat "$CS_BODY"
EOF
chmod +x "$CS/bin/fake-curl"
capture_check() {
  local running="$1" verify="$2" mismatch="${3:-false}"
  printf '{"backend_image":{"running_container_image":%s,"digest_mismatch":%s}}\n' "$running" "$mismatch" >"$CS/body.json"
  : >"$CS/log.argv"; : >"$CS/log.stdin"
  env -i PATH="/usr/local/bin:/usr/bin:/bin" CS_LOG="$CS/log" CS_BODY="$CS/body.json" CURL_BIN="$CS/bin/fake-curl" \
    CAPTURE_SUPERVISOR_URL="http://127.0.0.1:9471" CAPTURE_SUPERVISOR_TOKEN="$CS_TOKEN" \
    EXPECTED_CAPTURE_DIGEST="$CONFIG" EXPECTED_CAPTURE_MANIFEST="$MANIFEST_DIGEST" VERIFY_CAPTURE_DIGEST="$verify" \
    bash "$DEPLOY/verify-capture-supervisor-image.sh"
}
expect_ok "capture image: config digest accepted" capture_check "\"$CONFIG\"" 1
if grep -qF "$CS_TOKEN" "$CS/log.argv"; then fail_test "capture image: supervisor token in curl argv"; else pass "capture image: supervisor token not in curl argv"; fi
grep -qF "header = \"Authorization: Bearer $CS_TOKEN\"" "$CS/log.stdin" && grep -q -- "--config -" "$CS/log.argv" \
  && pass "capture image: bearer header passed on curl stdin" || fail_test "capture image: bearer header not on stdin"
expect_ok "capture image: registry manifest digest accepted (containerd image store)" capture_check "\"$MANIFEST_DIGEST\"" 1 true
expect_fail "capture image: another release refused" capture_check "\"$OTHER_CONFIG\"" 1
expect_ok "capture image: not demanded when capture was not recreated" capture_check "\"$OTHER_CONFIG\"" 0
expect_ok "capture image: no container is not a mismatch" capture_check null 1
expect_fail "capture image: supervisor mismatch without a container refused" capture_check null 1 true
if grep -rqE --exclude='test-*.sh' 'Authorization: Bearer \$\{?[A-Z_]*TOKEN' "$DEPLOY" "$ROOT"/scripts/*.sh 2>/dev/null; then
  fail_test "scripts: a bearer token is expanded into a command argument"
else
  pass "scripts: no bearer token expanded into command arguments"
fi

# ---------------------------------------------------------------- backup.sh modes
BK="$WORK/backup-modes"
mkdir -p "$BK/bin" "$BK/root/scripts/deploy"
cp "$DEPLOY/backup.sh" "$BK/root/scripts/deploy/backup.sh"
touch "$BK/root/.env"
cat >"$BK/bin/docker" <<'EOF'
#!/usr/bin/env bash
if [[ " $* " == *" cp "* ]]; then dest="${!#}"; echo dump >"$dest"; fi
exit 0
EOF
chmod +x "$BK/bin/docker"
(cd "$BK/root" && env -i PATH="$BK/bin:/usr/bin:/bin" OUT_DIR="$BK/root/backups" bash scripts/deploy/backup.sh) >"$BK/out" 2>&1 || true
bk_file="$(compgen -G "$BK/root/backups/pommarket-*.dump" | head -n1 || true)"
if [[ -n "$bk_file" && "$(stat -c %a "$BK/root/backups")" == 700 && "$(stat -c %a "$bk_file")" == 600 ]]; then
  pass "backup.sh: new backup directory 0700 and dump 0600"
else
  fail_test "backup.sh: modes wrong"; sed 's/^/    /' "$BK/out" >&2
fi

if (( failures > 0 )); then
  echo "test-production-deploy-gates: ${failures} failure(s)" >&2
  exit 1
fi
echo "test-production-deploy-gates: all checks passed"
