#!/usr/bin/env bash
# Emit GitHub annotations for empty production-deploy Environment secrets and TCP reachability.
# Required: PRODUCTION_SSH_HOST, PRODUCTION_SSH_USER, PRODUCTION_SSH_PRIVATE_KEY,
# PRODUCTION_DEPLOY_ROOT; PRODUCTION_SSH_PORT defaults to 22602. Never prints key material.
set -euo pipefail

fail() {
  echo "::error::diagnose-ci-ssh-inputs: $*"
  echo "diagnose-ci-ssh-inputs: $*" >&2
  exit 1
}

required=(PRODUCTION_SSH_HOST PRODUCTION_SSH_USER PRODUCTION_SSH_PRIVATE_KEY PRODUCTION_DEPLOY_ROOT)
missing=()
for name in "${required[@]}"; do
  value="${!name:-}"
  echo "${name}_bytes=${#value}"
  if [[ -z "${value// }" ]]; then
    missing+=("$name")
  fi
done

port_raw="${PRODUCTION_SSH_PORT-}"
port="${port_raw:-22602}"
echo "PRODUCTION_SSH_PORT_effective=${port}"
echo "PRODUCTION_SSH_PORT_bytes=${#port_raw}"
if [[ -n "${COOLIFY_DEPLOY_WEBHOOK_URL:-}" ]]; then
  echo "COOLIFY_DEPLOY_WEBHOOK_URL_set=1"
else
  echo "COOLIFY_DEPLOY_WEBHOOK_URL_set=0"
fi

if ((${#missing[@]})); then
  fail "empty required secrets on Environment production-deploy: ${missing[*]}"
fi

if ! python3 - <<'PY'
import os, sys
raw = os.environ.get("PRODUCTION_SSH_PRIVATE_KEY", "")
raw = raw.replace("\r\n", "\n").replace("\r", "\n")
if "BEGIN" in raw and "\n" not in raw.strip()[20:]:
    raw = raw.replace("\\n", "\n")
ok = any(
    marker in raw
    for marker in (
        "BEGIN OPENSSH PRIVATE KEY",
        "BEGIN RSA PRIVATE KEY",
        "BEGIN PRIVATE KEY",
    )
)
print(f"key_has_begin={str(ok).lower()} key_line_count={raw.count(chr(10)) + 1}")
if ok:
    print(f"::notice::diagnose-ci-ssh-inputs: PRODUCTION_SSH_PRIVATE_KEY present key_line_count={raw.count(chr(10)) + 1}")
sys.exit(0 if ok else 2)
PY
then
  fail "PRODUCTION_SSH_PRIVATE_KEY is not an OpenSSH/PEM private key (check Environment secret newlines)"
fi

python3 - "${PRODUCTION_SSH_HOST}" "${port}" <<'PY'
import socket, sys
host, port = sys.argv[1], int(sys.argv[2])
sock = socket.socket()
sock.settimeout(8)
try:
    sock.connect((host, port))
    print(f"tcp_connect=ok host={host} port={port}")
    print(f"::notice::diagnose-ci-ssh-inputs: tcp_connect=ok host={host} port={port}")
except Exception as exc:
    print(f"::error::diagnose-ci-ssh-inputs: tcp_connect failed host={host} port={port} err={type(exc).__name__}: {exc}")
    sys.exit(1)
finally:
    sock.close()
PY
echo "diagnose-ci-ssh-inputs: OK"
