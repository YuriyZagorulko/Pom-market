#!/usr/bin/env bash
# Prove that the production host (which has no registry login) can pull every image of a
# release: for each REPO@DIGEST, fetch an anonymous GHCR pull token and HEAD the manifest.
#   check-anonymous-pull.sh ghcr.io/owner/name@sha256:... [...]
# A private package fails here, in CI, instead of in the deploy preflight. The anonymous
# token is not a credential (anyone can request one for a public package).
set -euo pipefail
fail() { echo "check-anonymous-pull: $*" >&2; exit 1; }
CURL_BIN="${CURL_BIN:-curl}"
[[ $# -gt 0 ]] || fail "usage: check-anonymous-pull.sh REPO@DIGEST..."
accept="application/vnd.oci.image.manifest.v1+json,application/vnd.docker.distribution.manifest.v2+json,application/vnd.oci.image.index.v1+json,application/vnd.docker.distribution.manifest.list.v2+json"
for ref in "$@"; do
  [[ "$ref" =~ ^ghcr\.io/([a-z0-9._/-]+)@(sha256:[0-9a-f]{64})$ ]] || fail "not a ghcr.io REPO@DIGEST: ${ref}"
  path="${BASH_REMATCH[1]}"; digest="${BASH_REMATCH[2]}"
  token="$("$CURL_BIN" -fsS --max-time 20 "https://ghcr.io/token?scope=repository:${path}:pull" \
    | python3 -c 'import json,sys; print(json.load(sys.stdin).get("token",""))')" || token=""
  [[ -n "$token" ]] || fail "ghcr.io/${path}: no anonymous pull token. Make the package public (GitHub → Packages → ${path##*/} → Package settings → Change visibility → Public), then re-run this job"
  code="$(printf 'header = "Authorization: Bearer %s"\n' "$token" \
    | "$CURL_BIN" --config - -sS -o /dev/null -w '%{http_code}' --max-time 20 -I -H "Accept: ${accept}" \
      "https://ghcr.io/v2/${path}/manifests/${digest}")" || code="000"
  [[ "$code" == "200" ]] || fail "ghcr.io/${path}@${digest}: anonymous pull answered HTTP ${code}. Make the package public, then re-run this job"
  echo "check-anonymous-pull: OK ${ref}"
done
