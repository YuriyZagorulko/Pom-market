#!/usr/bin/env bash
# Check the capture container image reported by the capture supervisor `/status`.
#
# Input (environment): CAPTURE_SUPERVISOR_URL, CAPTURE_SUPERVISOR_TOKEN,
# EXPECTED_CAPTURE_DIGEST (release OCI config digest), EXPECTED_CAPTURE_MANIFEST (release
# registry manifest digest, optional), VERIFY_CAPTURE_DIGEST (1 = the release recreated
# capture and its image must match), CURL_BIN (tests).
#
# The bearer token is written to curl's stdin (`--config -`), never to argv, where any
# local user could read it from the process list.
#
# The capture container is this release when its image equals the config digest (classic
# Docker image store) or the registry manifest digest (the containerd image store reports
# that one as `.Image`). Neither digest is ever taken for the other.
set -euo pipefail

fail() { echo "verify-capture-supervisor-image: $*" >&2; exit 1; }

[[ -n "${CAPTURE_SUPERVISOR_URL:-}" ]] || fail "CAPTURE_SUPERVISOR_URL unset"
[[ -n "${CAPTURE_SUPERVISOR_TOKEN:-}" ]] || fail "CAPTURE_SUPERVISOR_TOKEN unset"
[[ -n "${EXPECTED_CAPTURE_DIGEST:-}" ]] || fail "EXPECTED_CAPTURE_DIGEST unset"

status="$(
  {
    printf 'header = "Authorization: Bearer '
    printf '%s' "$CAPTURE_SUPERVISOR_TOKEN" | tr -d '\r\n"\\'
    printf '"\n'
  } | "${CURL_BIN:-curl}" --config - -fsS --max-time 15 "${CAPTURE_SUPERVISOR_URL%/}/status"
)" || fail "capture supervisor /status failed"

python3 -c '
import json, os, sys
expected = os.environ["EXPECTED_CAPTURE_DIGEST"]
manifest = os.environ.get("EXPECTED_CAPTURE_MANIFEST") or ""
accepted = {d for d in (expected, manifest) if d}
doc = json.load(sys.stdin)
bi = doc.get("backend_image") or {}
running = bi.get("running_container_image") or bi.get("config_digest") or ""
if os.environ.get("VERIFY_CAPTURE_DIGEST", "1") != "1":
    shown = running or "none"
    print(f"post-deploy-verify: capture not recreated by this release; running image {shown}")
    raise SystemExit(0)
if running and running not in accepted:
    shown = manifest or "(unset)"
    raise SystemExit(
        f"post-deploy-verify: capture image {running} is neither config {expected} nor manifest {shown}"
    )
if not running and bi.get("digest_mismatch") is True:
    raise SystemExit("post-deploy-verify: capture supervisor digest_mismatch=true")
matched = "no container" if not running else ("config digest" if running == expected else "manifest digest")
print(f"post-deploy-verify: capture supervisor backend_image OK ({matched})")
' <<<"$status"
