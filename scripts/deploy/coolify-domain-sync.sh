#!/usr/bin/env bash
# Add the extra public hostname (POM_MARKET_DOMAIN) to the Coolify application's user service.
#
# market.pomvix.com answered Cloudflare 526 because the origin (Traefik) has no router and
# no certificate for it: the request falls through to TRAEFIK DEFAULT CERT. The domain is not
# in the Coolify application's docker_compose_domains, so no labels are generated. Adding it
# lets Coolify/Traefik create the router and request the Let's Encrypt certificate; the
# cutover compose patch adds the same labels to the currently running user container.
#
# Usage: coolify-domain-sync.sh check|apply
# Required env: COOLIFY_APP_UUID, COOLIFY_API_URL, COOLIFY_API_TOKEN_FILE, POM_MARKET_DOMAIN.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fail() {
  echo "coolify-domain-sync: $*" >&2
  exit 1
}

MODE="${1:-}"
[[ "$MODE" == check || "$MODE" == apply ]] || fail "usage: coolify-domain-sync.sh check|apply"

COOLIFY_APP_UUID="${COOLIFY_APP_UUID:-}"
COOLIFY_API_URL="${COOLIFY_API_URL:-}"
COOLIFY_API_TOKEN_FILE="${COOLIFY_API_TOKEN_FILE:-}"
DOMAIN="${POM_MARKET_DOMAIN:-}"
CURL_BIN="${COOLIFY_CURL:-curl}"
[[ -n "$DOMAIN" ]] || { echo "coolify-domain-sync: POM_MARKET_DOMAIN not set; nothing to do"; exit 0; }
[[ "$DOMAIN" =~ ^[A-Za-z0-9.-]+$ ]] || fail "POM_MARKET_DOMAIN is not a hostname"
[[ "$COOLIFY_APP_UUID" =~ ^[A-Za-z0-9_-]+$ ]] || fail "COOLIFY_APP_UUID missing or invalid"
[[ "$COOLIFY_API_URL" =~ ^https?://[^[:space:]]+$ ]] || fail "COOLIFY_API_URL missing"
COOLIFY_API_URL="${COOLIFY_API_URL%/}"
[[ -n "$COOLIFY_API_TOKEN_FILE" && -f "$COOLIFY_API_TOKEN_FILE" && -r "$COOLIFY_API_TOKEN_FILE" && -s "$COOLIFY_API_TOKEN_FILE" ]] \
  || fail "COOLIFY_API_TOKEN_FILE missing, unreadable or empty"
perm="$(stat -c '%a' "$COOLIFY_API_TOKEN_FILE")"
[[ "$perm" == 600 || $perm == 400 ]] || fail "COOLIFY_API_TOKEN_FILE must be mode 0600 or 0400"
[[ "$(stat -c '%u' "$COOLIFY_API_TOKEN_FILE")" == "$(id -u)" ]] || fail "COOLIFY_API_TOKEN_FILE must be owned by $(id -un)"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
chmod 700 "$WORK"

coolify_curl() {
  local out="$1"
  shift
  {
    printf 'header = "Authorization: Bearer '
    tr -d '\r\n"\\' <"$COOLIFY_API_TOKEN_FILE"
    printf '"\n'
  } | "$CURL_BIN" --config - -sS --max-time 30 -o "$out" -w '%{http_code}' \
    -H 'Accept: application/json' "$@"
}

APP_URL="${COOLIFY_API_URL}/api/v1/applications/${COOLIFY_APP_UUID}"

# Read only docker_compose_domains, never the application record (it carries webhook secrets).
get_domains() {
  local out="$1" code
  code="$({
    printf 'header = "Authorization: Bearer '
    tr -d '\r\n"\\' <"$COOLIFY_API_TOKEN_FILE"
    printf '"\n'
  } | "$CURL_BIN" --config - -sS --max-time 30 -H 'Accept: application/json' \
      -w '\n%{http_code}' "$APP_URL" \
    | python3 "${HERE}/coolify-field.py" docker_compose_domains "$out"
  )"
  echo "$code"
}

code="$(get_domains "$WORK/domains.raw")" || fail "Coolify API not reachable at ${COOLIFY_API_URL}"
[[ "$code" == "200" ]] || fail "GET applications/${COOLIFY_APP_UUID} returned HTTP ${code}"
rc=0
python3 - "$WORK/domains.raw" "$WORK/domains.json" "$DOMAIN" <<'PY' || rc=$?
import json, sys
raw = open(sys.argv[1], encoding="utf-8").read()
if raw.strip():
    try:
        data = json.loads(raw)
    except ValueError:
        sys.exit("coolify-domain-sync: docker_compose_domains is not JSON")
else:
    data = {}
if isinstance(data, dict):
    by_name = {k: dict(v) for k, v in data.items() if isinstance(v, dict)}
elif isinstance(data, list):
    by_name = {item["name"]: dict(item) for item in data if isinstance(item, dict) and item.get("name")}
else:
    sys.exit("coolify-domain-sync: docker_compose_domains is not an object or array")
want = "https://" + sys.argv[3]
user = by_name.setdefault("user", {})
parts = [p.strip() for p in (user.get("domain") or "").split(",") if p.strip()]
items = [{"name": k, "domain": v.get("domain") or "", "redirect": v.get("redirect")} for k, v in by_name.items()]
json.dump(items, open(sys.argv[2], "w", encoding="utf-8"), indent=1)
if want in parts:
    print("coolify-domain-sync: domain already configured for user")
    sys.exit(0)
parts.append(want)
user["domain"] = ",".join(parts)
items = [{"name": k, "domain": v.get("domain") or "", "redirect": v.get("redirect")} for k, v in by_name.items()]
json.dump(items, open(sys.argv[2], "w", encoding="utf-8"), indent=1)
print("coolify-domain-sync: domain missing for user; needs sync")
sys.exit(3)
PY
if [[ "$rc" == 0 ]]; then exit 0; fi
[[ "$rc" == 3 ]] || fail "cannot parse docker_compose_domains"
if [[ "$MODE" == check ]]; then
  echo "coolify-domain-sync: check OK (domain will be added after verification)"
  exit 0
fi

BACKUP_DIR="${COOLIFY_DOMAIN_BACKUP_DIR:-$WORK}"
mkdir -p "$BACKUP_DIR"
cp "$WORK/domains.raw" "$BACKUP_DIR/coolify-domains.before.json"
chmod 600 "$BACKUP_DIR/coolify-domains.before.json"
echo "coolify-domain-sync: previous docker_compose_domains saved to ${BACKUP_DIR}/coolify-domains.before.json"

python3 - "$WORK/domains.json" "$WORK/body.json" <<'PY'
import json, sys
items = json.load(open(sys.argv[1]))
json.dump({"docker_compose_domains": items}, open(sys.argv[2], "w", encoding="utf-8"))
PY
code="$(coolify_curl /dev/null -X PATCH -H 'Content-Type: application/json' \
  --data-binary "@$WORK/body.json" "$APP_URL")" || fail "Coolify API not reachable for PATCH"
[[ "$code" =~ ^20[0-9]$ ]] || fail "PATCH applications/${COOLIFY_APP_UUID} returned HTTP ${code}"

code="$(get_domains "$WORK/after.raw")" || fail "Coolify API not reachable after PATCH"
[[ "$code" == "200" ]] || fail "GET applications/${COOLIFY_APP_UUID} after PATCH returned HTTP ${code}"
python3 - "$WORK/after.raw" "$DOMAIN" <<'PY'
import json, sys
raw = open(sys.argv[1], encoding="utf-8").read()
data = json.loads(raw) if raw.strip() else {}
if isinstance(data, list):
    by_name = {item["name"]: item for item in data if isinstance(item, dict) and item.get("name")}
else:
    by_name = data
want = "https://" + sys.argv[2]
parts = [p.strip() for p in ((by_name.get("user") or {}).get("domain") or "").split(",") if p.strip()]
if want not in parts:
    sys.exit("coolify-domain-sync: domain still missing after PATCH")
print("coolify-domain-sync: apply OK (user domain now includes " + want + ")")
PY
