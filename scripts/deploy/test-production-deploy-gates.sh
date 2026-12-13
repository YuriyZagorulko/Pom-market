#!/usr/bin/env bash
# Regression tests for the production release/deploy gates. No network, no real docker:
# every docker call goes to a fake on PATH that records what it was asked to do.
#
#   A. workflows: publishing never deploys; deploy follows a successful main push (switch,
#      tip of main, capture never) or a manual dispatch with a confirmed SHA;
#      resolve-deploy-request.sh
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
  && pass "workflow gates: publish never deploys; deploy is automatic (tip of main) or manual + confirmed" \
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
    if set(on.keys()) != {"workflow_dispatch", "workflow_run"}:
        errors.append(f"production-deploy.yml triggers must be workflow_dispatch + workflow_run, got {sorted(on)}")
    wr = on.get("workflow_run") or {}
    if wr.get("workflows") != [backend.get("name")]:
        errors.append(f"workflow_run must follow exactly the backend image workflow ({backend.get('name')!r}), got {wr.get('workflows')}")
    if wr.get("types") != ["completed"] or wr.get("branches") != ["main"]:
        errors.append("workflow_run must be types [completed], branches [main]")
    inputs = on["workflow_dispatch"]["inputs"]
    for name in ("release_run_id", "confirm_git_sha", "reason"):
        if not inputs.get(name, {}).get("required"):
            errors.append(f"input {name} must be required")
    if inputs.get("recreate_capture", {}).get("default") is not False:
        errors.append("recreate_capture must default to false")
    perms = deploy.get("permissions") or {}
    if any(v not in ("read", "none") for v in perms.values()):
        errors.append(f"deploy workflow permissions must be read-only, got {perms}")
    job = deploy["jobs"]["deploy-production"]
    env_expr = " ".join(str(job.get("environment", "")).split())
    want_env = "${{ (github.event_name == 'workflow_dispatch' && inputs.recreate_capture) && 'production-capture' || 'production-deploy' }}"
    if env_expr != want_env:
        errors.append(f"deploy job environment must be production-capture only for a manual capture release, got {env_expr}")
    cond = " ".join(str(job.get("if", "")).split())
    manual, _, auto = cond.partition("|| (")
    for needle in ("github.event_name == 'workflow_dispatch'", "github.ref == 'refs/heads/main'",
                   "vars.PRODUCTION_MANUAL_DEPLOY_ENABLED == 'true'"):
        if needle not in manual:
            errors.append(f"deploy job if (manual): missing {needle}")
    for needle in ("github.event_name == 'workflow_run'", "vars.PRODUCTION_AUTO_DEPLOY_ENABLED == 'true'",
                   "github.event.workflow_run.event == 'push'", "github.event.workflow_run.head_branch == 'main'",
                   "github.event.workflow_run.conclusion == 'success'",
                   "github.event.workflow_run.workflow_id == 440216163",
                   "github.event.workflow_run.path == '.github/workflows/backend-image.yml'",
                   "github.event.workflow_run.head_repository.full_name == github.repository"):
        if needle not in auto:
            errors.append(f"deploy job if (automatic): missing {needle}")
    if "PRODUCTION_AUTO_DEPLOY_ENABLED" in manual or "PRODUCTION_MANUAL_DEPLOY_ENABLED" in auto:
        errors.append("each path must have its own switch")
    if re.search(r"(?<![A-Z_])PRODUCTION_DEPLOY_ENABLED", cond):
        errors.append("deploy job must not reuse PRODUCTION_DEPLOY_ENABLED (old runs re-run on it)")
    if deploy.get("concurrency"):
        errors.append("concurrency must be on the job: a skipped run must not queue at workflow level")
    jc = job.get("concurrency") or {}
    want_group = "pom-market-production-deploy-${{ github.event_name == 'workflow_dispatch' && 'manual' || 'auto' }}"
    if jc.get("group") != want_group or jc.get("cancel-in-progress") is not False:
        errors.append("deploy job must queue manual and automatic runs in separate groups, never cancelling a running one")
    steps = job["steps"]
    names = [s.get("name", "") for s in steps]
    try:
        res = names.index("Resolve the release request")
        chk = names.index("Check the release run")
        dl = names.index("Download published release")
        auth = names.index("Verify deploy authorization and release identity")
        ssh = names.index("Deploy over SSH")
        if not (res < chk < dl < auth < ssh):
            errors.append("order must be resolve, check run, download, authorization, SSH deploy")
        if steps[res].get("id") != "release" or "resolve-deploy-request.sh" not in str(steps[res].get("run", "")):
            errors.append("the resolve step must be id release and run resolve-deploy-request.sh")
        for i in range(res + 1, len(steps)):
            if names[i] == "Deployment summary":
                continue
            if steps[i].get("if") != "steps.release.outputs.deploy == 'true'":
                errors.append(f"step {names[i]} must run only when the request resolved to deploy")
        crun = str(steps[chk].get("run", ""))
        cenv = steps[chk].get("env") or {}
        if "Publish to GHCR" not in crun or "check-release-run.py" not in crun \
                or cenv.get("BACKEND_IMAGE_WORKFLOW_ID") != "440216163" \
                or cenv.get("RELEASE_SHA") != "${{ steps.release.outputs.git_sha }}" \
                or cenv.get("DEPLOY_MODE") != "${{ steps.release.outputs.mode }}":
            errors.append("the run check must verify workflow id, repository, SHA and Publish to GHCR with check-release-run.py")
        if (steps[0].get("with") or {}).get("persist-credentials") is not False:
            errors.append("checkout must not keep a token (persist-credentials: false)")
        senv = steps[ssh].get("env") or {}
        if senv.get("DEPLOY_MODE") != "${{ steps.release.outputs.mode }}" \
                or senv.get("DEPLOY_ORDER_AT") != "${{ steps.release.outputs.order_at }}":
            errors.append("the SSH deploy must pass the mode and order time for the host order rule")
        for st in steps:
            if re.search(r"(^|\s)(source|\.)\s+\S*backend-image\.env", str(st.get("run", "")), re.M):
                errors.append(f"step {st.get('name')} sources the artifact; parse it instead")
        if (steps[dl].get("with") or {}).get("run-id") != "${{ steps.release.outputs.run_id }}":
            errors.append("the artifact must come from the resolved run id")
        aenv = steps[auth].get("env") or {}
        if aenv.get("CONFIRM_GIT_SHA") != "${{ steps.release.outputs.git_sha }}" \
                or aenv.get("RELEASE_RUN_ID") != "${{ steps.release.outputs.run_id }}":
            errors.append("authorization must check the resolved run id and SHA")
        if "assert-release-sha-on-main.sh" not in str(steps[auth].get("run", "")):
            errors.append("authorization must assert the SHA is on main")
        renv = steps[res].get("env") or {}
        if renv.get("AUTO_SHA") != "${{ github.event.workflow_run.head_sha }}" \
                or renv.get("AUTO_CREATED_AT") != "${{ github.event.workflow_run.created_at }}" \
                or renv.get("MANUAL_RECREATE") != "${{ inputs.recreate_capture && '1' || '0' }}":
            errors.append("resolve step inputs are wrong")
    except ValueError as exc:
        errors.append(f"missing step: {exc}")
    for step in steps:
        env = step.get("env") or {}
        if "RECREATE_CAPTURE" in env and env["RECREATE_CAPTURE"] != "${{ steps.release.outputs.recreate_capture }}":
            errors.append(f"step {step.get('name')} RECREATE_CAPTURE must come from the resolved request")
    for wf_name, wf in (("backend-image.yml", backend), ("production-deploy.yml", deploy)):
        for jname, j in (wf.get("jobs") or {}).items():
            for step in j.get("steps") or []:
                if "ci-ssh-production-deploy.sh" in str(step.get("run", "")) and wf_name != "production-deploy.yml":
                    errors.append(f"{wf_name}:{jname} runs the SSH deploy")
else:
    print("WARN: PyYAML not installed; structural workflow checks reduced", file=sys.stderr)
    if "workflow_dispatch:" not in deploy_text or re.search(r"^\s+(push|schedule|pull_request|pull_request_target):", deploy_text, re.M):
        errors.append("production-deploy.yml must be workflow_dispatch + workflow_run only")

if errors:
    for e in errors:
        print("ERROR:", e)
    sys.exit(1)
PY

# resolve-deploy-request.sh
rgit="$WORK/resolve-git"
git init -q "$rgit"
git -C "$rgit" -c user.email=t@t -c user.name=t commit -q --allow-empty -m one
old_sha="$(git -C "$rgit" rev-parse HEAD)"
git -C "$rgit" -c user.email=t@t -c user.name=t commit -q --allow-empty -m two
tip_sha="$(git -C "$rgit" rev-parse HEAD)"
resolve() { (cd "$rgit" && env -i PATH="$PATH" HOME="$WORK" RELEASE_MAIN_REF=HEAD "$@" bash "$DEPLOY/resolve-deploy-request.sh"); }
out="$(resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha" AUTO_CREATED_AT=2026-12-13T12:00:00Z)"
grep -qx "deploy=true" <<<"$out" && grep -qx "mode=automatic" <<<"$out" && grep -qx "run_id=42" <<<"$out" \
  && grep -qx "git_sha=$tip_sha" <<<"$out" && grep -qx "recreate_capture=0" <<<"$out" \
  && grep -qx "order_at=2026-12-13T12:00:00Z" <<<"$out" \
  && pass "resolve: automatic deploy of the tip of main, ordered by its push time" || fail_test "resolve: automatic tip: $out"
out="$(resolve EVENT_NAME=workflow_run AUTO_RUN_ID=41 AUTO_SHA="$old_sha" AUTO_CREATED_AT=2026-12-13T11:00:00Z)"
grep -qx "deploy=false" <<<"$out" && grep -q "^reason=superseded" <<<"$out" \
  && pass "resolve: an overtaken or re-run old release is skipped" || fail_test "resolve: stale not skipped: $out"
out="$(resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha" AUTO_CREATED_AT=2026-12-13T12:00:00Z MANUAL_RECREATE=1)"
grep -qx "recreate_capture=0" <<<"$out" && pass "resolve: automatic never recreates capture" || fail_test "resolve: automatic recreate leaked"
expect_fail "resolve: automatic non-numeric run id refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=x AUTO_SHA="$tip_sha"
expect_fail "resolve: automatic without the push time refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha"
expect_fail "resolve: automatic malformed push time refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha" AUTO_CREATED_AT="2026-12-13 12:00"
expect_fail "resolve: automatic short SHA refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="${tip_sha:0:12}"
expect_fail "resolve: unresolvable main refused" env RELEASE_MAIN_REF=refs/heads/nope bash -c "cd '$rgit' && EVENT_NAME=workflow_run AUTO_RUN_ID=1 AUTO_SHA=$tip_sha bash '$DEPLOY/resolve-deploy-request.sh'"
out="$(resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$old_sha" MANUAL_RECREATE=0 MANUAL_REASON="rollback")"
grep -qx "deploy=true" <<<"$out" && grep -qx "mode=manual" <<<"$out" && grep -qx "git_sha=$old_sha" <<<"$out" \
  && grep -qx "reason=manual: rollback" <<<"$out" \
  && pass "resolve: manual dispatch of an older release (rollback)" || fail_test "resolve: manual: $out"
out="$(resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_RECREATE=1 MANUAL_REASON="capture")"
grep -qE "^order_at=[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$" <<<"$out" && pass "resolve: manual is ordered by its start time" || fail_test "resolve: manual order_at: $out"
grep -qx "recreate_capture=1" <<<"$out" && pass "resolve: manual capture release keeps recreate_capture=1" || fail_test "resolve: manual recreate lost"
expect_fail "resolve: manual without a reason refused" resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_REASON="  "
expect_fail "resolve: manual bad recreate refused" resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_RECREATE=true MANUAL_REASON=x
expect_fail "resolve: manual uppercase SHA refused" resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="${tip_sha^^}" MANUAL_REASON=x
expect_fail "resolve: other events refused" resolve EVENT_NAME=push
out="$(resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_REASON=$'a\ndeploy=true\nrecreate_capture=1')"
[[ "$(grep -c '^recreate_capture=' <<<"$out")" == 1 ]] && grep -qx "recreate_capture=0" <<<"$out" \
  && pass "resolve: a newline in the reason cannot forge an output" || fail_test "resolve: output forged: $out"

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
    # FAKE_MISSING_IMAGE: an image that is not on this host.
    if [[ -n "${FAKE_MISSING_IMAGE:-}" && "$2" == inspect && "$args" == *" ${FAKE_MISSING_IMAGE} "* ]]; then exit 1; fi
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
    if [[ "$args" == *" config --format json"* && "$args" == *" -p pom-market-capture "* ]]; then
      # The capture compose: ${POM_CAPTURE_IMAGE:-${POM_BACKEND_IMAGE}}, process env first,
      # then the --env-file, like docker compose.
      envf=""; prev=""
      for a in "$@"; do [[ "$prev" == --env-file ]] && envf="$a"; prev="$a"; done
      img="${POM_CAPTURE_IMAGE:-}"
      [[ -n "$img" || -z "$envf" ]] || img="$(grep -E '^POM_CAPTURE_IMAGE=' "$envf" | tail -n1 | cut -d= -f2-)"
      [[ -n "$img" ]] || img="${POM_BACKEND_IMAGE:-}"
      printf '{"services":{"clob-capture":{"image":"%s"}}}\n' "$img"
      exit 0
    fi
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

# ---------------------------------------------------------------- check-release-run.py
crr() {
  local mode="$1" sha="$2" publish="$3"
  shift 3
  python3 - "$WORK/run.json" "$@" <<'PY'
import json, sys
run = {"id": 9, "repository": {"full_name": "o/r"}, "head_repository": {"full_name": "o/r"},
       "workflow_id": 440216163, "path": ".github/workflows/backend-image.yml", "head_branch": "main",
       "status": "completed", "conclusion": "success", "event": "push", "head_sha": "a" * 40}
for kv in sys.argv[2:]:
    k, v = kv.split("=", 1)
    run[k] = json.loads(v)
json.dump(run, open(sys.argv[1], "w"))
PY
  printf '%b' "$publish" >"$WORK/publish.txt"
  python3 "$DEPLOY/check-release-run.py" "$WORK/run.json" "$WORK/publish.txt" --repo o/r \
    --workflow-id 440216163 --sha "$sha" --mode "$mode"
}
A40="$(printf 'a%.0s' {1..40})"; B40="$(printf 'b%.0s' {1..40})"
expect_ok "release run: automatic push of exactly the SHA" crr automatic "$A40" 'success\n'
expect_fail "release run: automatic SHA mismatch refused" crr automatic "$B40" 'success\n'
expect_fail "release run: another workflow id refused" crr automatic "$A40" 'success\n' 'workflow_id=1'
expect_fail "release run: another workflow file refused" crr automatic "$A40" 'success\n' 'path=".github/workflows/x.yml"'
expect_fail "release run: a fork's run refused" crr automatic "$A40" 'success\n' 'head_repository={"full_name":"evil/r"}'
expect_fail "release run: another branch refused" crr automatic "$A40" 'success\n' 'head_branch="feature"'
expect_fail "release run: pull_request event refused" crr automatic "$A40" 'success\n' 'event="pull_request"'
expect_fail "release run: automatic failed run refused" crr automatic "$A40" 'success\n' 'conclusion="failure"'
expect_fail "release run: running run refused" crr manual "$A40" 'success\n' 'status="in_progress"'
expect_fail "release run: publish skipped refused" crr manual "$A40" 'skipped\n'
expect_fail "release run: no publish job refused" crr manual "$A40" ''
expect_fail "release run: two publish jobs refused" crr manual "$A40" 'success\nsuccess\n'
expect_ok "release run: manual rollback to a push run" crr manual "$A40" 'success\n' 'conclusion="failure"'
expect_fail "release run: manual push run of another SHA refused" crr manual "$B40" 'success\n'
expect_ok "release run: manual workflow_dispatch publish run (artifact binds the SHA)" crr manual "$B40" 'success\n' 'event="workflow_dispatch"'
expect_fail "release run: manual schedule run refused" crr manual "$A40" 'success\n' 'event="schedule"'

# ---------------------------------------------------------------- deploy order rule
gate() {
  local state="$1"
  shift
  env -i PATH="$PATH" HOME="$WORK" POM_PRODUCTION_DEPLOY_LOCK_DIR="$WORK/gate-lock" \
    POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC=5 POM_DEPLOY_STATE_DIR="$state" "$@" \
    bash "$DEPLOY/with-production-deploy-lock.sh" bash "$DEPLOY/production-deploy-order-gate.sh"
}
gate_rc() { local rc=0; gate "$@" >/dev/null 2>&1 || rc=$?; echo "$rc"; }
st="$WORK/gate-state"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T10:00:00Z)" == 0 ]] \
  && pass "order: automatic continues when no manual deploy was recorded" || fail_test "order: first automatic"
[[ "$(gate_rc "$st" DEPLOY_MODE=manual DEPLOY_ORDER_AT=2026-12-13T11:00:00Z DEPLOY_RUN_ID=77 EXPECTED_GIT_SHA_FULL="$A40")" == 0 ]] \
  && pass "order: manual deploy recorded" || fail_test "order: manual not recorded"
[[ "$(stat -c %a "$st/last-manual-deploy")" == 600 && "$(stat -c %a "$st")" == 700 ]] \
  && pass "order: state file 0600 in a 0700 directory" || fail_test "order: state modes"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T10:30:00Z)" == 75 ]] \
  && pass "order: automatic release pushed before the rollback is skipped (75)" || fail_test "order: older automatic not skipped"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T11:00:00Z)" == 75 ]] \
  && pass "order: same second counts as before the rollback" || fail_test "order: same second not skipped"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T11:00:01Z)" == 0 ]] \
  && pass "order: the next push after the rollback deploys" || fail_test "order: newer automatic skipped"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic)" == 1 ]] && pass "order: automatic without a push time refused" || fail_test "order: missing order_at"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT="x';touch $WORK/pwn;'")" == 1 && ! -e "$WORK/pwn" ]] \
  && pass "order: malformed push time refused" || fail_test "order: malformed order_at"
[[ "$(gate_rc "$st" DEPLOY_MODE=other DEPLOY_ORDER_AT=2026-12-13T12:00:00Z)" == 1 ]] && pass "order: unknown mode refused" || fail_test "order: unknown mode"
gate "$st" >/dev/null 2>&1
grep -qE '^requested_at=[0-9]{4}-' "$st/last-manual-deploy" && pass "order: a deploy without a mode counts as manual (operator shell)" \
  || fail_test "order: default mode not manual"
echo "garbage" >"$st/last-manual-deploy"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2030-01-01T00:00:00Z)" == 1 ]] \
  && pass "order: unreadable state stops automatic deploys (fail closed)" || fail_test "order: corrupt state"
rc=0; env -i PATH="$PATH" HOME="$WORK" POM_DEPLOY_STATE_DIR="$st" DEPLOY_MODE=manual bash "$DEPLOY/production-deploy-order-gate.sh" >/dev/null 2>&1 || rc=$?
[[ "$rc" == 1 ]] && pass "order: refuses without the deploy flock" || fail_test "order: ran without the flock"
grep -n 'production-deploy-order-gate.sh' "$DEPLOY/production-deploy-entry.sh" | head -n1 | cut -d: -f1 >"$WORK/gl"
grep -n 'sync-production-deploy-root.sh' "$DEPLOY/production-deploy-entry.sh" | head -n1 | cut -d: -f1 >"$WORK/sl"
[[ "$(cat "$WORK/gl")" -lt "$(cat "$WORK/sl")" ]] && pass "order: checked before the deploy root moves" || fail_test "order: gate after sync"

# ---------------------------------------------------------------- ci-ssh-production-deploy.sh
mkdir -p "$WORK/sshbin"
cat >"$WORK/sshbin/ssh" <<'FAKE'
#!/usr/bin/env bash
cmd="${!#}"
echo "ssh $cmd" >>"$FAKE_SSH_LOG"
if [[ "$cmd" == *production-deploy-entry.sh* ]]; then exit "${FAKE_SSH_RC:-0}"; fi
exit 0
FAKE
printf '#!/usr/bin/env bash\nexit 0\n' >"$WORK/sshbin/scp"
chmod +x "$WORK/sshbin/ssh" "$WORK/sshbin/scp"
cissh() {
  local rel="$1"
  shift
  : >"$WORK/ssh.log"
  : >"$WORK/gh-out"
  env -i PATH="$WORK/sshbin:$PATH" HOME="$WORK" FAKE_SSH_LOG="$WORK/ssh.log" GITHUB_OUTPUT="$WORK/gh-out" \
    GITHUB_RUN_ID=555 DEPLOY_DIR="$rel" PRODUCTION_SSH_HOST=h PRODUCTION_SSH_USER=u PRODUCTION_SSH_PORT=22602 \
    PRODUCTION_SSH_PRIVATE_KEY="-----BEGIN KEY-----
x
-----END KEY-----" PRODUCTION_DEPLOY_ROOT=/srv/pom "$@" bash "$DEPLOY/ci-ssh-production-deploy.sh"
}
make_release "$WORK/rel-ssh"
expect_ok "ci-ssh: automatic deploy" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z
grep -q "DEPLOY_MODE='automatic'" "$WORK/ssh.log" && grep -q "DEPLOY_ORDER_AT='2026-12-13T12:00:00Z'" "$WORK/ssh.log" \
  && grep -q "RECREATE_CAPTURE='0'" "$WORK/ssh.log" \
  && pass "ci-ssh: mode, order time and capture flag reach the host" || fail_test "ci-ssh: host command $(cat "$WORK/ssh.log")"
grep -qx "result=deployed" "$WORK/gh-out" && pass "ci-ssh: reports deployed" || fail_test "ci-ssh: no deployed result"
expect_ok "ci-ssh: host skip (75) ends green" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z FAKE_SSH_RC=75
grep -qx "result=skipped" "$WORK/gh-out" && pass "ci-ssh: host skip reported as skipped" || fail_test "ci-ssh: skip not reported"
expect_fail "ci-ssh: host failure fails the job" cissh "$WORK/rel-ssh" DEPLOY_MODE=manual FAKE_SSH_RC=1
expect_fail "ci-ssh: automatic without order time refused" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic
expect_fail "ci-ssh: automatic capture recreation refused" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z RECREATE_CAPTURE=1
expect_fail "ci-ssh: injected order time refused" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic "DEPLOY_ORDER_AT=2026-12-13T12:00:00Z' ; id ; '"
grep -q "production-deploy-order-gate.sh" "$DEPLOY/ci-ssh-production-deploy.sh" && pass "ci-ssh: ships the order gate to the host" || fail_test "ci-ssh: order gate not shipped"
make_release "$WORK/rel-evil"
echo 'POM_X=$(touch '"$WORK"'/pwned)' >>"$WORK/rel-evil/backend-image.env"
cissh "$WORK/rel-evil" DEPLOY_MODE=manual >/dev/null 2>&1 || true
[[ ! -e "$WORK/pwned" ]] && pass "ci-ssh: the release env is parsed, never executed" || fail_test "ci-ssh: release env executed"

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
grep -qx "POM_CAPTURE_IMAGE=${REPO_IMAGE}:${SHA_SHORT}" "$WORK/cut-capture/root/.env" \
  && grep -qx "POM_CAPTURE_IMAGE_CONFIG_DIGEST=${CONFIG}" "$WORK/cut-capture/root/.env" \
  && pass "cutover: a capture release moves the capture pin to the release" \
  || fail_test "cutover: capture pin not moved to the release"

# F2b: capture pin. A backend deploy must not move the image capture restarts on.
write_env "$WORK/env-prev" "POM_BACKEND_IMAGE=pom-market-backend:previous" \
  "POM_BACKEND_IMAGE_CONFIG_DIGEST=${OTHER_CONFIG}" "POM_REGISTRY_MANIFEST_DIGEST=sha256:$(printf 'f%.0s' {1..64})"
run_cutover_envcase pin-previous "$WORK/env-prev" RECREATE_CAPTURE=0
d="$WORK/cut-pin-previous"
if [[ "$(cut_rc pin-previous)" == 0 ]]; then pass "pin: backend deploy runs"; else fail_test "pin: backend deploy failed"; show_out pin-previous; fi
grep -qx "POM_CAPTURE_IMAGE=pom-market-backend:previous" "$d/root/.env" \
  && grep -qx "POM_CAPTURE_IMAGE_CONFIG_DIGEST=${OTHER_CONFIG}" "$d/root/.env" \
  && grep -qx "POM_CAPTURE_REGISTRY_MANIFEST_DIGEST=sha256:$(printf 'f%.0s' {1..64})" "$d/root/.env" \
  && pass "pin: capture pinned to the image the .env named before the deploy" || fail_test "pin: capture not pinned to the previous image"
grep -qx "POM_BACKEND_IMAGE=${REPO_IMAGE}:${SHA_SHORT}" "$d/root/.env" \
  && pass "pin: backend still moves to the release" || fail_test "pin: backend did not move"
[[ "$(grep -c '^POM_CAPTURE_IMAGE=' "$d/root/.env")" == 1 ]] && pass "pin: one pin line" || fail_test "pin: duplicate pin lines"
if grep -q "up .* clob-capture" "$d/docker.log"; then fail_test "pin: capture recreated"; else pass "pin: capture not recreated"; fi
grep -q "capture_pin=pin-previous image=pom-market-backend:previous" "$d"/snap/*/release.txt \
  && pass "pin: snapshot records the pin" || fail_test "pin: snapshot has no pin record"

write_env "$WORK/env-pinned" "POM_BACKEND_IMAGE=pom-market-backend:previous" \
  "POM_CAPTURE_IMAGE=pom-market-backend:older" "POM_CAPTURE_IMAGE_CONFIG_DIGEST=${OTHER_CONFIG}"
run_cutover_envcase pin-keep "$WORK/env-pinned" RECREATE_CAPTURE=0
d="$WORK/cut-pin-keep"
if [[ "$(cut_rc pin-keep)" == 0 ]]; then pass "pin: deploy with an existing pin runs"; else fail_test "pin: existing pin deploy failed"; show_out pin-keep; fi
grep -qx "POM_CAPTURE_IMAGE=pom-market-backend:older" "$d/root/.env" \
  && grep -qx "POM_CAPTURE_IMAGE_CONFIG_DIGEST=${OTHER_CONFIG}" "$d/root/.env" \
  && pass "pin: an existing pin is kept" || fail_test "pin: existing pin changed"

run_cutover_envcase pin-recreate "$WORK/env-pinned" RECREATE_CAPTURE=1
d="$WORK/cut-pin-recreate"
if [[ "$(cut_rc pin-recreate)" == 0 ]]; then pass "pin: capture release over an old pin runs"; else fail_test "pin: capture release over an old pin failed"; show_out pin-recreate; fi
grep -qx "POM_CAPTURE_IMAGE=${REPO_IMAGE}:${SHA_SHORT}" "$d/root/.env" \
  && pass "pin: capture release replaces an old pin" || fail_test "pin: old pin survived a capture release"

mkdir -p "$WORK/sup-home/.config/pommarket"
write_env "$WORK/sup-home/.config/pommarket/capture-supervisor.env"
run_cutover_full pin-supervisor "$WORK/sup-home" "$WORK/env-prev" RECREATE_CAPTURE=0
d="$WORK/cut-pin-supervisor"
if [[ "$(cut_rc pin-supervisor)" == 0 ]]; then pass "pin: deploy with a supervisor env runs"; else fail_test "pin: supervisor env deploy failed"; show_out pin-supervisor; fi
if grep -q "^POM_CAPTURE" "$d/home/.config/pommarket/capture-supervisor.env"; then
  fail_test "pin: pin written to the supervisor env (its process env would override)"
else
  pass "pin: the pin stays out of the supervisor env"
fi

run_cutover_envcase pin-missing "$WORK/env-prev" RECREATE_CAPTURE=0 FAKE_MISSING_IMAGE=pom-market-backend:previous
d="$WORK/cut-pin-missing"
if [[ "$(cut_rc pin-missing)" == 0 ]]; then fail_test "pin: missing pinned image should fail"; show_out pin-missing; fi
if grep -qE " up |pg_dump" "$d/docker.log"; then fail_test "pin: missing pinned image changed services"; else pass "pin: missing pinned image fails before any change"; fi
cmp -s "$WORK/env-prev" "$d/root/.env" && pass "pin: missing pinned image leaves .env untouched" || fail_test "pin: .env changed"
grep -q "recreate_capture=true" "$d/out" && pass "pin: failure names the capture release path" || fail_test "pin: unclear failure"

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
