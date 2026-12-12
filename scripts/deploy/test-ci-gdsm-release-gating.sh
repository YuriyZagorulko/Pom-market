#!/usr/bin/env bash
# Regression tests for GDSM DB release gating in GitHub Actions workflows.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BACKEND="${ROOT}/.github/workflows/backend-image.yml"
GDSM="${ROOT}/.github/workflows/gdsm-selection-db.yml"
REUSABLE="${ROOT}/.github/workflows/gdsm-selection-db-reusable.yml"
FAILURES=0

fail_test() {
  echo "test-ci-gdsm-release-gating: FAIL $*" >&2
  FAILURES=$((FAILURES + 1))
}

pass() {
  echo "test-ci-gdsm-release-gating: OK $*"
}

python3 "${ROOT}/scripts/ci/evaluate-backend-publish-gate.py" && pass "semantic publish/gdsm gate table" \
  || fail_test "semantic publish/gdsm gate table"

bash "${ROOT}/scripts/ci/test-resolve-release-source.sh" && pass "resolve-release-source scenarios" \
  || fail_test "resolve-release-source scenarios"

bash "${ROOT}/scripts/ci/test-assert-release-sha-on-main.sh" && pass "release source must be on origin/main" \
  || fail_test "release source must be on origin/main"

python3 - <<'PY' "$BACKEND" "$GDSM" "$REUSABLE"
import re
import sys
from pathlib import Path

try:
    import yaml  # type: ignore
except ImportError:
    yaml = None

backend = Path(sys.argv[1]).read_text()
gdsm = Path(sys.argv[2]).read_text()
reusable = Path(sys.argv[3]).read_text()
errors = []

if yaml is not None:
    try:
        yaml.safe_load(backend)
        yaml.safe_load(gdsm)
        yaml.safe_load(reusable)
    except yaml.YAMLError as exc:
        errors.append(f"YAML parse error: {exc}")
else:
    print("WARN: PyYAML not installed; skipping YAML parse", file=sys.stderr)

if re.search(r"push:\s*\n\s+branches:\s*\[main\]\s*\n\s+paths:", backend):
    errors.append("backend-image push on main must not use path filters")
if "resolve-release-source" not in backend:
    errors.append("missing resolve-release-source job")
if "inputs.source_sha" not in reusable:
    errors.append("reusable workflow must require source_sha input")
if "source_sha: ${{ needs.resolve-release-source.outputs.sha_full }}" not in backend.replace("\n", " "):
    errors.append("gdsm-db-validation must pass resolve source_sha")
body = backend.replace("\n", " ")
import re as _re
_gdsm_if = _re.search(
    r"gdsm-db-validation:\n(?:.*\n)*?\s+if:\s*>?\s*\n((?:\s+.*\n)+?)\s+uses:",
    backend,
)
if _gdsm_if and "pull_request" in _gdsm_if.group(1):
    errors.append("gdsm-db-validation if must not include pull_request")
if "github.event_name == 'push' && github.ref == 'refs/heads/main'" not in body:
    errors.append("gdsm gate must include main push")
if "docker/build-push-action" in gdsm or "push-backend-image" in gdsm:
    errors.append("gdsm-selection-db must not build/publish backend images")

if errors:
    for e in errors:
        print(f"ERROR:{e}")
    sys.exit(1)
PY
if [[ $? -eq 0 ]]; then
  pass "workflow structural checks"
else
  fail_test "workflow structural checks"
fi

if (( FAILURES > 0 )); then
  exit 1
fi
echo "test-ci-gdsm-release-gating: all checks passed"