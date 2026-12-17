#!/usr/bin/env bash
# Regression tests for the production release/deploy gates. No network, no real docker:
# every docker call goes to a fake on PATH that records what it was asked to do.
#
#   A. workflows: publishing never deploys; deploy follows a successful main push (switch,
#      tip of main) or an approved manual dispatch with a confirmed SHA; every deploy updates
#      every component (no capture switch); frontends are built and published with the
#      backend; resolve-deploy-request.sh
#   B. verify-deploy-authorization.sh and verify-release-manifest.sh (v2: all components)
#   C. check-production-env.sh (names only, never values)
#   D. validate-backend-image-compose.sh refuses build: / pull_policy on backend and frontends
#   E. push-backend-image.sh tag immutability
#   F. production-remote-cutover.sh: one release for api, worker, replay worker, capture,
#      capture supervisor, admin and user; stale capture pins removed; preflight fails before
#      anything running changes; a failure after a change is degraded, never success; the
#      component table checks the running state; PAPER data paths untouched
#   G. deploy order: older automatic releases never overwrite newer ones; pushes converge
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
  && pass "workflow gates: publish never deploys; deploy is automatic (tip of main) or approved manual; no capture switch; frontends built with the release" \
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
    if "recreate_capture" in inputs:
        errors.append("recreate_capture must not exist: every deploy updates capture")
    if re.search(r"RECREATE_CAPTURE|recreate_capture|MANUAL_RECREATE", deploy_text):
        errors.append("production-deploy.yml must not carry a capture switch")
    perms = deploy.get("permissions") or {}
    if any(v not in ("read", "none") for v in perms.values()):
        errors.append(f"deploy workflow permissions must be read-only, got {perms}")
    job = deploy["jobs"]["deploy-production"]
    # One set of SSH secrets: the deploy job always runs in production-deploy. A manual run is
    # approved first by the manual-approval job in production-capture (reviewer), which holds
    # no secrets, runs no repository code and cannot reach the host.
    if job.get("environment") != "production-deploy":
        errors.append(f"deploy job must always run in production-deploy, got {job.get('environment')}")
    if job.get("needs") not in ("manual-approval", ["manual-approval"]):
        errors.append("deploy job must need manual-approval")
    if set(deploy.get("jobs") or {}) != {"manual-approval", "deploy-production"}:
        errors.append(f"unexpected jobs {sorted(deploy.get('jobs') or {})}")
    gate = (deploy.get("jobs") or {}).get("manual-approval") or {}
    if gate.get("environment") != "production-capture":
        errors.append("manual-approval must run in the production-capture environment (required reviewer)")
    if gate.get("permissions") != {}:
        errors.append("manual-approval must have no token permissions")
    gcond = " ".join(str(gate.get("if", "")).split())
    for needle in ("github.event_name == 'workflow_dispatch'", "github.ref == 'refs/heads/main'",
                   "vars.PRODUCTION_MANUAL_DEPLOY_ENABLED == 'true'"):
        if needle not in gcond:
            errors.append(f"manual-approval if: missing {needle}")
    if "workflow_run" in gcond:
        errors.append("manual-approval must never hold an automatic deploy")
    gtext = str(gate.get("steps", ""))
    if "secrets." in gtext or "actions/checkout" in gtext or "ssh" in gtext.lower() or "scripts/" in gtext:
        errors.append("manual-approval must not read secrets, check out code or reach the host")
    jcond = " ".join(str(job.get("if", "")).split())
    for needle in ("!cancelled()", "needs.manual-approval.result == 'success'",
                   "needs.manual-approval.result == 'skipped'"):
        if needle not in jcond:
            errors.append(f"deploy job if: missing {needle}")
    if re.search(r"always\(\)", jcond):
        errors.append("deploy job must not use always(): a cancelled run must not deploy")
    gate_step = next((s for s in job.get("steps") or [] if s.get("name") == "Check the manual approval"), None)
    if gate_step is None:
        errors.append("deploy job must re-check the manual approval in a step")
    else:
        genv = gate_step.get("env") or {}
        if genv.get("APPROVAL_RESULT") != "${{ needs.manual-approval.result }}" \
                or "workflow_dispatch" not in str(gate_step.get("run", "")) \
                or "exit 1" not in str(gate_step.get("run", "")):
            errors.append("the approval step must fail a manual deploy without a successful approval")
    # backend-image.yml: the frontends of the same commit are built, published and checked.
    bjobs = backend.get("jobs") or {}
    fe = bjobs.get("frontend-images") or {}
    fe_text = str(fe)
    for needle in ("docker/admin.Dockerfile", "docker/user.Dockerfile", "GIT_SHA_FULL=${{ needs.resolve-release-source.outputs.sha_full }}",
                   "ci-package-frontend-images.sh", "pom-frontend-release-"):
        if needle not in fe_text:
            errors.append(f"frontend-images job: missing {needle}")
    if "ref': '${{ needs.resolve-release-source.outputs.sha_full }}" not in fe_text:
        errors.append("frontend-images must build the resolved release commit")
    pub = bjobs.get("publish-registry") or {}
    if "frontend-images" not in (pub.get("needs") or []):
        errors.append("publish-registry must need frontend-images")
    pcond = " ".join(str(pub.get("if", "")).split())
    if pcond.count("needs.frontend-images.result == 'success'") != 2:
        errors.append("publish-registry must require frontend-images success on push and on dispatch")
    pub_text = str(pub.get("steps"))
    for needle in ("push-frontend-image.sh admin", "push-frontend-image.sh user", "check-anonymous-pull.sh",
                   "REQUIRE_PUBLISHED=1 bash scripts/deploy/verify-release-manifest.sh"):
        if needle not in pub_text:
            errors.append(f"publish-registry: missing {needle}")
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
                or "MANUAL_RECREATE" in renv:
            errors.append("resolve step inputs are wrong")
    except ValueError as exc:
        errors.append(f"missing step: {exc}")
    for step in steps:
        if "RECREATE_CAPTURE" in (step.get("env") or {}):
            errors.append(f"step {step.get('name')} passes RECREATE_CAPTURE; capture is always updated")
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
  && grep -qx "git_sha=$tip_sha" <<<"$out" && ! grep -q "^recreate_capture=" <<<"$out" \
  && grep -qx "order_at=2026-12-13T12:00:00Z" <<<"$out" \
  && pass "resolve: automatic deploy of the tip of main, ordered by its push time" || fail_test "resolve: automatic tip: $out"
out="$(resolve EVENT_NAME=workflow_run AUTO_RUN_ID=41 AUTO_SHA="$old_sha" AUTO_CREATED_AT=2026-12-13T11:00:00Z)"
grep -qx "deploy=false" <<<"$out" && grep -q "^reason=superseded" <<<"$out" \
  && pass "resolve: an overtaken or re-run old release is skipped" || fail_test "resolve: stale not skipped: $out"
out="$(resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha" AUTO_CREATED_AT=2026-12-13T12:00:00Z MANUAL_RECREATE=0)"
! grep -q "recreate_capture" <<<"$out" && pass "resolve: no capture switch is resolved (capture is always updated)" || fail_test "resolve: capture switch leaked"
expect_fail "resolve: automatic non-numeric run id refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=x AUTO_SHA="$tip_sha"
expect_fail "resolve: automatic without the push time refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha"
expect_fail "resolve: automatic malformed push time refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="$tip_sha" AUTO_CREATED_AT="2026-12-13 12:00"
expect_fail "resolve: automatic short SHA refused" resolve EVENT_NAME=workflow_run AUTO_RUN_ID=42 AUTO_SHA="${tip_sha:0:12}"
expect_fail "resolve: unresolvable main refused" env RELEASE_MAIN_REF=refs/heads/nope bash -c "cd '$rgit' && EVENT_NAME=workflow_run AUTO_RUN_ID=1 AUTO_SHA=$tip_sha bash '$DEPLOY/resolve-deploy-request.sh'"
out="$(resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$old_sha" MANUAL_REASON="rollback")"
grep -qx "deploy=true" <<<"$out" && grep -qx "mode=manual" <<<"$out" && grep -qx "git_sha=$old_sha" <<<"$out" \
  && grep -qx "reason=manual: rollback" <<<"$out" \
  && pass "resolve: manual dispatch of an older release (rollback)" || fail_test "resolve: manual: $out"
out="$(resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_REASON="redeploy")"
grep -qE "^order_at=[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$" <<<"$out" && pass "resolve: manual is ordered by its start time" || fail_test "resolve: manual order_at: $out"
expect_fail "resolve: manual without a reason refused" resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_REASON="  "
expect_fail "resolve: manual uppercase SHA refused" resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="${tip_sha^^}" MANUAL_REASON=x
expect_fail "resolve: other events refused" resolve EVENT_NAME=push
out="$(resolve EVENT_NAME=workflow_dispatch MANUAL_RUN_ID=7 MANUAL_SHA="$tip_sha" MANUAL_REASON=$'a\nmode=automatic\ngit_sha=x')"
[[ "$(grep -c '^mode=' <<<"$out")" == 1 && "$(grep -c '^git_sha=' <<<"$out")" == 1 ]] && grep -qx "mode=manual" <<<"$out" \
  && pass "resolve: a newline in the reason cannot forge an output" || fail_test "resolve: output forged: $out"

# ---------------------------------------------------------------- B. release identity
# Release fixtures. A supervisor executable is a small text file in these tests: its sha256
# is what the release manifest names and what the cutover installs.
ADMIN_REPO="ghcr.io/example/pom-market-admin"
USER_REPO="ghcr.io/example/pom-market-user"
ADMIN_CONFIG="sha256:$(printf '1%.0s' {1..64})"
ADMIN_MANIFEST="sha256:$(printf '2%.0s' {1..64})"
USER_CONFIG="sha256:$(printf '3%.0s' {1..64})"
USER_MANIFEST="sha256:$(printf '4%.0s' {1..64})"
SUP_RELEASE_CONTENT="fake-pom-capture-supervisor-release-binary"
SUP_OLD_CONTENT="fake-pom-capture-supervisor-old-binary"
SUP_RELEASE_SHA="$(printf '%s' "$SUP_RELEASE_CONTENT" | sha256sum | awk '{print $1}')"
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
POM_ADMIN_REGISTRY_IMAGE=${ADMIN_REPO}
POM_ADMIN_IMAGE=${ADMIN_REPO}:${SHA_SHORT}
POM_ADMIN_IMAGE_CONFIG_DIGEST=${ADMIN_CONFIG}
POM_ADMIN_REGISTRY_MANIFEST_DIGEST=${ADMIN_MANIFEST}
POM_USER_REGISTRY_IMAGE=${USER_REPO}
POM_USER_IMAGE=${USER_REPO}:${SHA_SHORT}
POM_USER_IMAGE_CONFIG_DIGEST=${USER_CONFIG}
POM_USER_REGISTRY_MANIFEST_DIGEST=${USER_MANIFEST}
EOF
  python3 - "$dir/release-manifest.json" "$run_id" "$manifest_digest" <<PY
import json, sys
out, run_id, md = sys.argv[1:4]
exe = {n: {"sha256": "a" * 64} for n in ("pom-api", "pom-worker", "pom-historical-replay-worker", "pom-clob-capture")}
exe["pom-capture-supervisor"] = {"sha256": "${SUP_RELEASE_SHA}"}
fronts = {
  "admin": {"reference": "${ADMIN_REPO}:${SHA_SHORT}", "registry_repository": "${ADMIN_REPO}",
            "config_digest": "${ADMIN_CONFIG}", "platform_manifest_digest": "${ADMIN_MANIFEST}"},
  "user": {"reference": "${USER_REPO}:${SHA_SHORT}", "registry_repository": "${USER_REPO}",
           "config_digest": "${USER_CONFIG}", "platform_manifest_digest": "${USER_MANIFEST}"},
}
deploy_env = {"POM_BACKEND_IMAGE": "${REPO_IMAGE}:${SHA_SHORT}", "POM_BACKEND_IMAGE_CONFIG_DIGEST": "${CONFIG}",
              "POM_BACKEND_IMAGE_DIGEST": "${CONFIG}", "POM_REGISTRY_MANIFEST_DIGEST": md,
              "POM_GIT_SHA": "${SHA_SHORT}", "POM_GIT_SHA_FULL": "${SHA_FULL}"}
for app, b in fronts.items():
    up = app.upper()
    deploy_env.update({f"POM_{up}_IMAGE": b["reference"], f"POM_{up}_REGISTRY_IMAGE": b["registry_repository"],
                       f"POM_{up}_IMAGE_CONFIG_DIGEST": b["config_digest"],
                       f"POM_{up}_REGISTRY_MANIFEST_DIGEST": b["platform_manifest_digest"]})
components = {r: {"artifact": "backend_image", "recreated_by_deploy": True}
              for r in ("migrate", "api", "worker", "historical-replay-worker", "clob-capture")}
components["capture-supervisor"] = {"artifact": "backend_image_host_binary", "recreated_by_deploy": True}
components["admin"] = {"artifact": "admin_image", "recreated_by_deploy": True}
components["user"] = {"artifact": "user_image", "recreated_by_deploy": True}
doc = {
  "schema": "pom-market-release-manifest/v2",
  "git": {"sha_full": "${SHA_FULL}", "sha_short": "${SHA_SHORT}"},
  "image": {"reference": "${REPO_IMAGE}:${SHA_SHORT}", "registry_repository": "${REPO_IMAGE}",
            "config_digest": "${CONFIG}", "platform_manifest_digest": md or None},
  "executables": exe,
  "deploy_env": deploy_env,
  "components": components,
  "frontends": fronts,
  "ci": {"workflow_run_id": run_id},
}
json.dump(doc, open(out, "w"), indent=2)
PY
}

make_release "$WORK/rel"
make_release "$WORK/rel-unpublished" 111 ""
sed -i 's/^POM_REGISTRY_MANIFEST_DIGEST=.*/POM_REGISTRY_MANIFEST_DIGEST=/' "$WORK/rel-unpublished/backend-image.env"

auth() { DEPLOY_DIR="$1" RELEASE_RUN_ID="$2" CONFIRM_GIT_SHA="$3" bash "$DEPLOY/verify-deploy-authorization.sh"; }
expect_ok "authorization: matching run id + full sha" auth "$WORK/rel" 111 "$SHA_FULL"
expect_fail "authorization: wrong sha refused" auth "$WORK/rel" 111 "fedcba9876543210fedcba9876543210fedcba98"
expect_fail "authorization: short sha refused" auth "$WORK/rel" 111 "$SHA_SHORT"
expect_fail "authorization: non-numeric run id refused" auth "$WORK/rel" "latest" "$SHA_FULL"
expect_fail "authorization: run id not the publishing run refused" auth "$WORK/rel" 222 "$SHA_FULL"
# Scenario 6: a release without one of its components cannot be deployed.
make_release "$WORK/rel-noadmin"
sed -i '/^POM_ADMIN_/d' "$WORK/rel-noadmin/backend-image.env"
python3 - "$WORK/rel-noadmin/release-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]; d = json.load(open(p)); d["frontends"].pop("admin")
for k in [k for k in d["deploy_env"] if k.startswith("POM_ADMIN_")]:
    d["deploy_env"].pop(k)
json.dump(d, open(p, "w"))
PY
expect_fail "authorization: release without the admin image refused (missing component)" auth "$WORK/rel-noadmin" 111 "$SHA_FULL"
make_release "$WORK/rel-v1"
python3 - "$WORK/rel-v1/release-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]; d = json.load(open(p)); d["schema"] = "pom-market-release-manifest/v1"; json.dump(d, open(p, "w"))
PY
expect_fail "authorization: v1 release (before the unified deploy) refused" auth "$WORK/rel-v1" 111 "$SHA_FULL"
make_release "$WORK/rel-nosup"
python3 - "$WORK/rel-nosup/release-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]; d = json.load(open(p)); d["executables"].pop("pom-capture-supervisor"); json.dump(d, open(p, "w"))
PY
expect_fail "manifest: release without the supervisor executable refused" \
  env REQUIRE_PUBLISHED=1 bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-nosup/release-manifest.json" "$WORK/rel-nosup/backend-image.env"
make_release "$WORK/rel-skipcap"
python3 - "$WORK/rel-skipcap/release-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]; d = json.load(open(p)); d["components"]["clob-capture"]["recreated_by_deploy"] = "only_when_RECREATE_CAPTURE=1"; json.dump(d, open(p, "w"))
PY
expect_fail "manifest: a component left out of the deploy refused (capture not skipped)" \
  bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-skipcap/release-manifest.json" "$WORK/rel-skipcap/backend-image.env"
make_release "$WORK/rel-fe-tag"
python3 - "$WORK/rel-fe-tag/release-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]; d = json.load(open(p))
d["frontends"]["user"]["reference"] = d["frontends"]["user"]["registry_repository"] + ":prod"
d["deploy_env"]["POM_USER_IMAGE"] = d["frontends"]["user"]["reference"]
json.dump(d, open(p, "w"))
PY
sed -i 's#^POM_USER_IMAGE=.*#POM_USER_IMAGE='"$USER_REPO"':prod#' "$WORK/rel-fe-tag/backend-image.env"
expect_fail "manifest: a frontend on a mutable tag refused" \
  env REQUIRE_PUBLISHED=1 bash "$DEPLOY/verify-release-manifest.sh" "$WORK/rel-fe-tag/release-manifest.json" "$WORK/rel-fe-tag/backend-image.env"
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
  create) echo "cid-extract"; exit 0 ;;
  image)
    if [[ "$args" == *"{{.Id}}"* ]]; then echo "$FAKE_CONFIG"; fi
    if [[ "$args" == *"image.revision"* ]]; then echo "${FAKE_REVISION:-}"; exit 0; fi
    # FAKE_MISSING_IMAGE: an image that is not on this host.
    if [[ -n "${FAKE_MISSING_IMAGE:-}" && "$2" == inspect && "$args" == *" ${FAKE_MISSING_IMAGE} "* ]]; then exit 1; fi
    exit 0 ;;
  tag|pull|run|wait) [[ "$1" == wait ]] && echo 0; exit 0 ;;
  cp)
    dest="${!#}"; mkdir -p "$(dirname "$dest")"
    if [[ "$2" == *:/usr/local/bin/pom-capture-supervisor ]]; then printf '%s' "${FAKE_SUP_IMAGE_CONTENT:-}" >"$dest"
    elif [[ "$2" == coolify:*/.env && -n "${FAKE_COOLIFY_ENV:-}" ]]; then cat "$FAKE_COOLIFY_ENV" >"$dest"
    elif [[ "$2" == coolify:*/docker-compose.yaml ]]; then
      cat >"$dest" <<'YAML'
services:
    api:
        image: '${POM_BACKEND_IMAGE:?x}'
        build:
            context: .
    admin:
        build:
            context: .
        image: 'pom-market-admin:prod'
    user:
        build:
            context: .
        image: 'pom-market-user:prod'
YAML
    else : >"$dest"; fi
    exit 0 ;;
  ps)
    if [[ "$args" == *"{{.Names}}"* && "$args" == *"com.docker.compose.service="* ]]; then
      # verify-release-components.py: container names of one compose service. Names are
      # stable when a supervised capture container is recreated.
      svc="${args##*com.docker.compose.service=}"; svc="${svc%% *}"
      [[ " ${FAKE_MISSING_SERVICES:-} " == *" $svc "* ]] && exit 0
      echo "name-${svc}"
      [[ " ${FAKE_DUP_SERVICES:-} " == *" $svc "* ]] && echo "name-${svc}-old"
      exit 0
    fi
    if [[ "$args" == *"{{.ID}}"* && "$args" == *"com.docker.compose.service="* ]]; then
      svc="${args##*com.docker.compose.service=}"; svc="${svc%% *}"
      [[ " ${FAKE_MISSING_SERVICES:-} " == *" $svc "* ]] && exit 0
      echo "cid-${svc}"
      [[ " ${FAKE_DUP_SERVICES:-} " == *" $svc "* ]] && echo "cid-${svc}-old"
      exit 0
    fi
    if [[ "$args" == *"label=coolify.managed=true"* ]]; then
      [[ "${FAKE_COOLIFY_MANAGED:-0}" == 1 ]] && echo "api-coolify-managed"
      exit 0
    fi
    if [[ "$args" == *"service=clob-capture"* ]]; then echo "pom-market-capture-clob-capture-1"; exit 0; fi
    if [[ "$args" == *"service=postgres"* ]]; then echo "postgres-test-1"; exit 0; fi
    printf 'api-1\nworker-1\npom-market-capture-clob-capture-1\n'; exit 0 ;;
  inspect)
    if [[ "$args" == *"{{.State.ExitCode}}"* ]]; then
      # verify-release-components.py: name|image|status|exit|health|revision of name-<service>.
      svc="${2#name-}"; svc="${svc%-old}"
      # docker inspect --format errors on a container without a healthcheck when the format
      # reads .State.Health directly (map has no entry for key "Health"). The capture and the
      # one-shot migrate have no healthcheck; emulate Docker so a revert to that format fails.
      if [[ "$args" == *'{{if .State.Health}}'* && ( "$svc" == migrate || "$svc" == clob-capture ) ]]; then
        echo 'template parsing error: template: :1: map has no entry for key "Health"' >&2
        exit 1
      fi
      case "$svc" in
        admin) img="$FAKE_ADMIN_RUNNING" ;;
        user) img="$FAKE_USER_RUNNING" ;;
        clob-capture) if grep -qx capture-recreated "$state" 2>/dev/null; then img="$FAKE_RUNNING"; else img="$FAKE_OLD_RUNNING"; fi ;;
        *) img="$FAKE_RUNNING" ;;
      esac
      [[ " ${FAKE_STALE_SERVICES:-} " == *" $svc "* || "$2" == *-old ]] && img="$FAKE_OLD_RUNNING"
      rev="${FAKE_REVISION:-}"
      [[ " ${FAKE_OLD_REVISION_SERVICES:-} " == *" $svc "* ]] && rev="0000000000000000000000000000000000000000"
      case "$svc" in
        migrate) echo "$2|$img|exited|0|none|$rev" ;;
        clob-capture) echo "$2|$img|running|0|none|$rev" ;;
        *) echo "$2|$img|running|0|healthy|$rev" ;;
      esac
      exit 0
    fi
    if [[ "$args" == *"{{.Id}} {{.Image}}"* ]]; then
      if grep -qx capture-recreated "$state" 2>/dev/null; then echo "capture-new img"; else echo "capture-old img"; fi
      exit 0
    fi
    if [[ "$args" == *"State.Status"* ]]; then echo running; exit 0; fi
    echo "/$2 image=sha256:old"; exit 0 ;;
  exec)
    if [[ "$args" == *"CONFIRM_LIVE_TRADING"* ]]; then exit "${FAKE_CLT_RC:-0}"; fi
    if [[ "$args" == *" psql "* ]]; then echo 1000; fi
    if [[ "$args" == *" pg_isready "* && "${FAKE_PG_DOWN:-0}" == 1 ]]; then exit 1; fi
    exit 0 ;;
  compose)
    if [[ "$args" == *" config --format json"* && "$args" == *" -p pom-market-capture "* ]]; then
      # The capture compose: ${POM_BACKEND_IMAGE}, process env first, then the --env-file,
      # like docker compose. FAKE_CAPTURE_COMPOSE_IMAGE: a compose file naming another image.
      envf=""; prev=""
      for a in "$@"; do [[ "$prev" == --env-file ]] && envf="$a"; prev="$a"; done
      img="${POM_BACKEND_IMAGE:-}"
      [[ -n "$img" || -z "$envf" ]] || img="$(grep -E '^POM_BACKEND_IMAGE=' "$envf" | tail -n1 | cut -d= -f2-)"
      printf '{"services":{"clob-capture":{"image":"%s"}}}\n' "${FAKE_CAPTURE_COMPOSE_IMAGE:-$img}"
      exit 0
    fi
    if [[ "$args" == *" config --format json"* ]]; then
      img="${FAKE_COMPOSE_IMAGE:-$POM_BACKEND_IMAGE}"
      printf '{"services":{"migrate":{"image":"%s"},"api":{"image":"%s"},"worker":{"image":"%s"},"historical-replay-worker":{"image":"%s"},"admin":{"image":"%s"},"user":{"image":"%s"}}}\n' \
        "$img" "$img" "$img" "$img" "${FAKE_ADMIN_COMPOSE_REF:-${POM_ADMIN_IMAGE:-}}" "${FAKE_USER_COMPOSE_REF:-${POM_USER_IMAGE:-}}"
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

# Fake systemctl --user for the capture supervisor unit. It plays the supervisor too: on start
# it "runs" the installed binary (copied to $POM_PROC_ROOT/4242/exe) and writes the /health and
# /status answers that the real supervisor would give, reading POM_BACKEND_IMAGE from the repo
# .env like the real one (a POM_CAPTURE_IMAGE pin is ignored, as in the supervisor code).
cat >"$FAKEBIN/systemctl" <<'FAKE'
#!/usr/bin/env bash
echo "systemctl $*" >>"$FAKE_LOG"
[[ "$1" == --user ]] && shift
cmd="$1"; shift
bin="$HOME/.local/bin/pom-capture-supervisor"
case "$cmd" in
  show)
    if [[ " $* " == *" ExecStart "* ]]; then
      echo "ExecStart={ path=${FAKE_SUP_EXEC_PATH:-$bin} ; argv[]=${FAKE_SUP_EXEC_PATH:-$bin} ; ignore_errors=no }"
      exit 0
    fi
    if [[ -f "$POM_SUPERVISOR_FAKE_DIR/stopped" ]]; then echo "ActiveState=inactive"; echo "MainPID=0"
    else echo "ActiveState=active"; echo "MainPID=4242"; fi
    exit 0 ;;
  stop)
    touch "$POM_SUPERVISOR_FAKE_DIR/stopped"
    rm -f "$POM_SUPERVISOR_FAKE_DIR/health.json" "$POM_SUPERVISOR_FAKE_DIR/status.json"
    exit 0 ;;
  start)
    [[ "${FAKE_SUP_START_FAIL:-0}" == 1 ]] && exit 1
    rm -f "$POM_SUPERVISOR_FAKE_DIR/stopped"
    mkdir -p "$POM_PROC_ROOT/4242"
    cp "$bin" "$POM_PROC_ROOT/4242/exe"
    expected="$(grep -E '^POM_BACKEND_IMAGE=' "$POM_DEPLOY_ROOT/.env" | tail -n1 | cut -d= -f2-)"
    [[ -z "${FAKE_SUP_EXPECTS:-}" ]] || expected="$FAKE_SUP_EXPECTS"
    if grep -qx capture-recreated "$FAKE_STATE" 2>/dev/null; then running="$FAKE_RUNNING"; else running="$FAKE_OLD_RUNNING"; fi
    [[ -z "${FAKE_SUP_SEES:-}" ]] || running="$FAKE_SUP_SEES"
    mismatch=true
    [[ "$running" == "$FAKE_RUNNING" && "$expected" == "${FAKE_RELEASE_IMAGE}" ]] && mismatch=false
    echo '{"status":"ok"}' >"$POM_SUPERVISOR_FAKE_DIR/health.json"
    printf '{"supervisor":{"desired":"running"},"backend_image":{"expected_image":"%s","running_container_image":"%s","digest_mismatch":%s,"stale_capture_pin_ignored":null},"capture":{"recorder":{"state":"%s","heartbeat_age_ms":%s,"reason":"%s"}}}\n' \
      "$expected" "$running" "$mismatch" "${FAKE_SUP_RECORDER:-running}" "${FAKE_SUP_HEARTBEAT_MS:-1000}" "${FAKE_SUP_RECORDER_REASON:-}" >"$POM_SUPERVISOR_FAKE_DIR/status.json"
    exit 0 ;;
esac
exit 0
FAKE
chmod +x "$FAKEBIN/systemctl"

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

# ---------------------------------------------------------------- G. deploy order rule
# A bare "origin" whose main the gate reads with git ls-remote, and a deploy root cloned from it.
G_ORIGIN="$WORK/gate-origin.git"
G_ROOT="$WORK/gate-root"
git init -q --bare "$G_ORIGIN"
git init -q "$G_ROOT"
git -C "$G_ROOT" remote add origin "$G_ORIGIN"
gcommit() { git -C "$G_ROOT" -c user.email=t@t -c user.name=t commit -q --allow-empty -m "$1"; git -C "$G_ROOT" rev-parse HEAD; }
push_main() { git -C "$G_ROOT" push -q -f origin "$1:refs/heads/main"; }
G1="$(gcommit push1)"; G2="$(gcommit push2)"; G3="$(gcommit push3)"
push_main "$G1"
gate() {
  local state="$1"
  shift
  env -i PATH="$PATH" HOME="$WORK" POM_PRODUCTION_DEPLOY_LOCK_DIR="$WORK/gate-lock" \
    POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC=5 POM_DEPLOY_STATE_DIR="$state" POM_DEPLOY_ROOT="$G_ROOT" "$@" \
    bash "$DEPLOY/with-production-deploy-lock.sh" bash "$DEPLOY/production-deploy-order-gate.sh"
}
gate_rc() { local rc=0; gate "$@" >/dev/null 2>&1 || rc=$?; echo "$rc"; }
auto() { echo DEPLOY_MODE=automatic DEPLOY_ORDER_AT="$1" EXPECTED_GIT_SHA_FULL="$2"; }
st="$WORK/gate-state"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:00:00Z "$G1"))" == 0 ]] \
  && pass "order: automatic continues when nothing was recorded" || fail_test "order: first automatic"
[[ "$(stat -c %a "$st/last-automatic-deploy")" == 600 ]] && grep -qx "git_sha=$G1" "$st/last-automatic-deploy" \
  && pass "order: automatic deploy recorded (0600)" || fail_test "order: automatic not recorded"
# Scenario 9: sequential pushes converge on the latest commit.
push_main "$G2"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:05:00Z "$G2"))" == 0 ]] \
  && pass "order: the next push deploys" || fail_test "order: second push not deployed"
push_main "$G3"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:05:00Z "$G2"))" == 75 ]] \
  && pass "order: a release overtaken by a newer push is skipped on the host (tip of main)" || fail_test "order: overtaken release deployed"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:09:00Z "$G3"))" == 0 ]] \
  && grep -qx "git_sha=$G3" "$st/last-automatic-deploy" \
  && pass "order: three pushes converge on the latest commit" || fail_test "order: pushes did not converge"
# Scenario 8: an old workflow (delayed or re-run) cannot overwrite a newer release, even if
# main was moved back to it.
push_main "$G1"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:00:00Z "$G1"))" == 75 ]] \
  && pass "order: an older automatic release never overwrites a newer deployed one" || fail_test "order: older automatic overwrote newer"
push_main "$G3"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:09:00Z "$G3"))" == 0 ]] \
  && pass "order: the same push may deploy again (re-run of a failed deploy)" || fail_test "order: same push re-run refused"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T10:10:00Z EXPECTED_GIT_SHA_FULL="$G3" POM_DEPLOY_ROOT="$WORK/nowhere")" == 1 ]] \
  && pass "order: origin/main unreadable stops an automatic deploy (fail closed)" || fail_test "order: unreadable main"
[[ "$(gate_rc "$st" DEPLOY_MODE=manual DEPLOY_ORDER_AT=2026-12-13T11:00:00Z DEPLOY_RUN_ID=77 EXPECTED_GIT_SHA_FULL="$A40")" == 0 ]] \
  && pass "order: manual deploy recorded" || fail_test "order: manual not recorded"
[[ "$(stat -c %a "$st/last-manual-deploy")" == 600 && "$(stat -c %a "$st")" == 700 ]] \
  && pass "order: state file 0600 in a 0700 directory" || fail_test "order: state modes"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T10:30:00Z "$G3"))" == 75 ]] \
  && pass "order: automatic release pushed before the rollback is skipped (75)" || fail_test "order: older automatic not skipped"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T11:00:00Z "$G3"))" == 75 ]] \
  && pass "order: same second counts as before the rollback" || fail_test "order: same second not skipped"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2026-12-13T11:00:01Z "$G3"))" == 0 ]] \
  && pass "order: the next push after the rollback deploys" || fail_test "order: newer automatic skipped"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic EXPECTED_GIT_SHA_FULL="$G3")" == 1 ]] && pass "order: automatic without a push time refused" || fail_test "order: missing order_at"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z)" == 1 ]] && pass "order: automatic without the release SHA refused" || fail_test "order: missing sha"
[[ "$(gate_rc "$st" DEPLOY_MODE=automatic DEPLOY_ORDER_AT="x';touch $WORK/pwn;'" EXPECTED_GIT_SHA_FULL="$G3")" == 1 && ! -e "$WORK/pwn" ]] \
  && pass "order: malformed push time refused" || fail_test "order: malformed order_at"
[[ "$(gate_rc "$st" DEPLOY_MODE=other DEPLOY_ORDER_AT=2026-12-13T12:00:00Z)" == 1 ]] && pass "order: unknown mode refused" || fail_test "order: unknown mode"
gate "$st" >/dev/null 2>&1
grep -qE '^requested_at=[0-9]{4}-' "$st/last-manual-deploy" && pass "order: a deploy without a mode counts as manual (operator shell)" \
  || fail_test "order: default mode not manual"
echo "garbage" >"$st/last-manual-deploy"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2030-01-01T00:00:00Z "$G3"))" == 1 ]] \
  && pass "order: unreadable manual state stops automatic deploys (fail closed)" || fail_test "order: corrupt state"
rm -f "$st/last-manual-deploy"
echo "garbage" >"$st/last-automatic-deploy"
# shellcheck disable=SC2046
[[ "$(gate_rc "$st" $(auto 2030-01-01T00:00:00Z "$G3"))" == 1 ]] \
  && pass "order: unreadable automatic state stops automatic deploys (fail closed)" || fail_test "order: corrupt automatic state"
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
case "$cmd" in
  *"test -f"*run-deploy.sh*) exit "${FAKE_SSH_STAGE_RC:-0}" ;;
  *"test -f"*finished*) exit "${FAKE_SSH_FINISHED_RC:-1}" ;;
  *"cat"*exit_code*) printf '%s\n' "${FAKE_REMOTE_EXIT:-0}"; exit 0 ;;
  *"rm -rf"*) exit 0 ;;
  *"chmod +x"*) exit 0 ;;
  *"bash '"*run-deploy.sh*) exit "${FAKE_SSH_RC:-0}" ;;
  *"ls -1dt"*) exit 0 ;;
esac
exit 0
FAKE
cat >"$WORK/sshbin/scp" <<'FAKE'
#!/usr/bin/env bash
mkdir -p "$FAKE_SCP_DIR"
args=("$@")
dest="${args[${#args[@]}-1]}"
dest_path="${dest#*:}"
if [[ "$dest_path" == */ ]]; then dest_path=""; else dest_path="$(basename "$dest_path")"; fi
for ((i=0; i<${#args[@]}-1; i++)); do
  [[ -f "${args[$i]}" ]] || continue
  name="$dest_path"
  [[ -n "$name" ]] || name="$(basename "${args[$i]}")"
  cp "${args[$i]}" "$FAKE_SCP_DIR/$name"
done
exit 0
FAKE
chmod +x "$WORK/sshbin/ssh" "$WORK/sshbin/scp"
rm -f "$WORK/testkey" "$WORK/testkey.pub"
ssh-keygen -q -t ed25519 -N '' -f "$WORK/testkey"
cissh() {
  local rel="$1"
  shift
  : >"$WORK/ssh.log"
  : >"$WORK/gh-out"
  rm -rf "$WORK/scp"; mkdir -p "$WORK/scp"
  env -i PATH="$WORK/sshbin:$PATH" HOME="$WORK" RUNNER_TEMP="$WORK" \
    FAKE_SSH_LOG="$WORK/ssh.log" FAKE_SCP_DIR="$WORK/scp" GITHUB_OUTPUT="$WORK/gh-out" \
    GITHUB_RUN_ID=555 DEPLOY_DIR="$rel" PRODUCTION_SSH_HOST=h PRODUCTION_SSH_USER=u PRODUCTION_SSH_PORT=22602 \
    PRODUCTION_SSH_PRIVATE_KEY="$(cat "$WORK/testkey")" PRODUCTION_DEPLOY_ROOT=/srv/pom "$@" bash "$DEPLOY/ci-ssh-production-deploy.sh"
}
make_release "$WORK/rel-ssh"
expect_ok "ci-ssh: automatic deploy" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z
grep -q "DEPLOY_MODE='automatic'" "$WORK/scp/run-deploy.sh" && grep -q "DEPLOY_ORDER_AT='2026-12-13T12:00:00Z'" "$WORK/scp/run-deploy.sh" \
  && ! grep -q "RECREATE_CAPTURE" "$WORK/scp/run-deploy.sh" \
  && pass "ci-ssh: mode and order time reach the host wrapper; no capture switch" || fail_test "ci-ssh: wrapper $(cat "$WORK/scp/run-deploy.sh" 2>/dev/null)"
grep -q "rm -rf" "$WORK/ssh.log" && pass "ci-ssh: success removes the staging directory" || fail_test "ci-ssh: success leaves staging"
grep -qx "result=deployed" "$WORK/gh-out" && pass "ci-ssh: reports deployed" || fail_test "ci-ssh: no deployed result"
grep -q "ssh-add -" "$DEPLOY/ci-ssh-production-deploy.sh" && ! grep -q "KEY_FILE" "$DEPLOY/ci-ssh-production-deploy.sh" \
  && pass "ci-ssh: key goes through an ephemeral agent, not a temp file" || fail_test "ci-ssh: key still written to a temp file"
grep -q "ServerAliveInterval=15" "$DEPLOY/ci-ssh-production-deploy.sh" \
  && pass "ci-ssh: keepalives on every connection" || fail_test "ci-ssh: no keepalive"
expect_ok "ci-ssh: host skip (75) ends green" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z FAKE_SSH_RC=75
grep -qx "result=skipped" "$WORK/gh-out" && pass "ci-ssh: host skip reported as skipped" || fail_test "ci-ssh: skip not reported"
expect_fail "ci-ssh: host failure fails the job" cissh "$WORK/rel-ssh" DEPLOY_MODE=manual FAKE_SSH_RC=1
grep -q "rm -rf" "$WORK/ssh.log" && fail_test "ci-ssh: failure removed the staging directory" || pass "ci-ssh: failure keeps staging for diagnosis"
expect_ok "ci-ssh: a lost connection is recovered from the remote result file" cissh "$WORK/rel-ssh" DEPLOY_MODE=manual FAKE_SSH_RC=255 FAKE_SSH_FINISHED_RC=0 FAKE_REMOTE_EXIT=0
grep -qx "result=deployed" "$WORK/gh-out" && pass "ci-ssh: recovered connection reports deployed" || fail_test "ci-ssh: recovered connection result missing"
expect_fail "ci-ssh: a lost connection without a result fails without cleanup" cissh "$WORK/rel-ssh" DEPLOY_MODE=manual FAKE_SSH_RC=255 FAKE_SSH_FINISHED_RC=1 DEPLOY_RECONNECT_TIMEOUT_SEC=1 DEPLOY_RECONNECT_POLL_SEC=1
expect_fail "ci-ssh: automatic without order time refused" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic
expect_ok "ci-ssh: a leftover RECREATE_CAPTURE from an old workflow is ignored" cissh "$WORK/rel-ssh" DEPLOY_MODE=automatic DEPLOY_ORDER_AT=2026-12-13T12:00:00Z RECREATE_CAPTURE=0
! grep -q "RECREATE_CAPTURE" "$WORK/scp/run-deploy.sh" && pass "ci-ssh: RECREATE_CAPTURE never reaches the host" || fail_test "ci-ssh: RECREATE_CAPTURE passed on"
for f in capture-release-lib.sh supervisor-status.py verify-release-components.py coolify-compose-sync.sh coolify-domain-sync.sh release-compose-patch.py; do
  grep -qx "  $f" "$DEPLOY/ci-ssh-production-deploy.sh" && pass "ci-ssh: ships $f to the host" || fail_test "ci-ssh: $f not shipped"
done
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
case "$1" in
  *pom-market-admin*) echo "${FAKE_ADMIN_PULLED_CONFIG}" ;;
  *pom-market-user*) echo "${FAKE_USER_PULLED_CONFIG}" ;;
  *) echo "${FAKE_PULLED_CONFIG}" ;;
esac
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
  sed -i "s/${SHA_FULL}/${head}/g; s/${SHA_SHORT}/${head:0:12}/g" "$dir/rel/backend-image.env" "$dir/rel/release-manifest.json"
  cp "$envsrc" "$dir/root/.env"
  : >"$dir/docker.log"
  : >"$dir/state"
  # The host before the deploy: the previous supervisor binary runs (pid 4242) and reports
  # capture running on the previous image.
  mkdir -p "$dir/home/.local/bin" "$dir/proc/4242" "$dir/sup"
  printf '%s' "$SUP_OLD_CONTENT" >"$dir/home/.local/bin/pom-capture-supervisor"
  chmod 755 "$dir/home/.local/bin/pom-capture-supervisor"
  cp "$dir/home/.local/bin/pom-capture-supervisor" "$dir/proc/4242/exe"
  echo '{"status":"ok"}' >"$dir/sup/health.json"
  printf '{"supervisor":{"desired":"%s"},"container":"running","backend_image":{"expected_image":"pom-market-backend:previous","running_container_image":"%s","digest_mismatch":false},"capture":{"recorder":{"state":"running","heartbeat_age_ms":1000}}}\n' \
    "${FAKE_SUP_DESIRED:-running}" "$OTHER_CONFIG" >"$dir/sup/status.json"
  set +e
  env -i PATH="$FAKEBIN:/usr/local/bin:/usr/bin:/bin" HOME="$dir/home" \
    FAKE_LOG="$dir/docker.log" FAKE_STATE="$dir/state" FAKE_PULLED_CONFIG="$CONFIG" \
    FAKE_ADMIN_PULLED_CONFIG="$ADMIN_CONFIG" FAKE_USER_PULLED_CONFIG="$USER_CONFIG" \
    FAKE_REVISION="$head" FAKE_SUP_IMAGE_CONTENT="$SUP_RELEASE_CONTENT" \
    FAKE_RUNNING="$MANIFEST_DIGEST" FAKE_OLD_RUNNING="$OTHER_CONFIG" \
    FAKE_ADMIN_RUNNING="$ADMIN_MANIFEST" FAKE_USER_RUNNING="$USER_MANIFEST" \
    FAKE_RELEASE_IMAGE="${REPO_IMAGE}:${head:0:12}" \
    POM_SUPERVISOR_FAKE_DIR="$dir/sup" POM_PROC_ROOT="$dir/proc" \
    VERIFY_ATTEMPTS=1 VERIFY_INTERVAL_SEC=0 CAPTURE_SUPERVISOR_WAIT_SEC=2 CAPTURE_SUPERVISOR_POLL_SEC=0 \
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
# Default host home: the supervisor env (approved store of its token and bind) still holds a
# capture pin written by an older deploy.
mkdir -p "$WORK/empty-home/.config/pommarket"
printf 'CAPTURE_SUPERVISOR_TOKEN=%s\nCAPTURE_SUPERVISOR_BIND=127.0.0.1:9471\nPOM_CAPTURE_NETWORK=pom-market_internal\nPOM_CAPTURE_IMAGE=pom-market-backend:older\n' \
  "$SECRET_MARKER" >"$WORK/empty-home/.config/pommarket/capture-supervisor.env"
chmod 600 "$WORK/empty-home/.config/pommarket/capture-supervisor.env"
run_cutover() { local name="$1"; shift; run_cutover_full "$name" "$WORK/empty-home" "$WORK/env-ok" "$@"; }
run_cutover_envcase() { local name="$1" envsrc="$2"; shift 2; run_cutover_full "$name" "$WORK/empty-home" "$envsrc" "$@"; }
cut_components() {
  python3 - "$WORK/cut-$1" <<'PY' 2>/dev/null || echo none
import glob, json, sys
p = glob.glob(sys.argv[1] + "/snap/*/components.json")
d = json.load(open(p[0]))
print(" ".join(r["component"].split()[0] + "=" + ("ok" if r["ok"] else "FAIL") for r in d["components"]))
PY
}
cut_rc() { cat "$WORK/cut-$1/rc"; }
cut_result() { python3 -c 'import json,sys,glob; p=glob.glob(sys.argv[1]+"/snap/*/deployment-result.json"); d=json.load(open(p[0])); print(d["status"], d["phase"], d["running_services_changed"])' "$WORK/cut-$1"; }
show_out() { sed 's/^/    /' "$WORK/cut-$1/out" >&2; }

# F1 (scenarios 1, 2, 3, 10, 12): a normal deploy updates every component to one release.
# The host env tries to set the obsolete capture switch and the skip flags; the caller passes
# the obsolete RECREATE_CAPTURE=0 too: capture is updated anyway.
mkdir -p "$WORK/hostenv-home/.config/pommarket"
cp "$WORK/empty-home/.config/pommarket/capture-supervisor.env" "$WORK/hostenv-home/.config/pommarket/"
cat >"$WORK/hostenv-home/.config/pommarket/production-cutover.env" <<'EOF'
RECREATE_CAPTURE=0
SKIP_BACKUP=1
SKIP_MIGRATE=1
EOF
write_env "$WORK/env-pinned" "POM_BACKEND_IMAGE=pom-market-backend:previous" \
  "POM_CAPTURE_IMAGE=pom-market-backend:older" "POM_CAPTURE_IMAGE_CONFIG_DIGEST=${OTHER_CONFIG}" \
  "POM_CAPTURE_REGISTRY_MANIFEST_DIGEST=sha256:$(printf 'f%.0s' {1..64})" "POM_CAPTURE_NETWORK=pom-market_internal"
run_cutover_full hostenv "$WORK/hostenv-home" "$WORK/env-pinned" RECREATE_CAPTURE=0
d="$WORK/cut-hostenv"
if [[ "$(cut_rc hostenv)" == 0 ]]; then pass "cutover: success path with hostile host env"; else fail_test "cutover: hostile host env run failed"; show_out hostenv; fi
grep -q "RECREATE_CAPTURE is obsolete and ignored" "$d/out" && pass "cutover: obsolete RECREATE_CAPTURE ignored with a warning" \
  || fail_test "cutover: no warning for RECREATE_CAPTURE"
grep -q "up -d --no-deps --no-build --pull never clob-capture" "$d/docker.log" \
  && pass "scenario 2: capture recreated by a normal deploy (no build, no pull), despite RECREATE_CAPTURE=0" || fail_test "scenario 2: capture skipped"
for svc in migrate api worker historical-replay-worker clob-capture admin user; do
  grep -q "up -d --no-deps --no-build --pull never ${svc}$" "$d/docker.log" || fail_test "scenario 1: ${svc} not recreated"
done
pass "scenario 1: migrate, api, worker, replay worker, capture, admin and user recreated"
grep -q "pg_dump" "$d/docker.log" && pass "cutover: host SKIP_BACKUP ignored (backup ran)" || fail_test "cutover: host SKIP_BACKUP honoured"
grep -q "up -d --no-deps --no-build --pull never migrate" "$d/docker.log" && pass "cutover: host SKIP_MIGRATE ignored (migrate ran)" \
  || fail_test "cutover: host SKIP_MIGRATE honoured"
grep -q "post-deploy-verify VERIFY_CAPTURE_DIGEST=1" "$d/docker.log" && pass "cutover: capture digest always verified" \
  || fail_test "cutover: VERIFY_CAPTURE_DIGEST wrong"
[[ "$(cut_result hostenv)" == "success done True" ]] && pass "cutover: deployment-result.json success" || fail_test "cutover: result json $(cut_result hostenv)"
[[ "$(cut_components hostenv)" == "api=ok worker=ok historical-replay-worker=ok clob-capture=ok capture-supervisor=ok admin=ok user=ok migrate=ok CONFIRM_LIVE_TRADING=ok CONFIRM_LIVE_TRADING=ok" ]] \
  && pass "scenario 1: component table: every component on the release" || fail_test "scenario 1: components $(cut_components hostenv)"
grep -q "| Component | Expected commit | Expected digest | Actual commit | Actual digest | Health |" "$d/out" \
  && pass "cutover: prints the component verification table" || fail_test "cutover: no component table"
# Scenario 3: the supervisor runs the release binary after the deploy and after any restart.
[[ "$(sha256sum "$d/home/.local/bin/pom-capture-supervisor" | awk '{print $1}')" == "$SUP_RELEASE_SHA" ]] \
  && [[ "$(sha256sum "$d/proc/4242/exe" | awk '{print $1}')" == "$SUP_RELEASE_SHA" ]] \
  && pass "scenario 3: release supervisor installed and running" || fail_test "scenario 3: supervisor not on the release"
[[ "$(cat "$d/home/.local/bin/pom-capture-supervisor.prev")" == "$SUP_OLD_CONTENT" ]] \
  && pass "cutover: previous supervisor kept as .prev (explicit rollback only)" || fail_test "cutover: previous supervisor not kept"
python3 - "$d/docker.log" <<'PY' && pass "cutover: supervisor stopped before and started after the capture recreate" || fail_test "cutover: supervisor/capture order wrong"
import sys
log = open(sys.argv[1]).read().splitlines()
idx = lambda pred: next(i for i, l in enumerate(log) if pred(l))
stop = idx(lambda l: l.startswith("systemctl --user stop pom-capture-supervisor"))
cap = idx(lambda l: " up " in l and l.endswith(" clob-capture"))
start = idx(lambda l: l.startswith("systemctl --user start pom-capture-supervisor"))
replay = idx(lambda l: " up " in l and l.endswith(" historical-replay-worker"))
admin = idx(lambda l: " up " in l and l.endswith(" admin"))
verify = idx(lambda l: l.startswith("post-deploy-verify"))
if not (replay < stop < cap < start < admin < verify):
    raise SystemExit(f"order replay={replay} stop={stop} capture={cap} start={start} admin={admin} verify={verify}")
PY
# Scenario 4: an old capture pin can never become active again.
if grep -q "^POM_CAPTURE_IMAGE" "$d/root/.env" || grep -q "^POM_CAPTURE_IMAGE" "$d/home/.config/pommarket/capture-supervisor.env"; then
  fail_test "scenario 4: a capture pin survived the deploy"
else
  pass "scenario 4: stale capture pins removed from the repo .env and the supervisor env"
fi
grep -qx "POM_CAPTURE_NETWORK=pom-market_internal" "$d/root/.env" && grep -qx "POM_CAPTURE_NETWORK=pom-market_internal" "$d/home/.config/pommarket/capture-supervisor.env" \
  && pass "cutover: unrelated POM_CAPTURE_NETWORK kept" || fail_test "cutover: POM_CAPTURE_NETWORK removed"
grep -qx "CAPTURE_SUPERVISOR_TOKEN=${SECRET_MARKER}" "$d/home/.config/pommarket/capture-supervisor.env" \
  && pass "cutover: supervisor token left in place" || fail_test "cutover: supervisor token changed"
if grep -qF "$SECRET_MARKER" "$d/out" "$d/docker.log" || grep -rqF "$SECRET_MARKER" "$d/snap"; then
  fail_test "cutover: a secret value was printed or stored"
else
  pass "cutover: no secret value printed or stored (supervisor token read by the consumer only)"
fi
grep -q "stale_capture_pin=pom-market-backend:older" "$d"/snap/*/release.txt && pass "cutover: snapshot records the removed pin" || fail_test "cutover: pin not recorded"
# Scenario 12: replay worker and capture run the same release identity.
python3 - "$d"/snap/*/components.json <<'PY' && pass "scenario 12: replay worker and capture share one release (commit + digest)" || fail_test "scenario 12: replay/capture identity differs"
import json, sys
rows = {r["component"]: r for r in json.load(open(sys.argv[1]))["components"]}
a, b = rows["historical-replay-worker"], rows["clob-capture"]
if not (a["ok"] and b["ok"] and a["expected_commit"] == b["expected_commit"] == a["actual_commit"] == b["actual_commit"]
        and a["expected_digest"] == b["expected_digest"] and a["actual_digest"] == b["actual_digest"]):
    raise SystemExit(f"{a} {b}")
PY
# Scenario 10: PAPER state lives in postgres, which a deploy never recreates, stops or removes.
if grep -qE "up .*postgres$| down| volume rm| rm -sf postgres|stop postgres" "$d/docker.log"; then
  fail_test "scenario 10: the deploy touched postgres"
else
  pass "scenario 10: postgres (PAPER state) never recreated, stopped or removed; worker resumes from it"
fi
python3 - "$d/docker.log" <<'PY' && pass "cutover: preflight (config, pg_isready, pulls, supervisor) precedes backup/migrate/up" || fail_test "cutover: wrong phase order"
import sys
log = open(sys.argv[1]).read().splitlines()
def first(pred):
    for i, l in enumerate(log):
        if pred(l):
            return i
    raise SystemExit(f"missing step")
cfg = first(lambda l: "config --format json" in l)
ready = first(lambda l: "pg_isready" in l)
pulls = [i for i, l in enumerate(log) if l.startswith("docker pull ")]
sup = first(lambda l: "pom-capture-supervisor" in l and l.startswith("docker cp"))
dump = first(lambda l: "pg_dump" in l)
mig = first(lambda l: " up " in l and l.endswith(" migrate"))
api = first(lambda l: " up " in l and l.endswith(" api"))
if len(pulls) != 3 or not (cfg < dump and ready < dump and max(pulls) < sup < dump < mig < api):
    raise SystemExit(f"order cfg={cfg} ready={ready} pulls={pulls} sup={sup} dump={dump} migrate={mig} api={api}")
if any("@sha256:" not in log[i] for i in pulls):
    raise SystemExit("pulled by tag")
PY
grep -q "^POM_BACKEND_IMAGE=${REPO_IMAGE}:" "$d/root/.env" && grep -q "^POM_ADMIN_IMAGE=" "$d/root/.env" \
  && pass "cutover: release (backend + frontends) merged into .env after preflight" || fail_test "cutover: .env not merged"
snap_dir="$(compgen -G "$d/snap/*/pommarket.dump" | head -n1 | xargs -r dirname)"
if [[ -n "$snap_dir" && "$(stat -c %a "$snap_dir")" == 700 && "$(stat -c %a "$snap_dir/pommarket.dump")" == 600 ]]; then
  pass "cutover: snapshot directory 0700 and database dump 0600"
else
  fail_test "cutover: snapshot/dump modes wrong (${snap_dir:-no dump})"
fi

# Older Coolify stored compose: admin/user still named pom-market-<app>:prod. The release image
# is tagged with that name, then recreated; verification is by digest.
run_cutover legacy-fe FAKE_ADMIN_COMPOSE_REF=pom-market-admin:prod FAKE_USER_COMPOSE_REF=pom-market-user:prod
d="$WORK/cut-legacy-fe"
if [[ "$(cut_rc legacy-fe)" == 0 ]]; then pass "cutover: legacy frontend compose names handled"; else fail_test "cutover: legacy frontend compose failed"; show_out legacy-fe; fi
grep -q "^docker tag ghcr.io/example/pom-market-admin:[0-9a-f]* pom-market-admin:prod$" "$d/docker.log" \
  && grep -q "^docker tag ghcr.io/example/pom-market-user:[0-9a-f]* pom-market-user:prod$" "$d/docker.log" \
  && pass "cutover: release frontend images tagged for the legacy compose" || fail_test "cutover: legacy tag missing"
run_cutover fe-other FAKE_ADMIN_COMPOSE_REF=pom-market-admin:latest

# F2 (scenarios 5, 6, 7, 11): any component off the release after the change is never a
# success: status degraded, no automatic rollback.
assert_degraded() {
  local name="$1" why="$2"
  local d="$WORK/cut-$name"
  if [[ "$(cut_rc "$name")" == 0 ]]; then fail_test "$why: reported success"; show_out "$name"; return; fi
  local res
  res="$(cut_result "$name")"
  [[ "$res" == "degraded "*" True" ]] && pass "$why: deploy fails as degraded (${res})" || fail_test "$why: result ${res}"
  grep -q "DEGRADED" "$d/out" && pass "$why: says degraded, no automatic rollback" || fail_test "$why: no degraded message"
  if grep -qE "rm -sf |volume rm| down" "$d/docker.log"; then fail_test "$why: removed something"; fi
}
run_cutover stale-capture FAKE_STALE_SERVICES=clob-capture FAKE_SUP_SEES="$OTHER_CONFIG"
assert_degraded stale-capture "scenario 5: capture still on an old digest"
run_cutover stale-replay FAKE_STALE_SERVICES=historical-replay-worker
assert_degraded stale-replay "scenario 12: replay worker on another digest than capture"
grep -q "historical-replay-worker" "$WORK/cut-stale-replay/out" && pass "scenario 12: the table names the replay worker" || fail_test "scenario 12: replay worker not named"
run_cutover old-revision FAKE_OLD_REVISION_SERVICES=user
assert_degraded old-revision "scenario 5: a frontend whose revision label is another commit"
run_cutover missing-user FAKE_MISSING_SERVICES=user
assert_degraded missing-user "scenario 6: a missing component (user)"
run_cutover dup-worker FAKE_DUP_SERVICES=worker
assert_degraded dup-worker "cutover: an old worker container still running"
run_cutover live-trading FAKE_CLT_RC=1
assert_degraded live-trading "scenario 11: CONFIRM_LIVE_TRADING not false"
run_cutover sup-old FAKE_SUP_EXPECTS=pom-market-backend:older
assert_degraded sup-old "scenario 3: supervisor expecting an old image"
run_cutover sup-nostart FAKE_SUP_START_FAIL=1
assert_degraded sup-nostart "scenario 7: supervisor does not start after the capture recreate"
[[ "$(cut_components sup-nostart)" == none ]] && pass "scenario 7: a partial deploy has no success table" || fail_test "scenario 7: table written"
# Scenario 13: the supervisor row checks the capture recorder itself, not only the container:
# a recorder in error (heartbeat stale) blocks success. A one-shot migrate the cutover did not
# retain is not a failure: the cutover ran it and fails the deploy if it did not exit 0.
run_cutover rec-error FAKE_SUP_RECORDER=error FAKE_SUP_RECORDER_REASON="recorder heartbeat is 300s old"
assert_degraded rec-error "scenario 13: capture recorder not running"
grep -q "capture recorder error" "$WORK/cut-rec-error/out" && pass "scenario 13: the table names the recorder error" \
  || fail_test "scenario 13: recorder error not named"
run_cutover migrate-absent FAKE_MISSING_SERVICES=migrate
if [[ "$(cut_rc migrate-absent)" == 0 ]]; then pass "scenario 13: absent one-shot migrate accepted (cutover ran it)"; else fail_test "scenario 13: absent one-shot migrate failed"; show_out migrate-absent; fi
[[ "$(cut_components migrate-absent)" == *"migrate=ok"* ]] && pass "scenario 13: migrate row ok when not retained" \
  || fail_test "scenario 13: migrate row $(cut_components migrate-absent)"

# F3-F6: preflight failures leave everything as it was.
assert_untouched() {
  local name="$1" why="$2"
  local d="$WORK/cut-$name"
  if [[ "$(cut_rc "$name")" == 0 ]]; then fail_test "cutover: $why should fail"; show_out "$name"; return; fi
  if grep -qE " up |pg_dump| rm -sf |systemctl --user (stop|start)" "$d/docker.log"; then fail_test "cutover: $why changed services"; else pass "cutover: $why fails before any service change"; fi
  [[ "$(cat "$d/home/.local/bin/pom-capture-supervisor" 2>/dev/null)" == "$SUP_OLD_CONTENT" ]] \
    && pass "cutover: $why leaves the supervisor binary as it was" || fail_test "cutover: $why replaced the supervisor binary"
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
# Scenario 5: a wrong digest of any component blocks before anything changes.
run_cutover admin-digest FAKE_ADMIN_PULLED_CONFIG="$OTHER_CONFIG"
assert_untouched admin-digest "admin image config digest mismatch"
run_cutover admin-rev FAKE_REVISION=0000000000000000000000000000000000000000
assert_untouched admin-rev "image revision label not the release commit"
run_cutover sup-sha FAKE_SUP_IMAGE_CONTENT=tampered
assert_untouched sup-sha "supervisor executable not the manifest sha256"
run_cutover cap-compose FAKE_CAPTURE_COMPOSE_IMAGE=pom-market-backend:older
assert_untouched cap-compose "capture compose naming another image"
assert_untouched fe-other "frontend compose naming another image"
run_cutover sup-unit FAKE_SUP_EXEC_PATH=/opt/other/pom-capture-supervisor
assert_untouched sup-unit "supervisor unit running another binary path"
FAKE_SUP_DESIRED=stopped run_cutover cap-stopped
assert_untouched cap-stopped "capture deliberately stopped (desired=stopped)"
mkdir -p "$WORK/nosup-home"
run_cutover_full nosup "$WORK/nosup-home" "$WORK/env-ok"
assert_untouched nosup "missing supervisor env"
# Scenario 6: a release env without the user image is refused before a snapshot exists.
run_cutover nouser
d="$WORK/cut-nouser"
sed -i '/^POM_USER_/d' "$d/rel/backend-image.env"
: >"$d/docker.log"
set +e
env -i PATH="$FAKEBIN:/usr/local/bin:/usr/bin:/bin" HOME="$d/home" FAKE_LOG="$d/docker.log" FAKE_STATE="$d/state" \
  POM_PRODUCTION_DEPLOY_LOCK_DIR="$d/lock" POM_DEPLOY_ROOT="$d/root" RELEASE_MANIFEST="$d/rel/release-manifest.json" \
  BACKEND_IMAGE_ENV="$d/rel/backend-image.env" POM_DEPLOY_SNAPSHOT_DIR="$d/snap2" \
  bash "$DEPLOY/with-production-deploy-lock.sh" bash "$DEPLOY/production-remote-cutover.sh" >"$d/out" 2>&1
rc=$?
set -e
if [[ "$rc" != 0 ]] && grep -q "POM_USER_IMAGE missing" "$d/out" && ! grep -qE " up |pull " "$d/docker.log"; then
  pass "scenario 6: release without the user image refused before any change"
else
  fail_test "scenario 6: release without the user image not refused"; show_out nouser
fi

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
out = args[args.index("-o") + 1] if "-o" in args else None
method = args[args.index("-X") + 1] if "-X" in args else "GET"
url = args[-1]
mode = os.environ.get("FAKE_COOLIFY_MODE", "ok")
state_path = os.environ["FAKE_COOLIFY_STATE"]
state = json.load(open(state_path)) if os.path.exists(state_path) else {}
log.write(f"coolify-curl {method} {url}\n")
def reply(code, body):
    payload = json.dumps(body)
    if out == "/dev/null":
        sys.stdout.write(str(code))
    elif out:
        open(out, "w").write(payload)
        sys.stdout.write(str(code))
    else:
        sys.stdout.write(payload + "\n" + str(code))
    sys.exit(0)
DEFAULT_RAW = """x-pom-backend: &pom_backend
  image: '${POM_BACKEND_IMAGE:?x}'
  build:
    context: .
services:
    api:
        <<: *pom_backend
    admin:
        build:
            context: .
        image: 'pom-market-admin:prod'
    user:
        build:
            context: .
        image: 'pom-market-user:prod'
"""
DEFAULT_DOMAINS = json.dumps({
    "api": {"domain": "https://pommarket-api.pomvix.com"},
    "admin": {"domain": "https://pommarket-admin.pomvix.com"},
    "user": {"domain": "https://pommarket.pomvix.com"},
})
if not authed or mode == "unauthorized":
    reply(401, {"message": "Unauthenticated."})
if url.endswith("/api/v1/applications/testapp/envs") or url.endswith("/api/v1/applications/testapp/envs/bulk"):
    if method == "GET":
        rows = [{"key": k, "value": v, "is_preview": False} for k, v in state.items() if not k.startswith("__")]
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
if url.endswith("/api/v1/applications/testapp"):
    if method == "GET":
        reply(200, {
            "uuid": "testapp",
            "docker_compose_raw": state.get("__app_raw__", DEFAULT_RAW),
            "docker_compose_domains": state.get("__app_domains__", DEFAULT_DOMAINS),
        })
    if method == "PATCH":
        body = json.load(open(args[args.index("--data-binary") + 1][1:]))
        if "docker_compose_raw" in body:
            state["__app_raw__"] = body["docker_compose_raw"]
        if "docker_compose_domains" in body:
            state["__app_domains__"] = body["docker_compose_domains"]
        json.dump(state, open(state_path, "w"))
        reply(200, {"message": "Application updated."})
    reply(405, {})
reply(404, {"message": "not found"})
FAKE

chmod +x "$FAKEBIN/fake-coolify-curl"
mkdir -p "$WORK/coolify-home/.config/pommarket"
printf '%s\n' "$TOKEN_MARKER" >"$WORK/coolify-home/.config/pommarket/coolify-api-token"
chmod 600 "$WORK/coolify-home/.config/pommarket/coolify-api-token"
cp "$WORK/empty-home/.config/pommarket/capture-supervisor.env" "$WORK/coolify-home/.config/pommarket/"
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
grep -Rqs "POM_ADMIN_IMAGE" "$d/snap/"*/coolify-compose/docker-compose.release.yaml \
  && ! grep -Rqs "pom-market-admin:prod" "$d/snap/"*/coolify-compose/docker-compose.release.yaml \
  && pass "cutover: frontend compose uses the release CI image, not the mutable :prod tag" \
  || fail_test "cutover: frontend compose still mutable"
grep -q 'artisan tinker' "$DEPLOY/coolify-compose-sync.sh" \
  && ! grep -q -- '-X PATCH' "$DEPLOY/coolify-compose-sync.sh" \
  && pass "coolify-compose-sync: stored raw is updated through the application model (API cannot), with read-back" \
  || fail_test "coolify-compose-sync: raw update mechanism missing"
! grep -Rqs "^ *build:" "$d/snap/"*/coolify-compose/docker-compose.release.yaml \
  && pass "cutover: build blocks removed from the compose the cutover runs" \
  || fail_test "cutover: build blocks remain in the cutover compose"
# A stored compose that predates the GDSM event-execution variables gets the release
# defaults on the worker only; one that already names them is left alone; the defaults equal
# the repository template.
python3 - "$DEPLOY/release-compose-patch.py" "$ROOT/docker-compose.coolify.yml" "$WORK" <<'PY' \
  && pass "release-compose-patch: worker gets the release GDSM event-execution defaults (template-equal, idempotent)" \
  || fail_test "release-compose-patch: worker GDSM event-execution defaults"
import re, subprocess, sys
patch, template, work = sys.argv[1:4]
keys = ("GDSM_EVENT_EXECUTION", "GDSM_CERTIFIED_MARKETS", "GDSM_TECHNICAL_MAX_MARKETS")
def run(src, dst):
    subprocess.run([sys.executable, patch, src, dst], check=True)
    return open(dst, encoding="utf-8").read()
def service(text, name):
    m = re.search(rf"^(\s+){name}:\s*$", text, re.M)
    ind = len(m.group(1))
    out = []
    for line in text[m.end():].splitlines()[1:]:
        if line.strip() and len(line) - len(line.lstrip()) <= ind:
            break
        out.append(line)
    return "\n".join(out)
tpl = open(template, encoding="utf-8").read()
want = {k: re.search(rf"{k}: \$\{{{k}:-([^}}]*)\}}", service(tpl, "worker")).group(1) for k in keys}
assert want == {"GDSM_EVENT_EXECUTION": "true", "GDSM_CERTIFIED_MARKETS": "200", "GDSM_TECHNICAL_MAX_MARKETS": "200"}, want
# Generated (four-space mapping) and list-form stored composes without the keys.
mapping = """services:
    api:
        image: 'ghcr.io/x/pom-market-backend:old'
        environment:
            ENVIRONMENT: production
    worker:
        image: 'ghcr.io/x/pom-market-backend:old'
        environment:
            ENVIRONMENT: production
            CONFIRM_LIVE_TRADING: 'false'
        volumes:
            - '/a:/b:ro'
"""
listed = mapping.replace("ENVIRONMENT: production", "- ENVIRONMENT=production").replace("CONFIRM_LIVE_TRADING: 'false'", "- CONFIRM_LIVE_TRADING=false")
for label, text in (("mapping", mapping), ("list", listed)):
    src, dst = f"{work}/rcp-{label}.yaml", f"{work}/rcp-{label}.out.yaml"
    open(src, "w", encoding="utf-8").write(text)
    out = run(src, dst)
    worker, api = service(out, "worker"), service(out, "api")
    for k in keys:
        assert f"{k}:-{want[k]}}}" in worker, (label, k, worker)
        assert k not in api, (label, k)
    assert worker.index("GDSM_EVENT_EXECUTION") < worker.index("volumes:"), label
    assert run(dst, f"{work}/rcp-{label}.again.yaml") == out, f"{label}: not idempotent"
# A compose that already names the keys (the repository template) keeps its own lines.
out = run(template, f"{work}/rcp-template.out.yaml")
assert all(out.count(k + ":") == tpl.count(k + ":") for k in keys)
PY
run_coolify coolify-domain "$WORK/coolify-home" "$WORK/env-ok" POM_MARKET_DOMAIN=market.pomvix.com
d="$WORK/cut-coolify-domain"
if [[ "$(cut_rc coolify-domain)" == 0 ]]; then pass "cutover: Coolify domain path succeeds"; else fail_test "cutover: Coolify domain path failed"; show_out coolify-domain; fi
python3 - "$WORK/coolify-state-coolify-domain.json" <<'PY' && pass "cutover: market domain added to the Coolify user service" || fail_test "cutover: market domain missing in Coolify state"
import json,sys
state=json.load(open(sys.argv[1]))
d=state.get("__app_domains__")
if isinstance(d,str):
    d=json.loads(d)
if isinstance(d,list):
    d={item["name"]:item for item in d if isinstance(item,dict) and item.get("name")}
assert "https://market.pomvix.com" in d["user"]["domain"].split(",")
PY
grep -Rqs "market.pomvix.com" "$d/snap/"*/coolify-compose/docker-compose.release.yaml \
  && pass "cutover: the running user container gets the market Traefik router" \
  || fail_test "cutover: market Traefik labels missing"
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
        "POM_REGISTRY_IMAGE", "POM_REGISTRY_MANIFEST_DIGEST", "POM_GIT_SHA", "POM_GIT_SHA_FULL",
        "POM_ADMIN_IMAGE", "POM_ADMIN_IMAGE_CONFIG_DIGEST", "POM_ADMIN_REGISTRY_IMAGE", "POM_ADMIN_REGISTRY_MANIFEST_DIGEST",
        "POM_USER_IMAGE", "POM_USER_IMAGE_CONFIG_DIGEST", "POM_USER_REGISTRY_IMAGE", "POM_USER_REGISTRY_MANIFEST_DIGEST"]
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
cp "$WORK/empty-home/.config/pommarket/capture-supervisor.env" "$WORK/coolify-home-badperm/.config/pommarket/"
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
  [[ "$(cut_result "coolify-$m")" == "degraded coolify-env-sync True" ]] && pass "cutover: Coolify $m recorded as degraded in phase coolify-env-sync" \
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
if [[ "$rc" != 0 ]] && grep -qE "not a published release|RELEASE_MANIFEST" "$d/out" && ! grep -qE " up |pull " "$d/docker.log"; then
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
