#!/usr/bin/env bash
# Keep Coolify's own stored environment (its database, the source it regenerates the
# application's .env from on every Coolify Deploy) on the backend release that is running.
#
# Why: the production compose project is a Coolify application. The cutover recreates
# migrate/api/worker/historical-replay-worker from a copy of Coolify's .env with the release's
# POM_* merged in, but Coolify keeps its stored POM_BACKEND_IMAGE. A later Coolify
# "Deploy/Redeploy" (for example to rebuild admin/user) would then recreate the backend on the
# previous image: it is still on the host and pull_policy: never raises no error.
#
# Usage: coolify-env-sync.sh check|apply BACKEND_IMAGE_ENV
#   check  read-only: the Coolify API answers for the application and every release key can
#          be read; prints per key "same", "differs" or "missing" (release identity only).
#   apply  writes the release keys with PATCH /api/v1/applications/{uuid}/envs/bulk, reads
#          them back and fails unless every key equals the release value.
#
# Required env:
#   COOLIFY_APP_UUID        the Coolify application of the production compose project
#   COOLIFY_API_URL         base URL of the Coolify instance as seen from this host,
#                           for example http://127.0.0.1:8000 (no /api/v1 suffix)
#   COOLIFY_API_TOKEN_FILE  file that holds only the API token (write permission), owned by
#                           this user, mode 0600 or 0400. The token is passed to curl on stdin
#                           (never argv, never a new file) and is never printed.
# Only the POM_* release keys are read back or printed: image references and digests, no
# credential. Other Coolify variables are neither printed nor changed.
set -euo pipefail

fail() {
  echo "coolify-env-sync: $*" >&2
  exit 1
}

MODE="${1:-}"
RELEASE_ENV="${2:-}"
[[ "$MODE" == "check" || "$MODE" == "apply" ]] || fail "usage: coolify-env-sync.sh check|apply BACKEND_IMAGE_ENV"
[[ -f "$RELEASE_ENV" ]] || fail "missing release env ${RELEASE_ENV:-<unset>}"

COOLIFY_APP_UUID="${COOLIFY_APP_UUID:-}"
COOLIFY_API_URL="${COOLIFY_API_URL:-}"
COOLIFY_API_TOKEN_FILE="${COOLIFY_API_TOKEN_FILE:-}"
CURL_BIN="${COOLIFY_CURL:-curl}"

[[ "$COOLIFY_APP_UUID" =~ ^[A-Za-z0-9_-]+$ ]] || fail "COOLIFY_APP_UUID missing or invalid"
[[ "$COOLIFY_API_URL" =~ ^https?://[^[:space:]]+$ ]] \
  || fail "COOLIFY_API_URL missing (set it in the host cutover env, e.g. http://127.0.0.1:8000)"
COOLIFY_API_URL="${COOLIFY_API_URL%/}"
[[ -n "$COOLIFY_API_TOKEN_FILE" ]] || fail "COOLIFY_API_TOKEN_FILE missing (host file with the Coolify API token)"
[[ -f "$COOLIFY_API_TOKEN_FILE" && -r "$COOLIFY_API_TOKEN_FILE" ]] || fail "COOLIFY_API_TOKEN_FILE not readable"
[[ -s "$COOLIFY_API_TOKEN_FILE" ]] || fail "COOLIFY_API_TOKEN_FILE is empty"
perm="$(stat -c '%a' "$COOLIFY_API_TOKEN_FILE")"
[[ "$perm" == "600" || "$perm" == "400" ]] || fail "COOLIFY_API_TOKEN_FILE must be mode 0600 or 0400 (is ${perm})"
[[ "$(stat -c '%u' "$COOLIFY_API_TOKEN_FILE")" == "$(id -u)" ]] || fail "COOLIFY_API_TOKEN_FILE must be owned by $(id -un)"

# Release keys kept in Coolify: the --with-release keys of production-required-env.list.
KEYS=(POM_BACKEND_IMAGE POM_BACKEND_IMAGE_CONFIG_DIGEST POM_BACKEND_IMAGE_DIGEST
  POM_REGISTRY_IMAGE POM_REGISTRY_MANIFEST_DIGEST POM_GIT_SHA POM_GIT_SHA_FULL
  POM_ADMIN_IMAGE POM_ADMIN_IMAGE_CONFIG_DIGEST POM_ADMIN_REGISTRY_IMAGE POM_ADMIN_REGISTRY_MANIFEST_DIGEST
  POM_USER_IMAGE POM_USER_IMAGE_CONFIG_DIGEST POM_USER_REGISTRY_IMAGE POM_USER_REGISTRY_MANIFEST_DIGEST)

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
chmod 700 "$WORK"

# curl with the bearer header read from a pipe (curl --config -). Writes the body to $1,
# prints the HTTP status. Extra curl arguments follow.
coolify_curl() {
  local out="$1"
  shift
  {
    printf 'header = "Authorization: Bearer '
    tr -d '\r\n"\\' <"$COOLIFY_API_TOKEN_FILE"
    printf '"\n'
  } | "$CURL_BIN" --config - -sS --max-time 20 -o "$out" -w '%{http_code}' \
    -H 'Accept: application/json' "$@"
}

python3 - "$RELEASE_ENV" "$WORK/release.json" "${KEYS[@]}" <<'PY'
import json, re, sys
env_path, out, keys = sys.argv[1], sys.argv[2], sys.argv[3:]
env = {}
for line in open(env_path):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        env[k] = v
missing = [k for k in keys if not env.get(k)]
if missing:
    sys.exit("coolify-env-sync: release env lacks " + ", ".join(missing))
tag = env["POM_BACKEND_IMAGE"].rsplit(":", 1)[-1]
if tag in {"latest", "prod", "production", "main", "stable"} or "@" in tag:
    sys.exit(f"coolify-env-sync: release image tag {tag!r} is not an immutable release tag")
if not re.fullmatch(r"[0-9a-f]{40}", env["POM_GIT_SHA_FULL"]):
    sys.exit("coolify-env-sync: POM_GIT_SHA_FULL is not a full commit sha")
json.dump({k: env[k] for k in keys}, open(out, "w"))
PY

ENVS_URL="${COOLIFY_API_URL}/api/v1/applications/${COOLIFY_APP_UUID}/envs"

read_envs() {
  local code
  code="$(coolify_curl "$WORK/envs.json" "$ENVS_URL")" || fail "Coolify API not reachable at ${COOLIFY_API_URL}"
  [[ "$code" == "200" ]] || fail "GET applications/${COOLIFY_APP_UUID}/envs returned HTTP ${code} (token, permissions or application uuid)"
}

# Compares Coolify's stored release keys with the release. Prints one line per key.
# Exit 0: all same; 3: some differ or are missing; 1: response unusable.
compare_envs() {
  python3 - "$WORK/envs.json" "$WORK/release.json" <<'PY'
import json, sys
try:
    doc = json.load(open(sys.argv[1]))
except ValueError:
    print("coolify-env-sync: Coolify returned a body that is not JSON", file=sys.stderr)
    sys.exit(1)
rows = doc.get("data", doc) if isinstance(doc, dict) else doc
if not isinstance(rows, list):
    print("coolify-env-sync: unexpected envs response shape", file=sys.stderr)
    sys.exit(1)
release = json.load(open(sys.argv[2]))
# Every non-preview row of a key counts: a duplicate row with an old value is a difference.
stored = {}
for r in rows:
    if not isinstance(r, dict) or r.get("is_preview"):
        continue
    if r.get("key") in release:
        stored.setdefault(r["key"], []).append(r.get("value"))
rc = 0
for k, want in release.items():
    vals = stored.get(k, [])
    if not vals:
        print(f"coolify-env-sync: {k} missing in Coolify (release {want})")
        rc = 3
    elif any(v is None for v in vals):
        print(f"coolify-env-sync: {k} value not readable with this token (needs read access to values)", file=sys.stderr)
        sys.exit(1)
    elif any(v != want for v in vals):
        other = sorted({v for v in vals if v != want})
        print(f"coolify-env-sync: {k} differs: Coolify {', '.join(other)} release {want}" + (f" ({len(vals)} rows)" if len(vals) > 1 else ""))
        rc = 3
    else:
        print(f"coolify-env-sync: {k} same ({want})")
sys.exit(rc)
PY
}

read_envs
set +e
compare_envs
rc=$?
set -e
[[ "$rc" == "0" || "$rc" == "3" ]] || fail "cannot read Coolify's stored release keys"

if [[ "$MODE" == "check" ]]; then
  if [[ "$rc" == "0" ]]; then
    echo "coolify-env-sync: check OK (Coolify already holds this release)"
  else
    echo "coolify-env-sync: check OK (Coolify API usable; stored keys differ from this release until apply)"
  fi
  exit 0
fi

if [[ "$rc" == "0" ]]; then
  echo "coolify-env-sync: apply: nothing to change"
  exit 0
fi

python3 - "$WORK/release.json" "$WORK/body.json" <<'PY'
import json, sys
release = json.load(open(sys.argv[1]))
body = {"data": [{"key": k, "value": v, "is_preview": False, "is_literal": True} for k, v in release.items()]}
json.dump(body, open(sys.argv[2], "w"))
PY
code="$(coolify_curl "$WORK/patch.json" -X PATCH -H 'Content-Type: application/json' \
  --data-binary "@$WORK/body.json" "${ENVS_URL}/bulk")" || fail "Coolify API not reachable for PATCH"
[[ "$code" =~ ^20[0-9]$ ]] || fail "PATCH applications/${COOLIFY_APP_UUID}/envs/bulk returned HTTP ${code}"

read_envs
compare_envs || fail "Coolify's stored release keys still differ after PATCH"
echo "coolify-env-sync: apply OK (Coolify stores ${COOLIFY_APP_UUID} release keys of $(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["POM_GIT_SHA_FULL"])' "$WORK/release.json"))"
