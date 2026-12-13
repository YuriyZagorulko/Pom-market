#!/usr/bin/env bash
# Read-only check of a production env file against production-required-env.list.
# Prints names with present / missing / invalid only — never a value, hash, prefix or length.
#
# Usage: check-production-env.sh [--with-release] ENV_FILE [SUPERVISOR_ENV_FILE]
#   --with-release        also require the POM_* release identity keys
#   SUPERVISOR_ENV_FILE   when given and readable, CAPTURE_SUPERVISOR_TOKEN there is compared
#                         with the one in ENV_FILE (match / WARN mismatch; never fatal)
# Exit 0 when every rule passes, 1 otherwise, 2 on usage errors.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LIST="${PRODUCTION_REQUIRED_ENV_LIST:-${SCRIPT_DIR}/production-required-env.list}"

with_release=0
if [[ "${1:-}" == "--with-release" ]]; then
  with_release=1
  shift
fi
ENV_FILE="${1:-}"
SUPERVISOR_ENV_FILE="${2:-}"
[[ -n "$ENV_FILE" ]] || { echo "usage: check-production-env.sh [--with-release] ENV_FILE [SUPERVISOR_ENV_FILE]" >&2; exit 2; }
[[ -r "$ENV_FILE" ]] || { echo "check-production-env: cannot read env file ${ENV_FILE}" >&2; exit 1; }
[[ -r "$LIST" ]] || { echo "check-production-env: missing ${LIST}" >&2; exit 2; }

python3 - "$LIST" "$ENV_FILE" "$with_release" "$SUPERVISOR_ENV_FILE" <<'PY'
import hmac
import os
import sys

list_path, env_path, with_release, sup_path = sys.argv[1:5]
with_release = with_release == "1"

def parse(path):
    out = {}
    for raw in open(path, encoding="utf-8", errors="replace"):
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        if line.startswith("export "):
            line = line[len("export "):].lstrip()
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip()
        if len(v) >= 2 and v[0] == v[-1] and v[0] in "'\"":
            v = v[1:-1]
        out[k] = v
    return out

env = parse(env_path)
bad = 0
for raw in open(list_path):
    line = raw.split("#", 1)[0].strip()
    if not line:
        continue
    parts = line.split()
    name, rule = parts[0], parts[1]
    if rule == "release" and not with_release:
        continue
    val = env.get(name, "")
    if not val:
        print(f"check-production-env: MISSING {name}")
        bad += 1
        continue
    if rule == "min":
        try:
            ok = int(val) >= int(parts[2])
        except ValueError:
            ok = False
        if not ok:
            print(f"check-production-env: INVALID {name} (must be an integer >= {parts[2]})")
            bad += 1
            continue
    print(f"check-production-env: present {name}")

if sup_path:
    if not os.access(sup_path, os.R_OK):
        print("check-production-env: supervisor token match not checked (supervisor env file not readable)")
    else:
        sup = parse(sup_path).get("CAPTURE_SUPERVISOR_TOKEN", "")
        api = env.get("CAPTURE_SUPERVISOR_TOKEN", "")
        # Warnings only: the systemd unit may read its token from another file
        # (/etc/pommarket/capture-supervisor.env), so this file can be partial or stale.
        if not sup:
            print("check-production-env: WARN CAPTURE_SUPERVISOR_TOKEN not in this supervisor env file")
        elif api and not hmac.compare_digest(sup.encode(), api.encode()):
            print("check-production-env: WARN MISMATCH CAPTURE_SUPERVISOR_TOKEN (api env vs this supervisor env file)")
        elif api:
            print("check-production-env: match CAPTURE_SUPERVISOR_TOKEN (api env vs supervisor env)")
        # CAPTURE_SUPERVISOR_BIND is not a secret: its value may be inspected (never printed).
        bind = parse(sup_path).get("CAPTURE_SUPERVISOR_BIND", "")
        wild = [b.strip() for b in bind.split(",") if b.strip().startswith(("0.0.0.0:", "[::]:", ":"))]
        if wild:
            print("check-production-env: WARN CAPTURE_SUPERVISOR_BIND listens on every interface; "
                  "prefer 127.0.0.1:9471 plus the docker bridge gateway address (comma-separated list)")

if bad:
    print(f"check-production-env: FAIL {bad} problem(s) in {env_path}")
    sys.exit(1)
print(f"check-production-env: OK {env_path}")
PY
