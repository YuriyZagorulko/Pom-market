#!/usr/bin/env python3
"""Read the capture supervisor's /health or /status and print the JSON body.

    supervisor-status.py SUPERVISOR_ENV_FILE health|status

The supervisor env file (~/.config/pommarket/capture-supervisor.env, mode 0600) is the
approved store of CAPTURE_SUPERVISOR_TOKEN and CAPTURE_SUPERVISOR_BIND. This script is the
consumer: it reads the token itself and sends it only in the Authorization header. The
token is never printed, logged or passed in argv. Exit 0 with the JSON body on HTTP 200.

Tests: POM_SUPERVISOR_FAKE_DIR=<dir> reads <dir>/health.json or <dir>/status.json instead
(a missing file is an unreachable supervisor).
"""
import json
import os
import sys
import urllib.error
import urllib.request

DEFAULT_BIND = "127.0.0.1:9471"


def env_value(path, key):
    try:
        lines = open(path, encoding="utf-8").read().splitlines()
    except OSError:
        return ""
    value = ""
    for line in lines:
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        if k.strip() == key:
            value = v.strip().strip('"').strip("'")
    return value


def main():
    if len(sys.argv) != 3 or sys.argv[2] not in ("health", "status"):
        sys.exit("usage: supervisor-status.py SUPERVISOR_ENV_FILE health|status")
    env_file, what = sys.argv[1], sys.argv[2]
    fake = os.environ.get("POM_SUPERVISOR_FAKE_DIR")
    if fake:
        try:
            body = open(os.path.join(fake, f"{what}.json"), encoding="utf-8").read()
        except OSError:
            sys.exit(f"supervisor-status: {what} unreachable")
        json.loads(body)
        print(body.strip())
        return
    binds = [b.strip() for b in (env_value(env_file, "CAPTURE_SUPERVISOR_BIND") or DEFAULT_BIND).split(",") if b.strip()]
    bind = next((b for b in binds if b.startswith("127.")), binds[0])
    host, _, port = bind.rpartition(":")
    if host in ("", "0.0.0.0", "[::]", "::"):
        host = "127.0.0.1"
    url = f"http://{host}:{port}/{what}"
    req = urllib.request.Request(url)
    if what == "status":
        token = env_value(env_file, "CAPTURE_SUPERVISOR_TOKEN")
        if not token:
            sys.exit("supervisor-status: CAPTURE_SUPERVISOR_TOKEN missing in the supervisor env file")
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            body = resp.read().decode("utf-8")
    except urllib.error.HTTPError as err:
        sys.exit(f"supervisor-status: {what} HTTP {err.code}")
    except (urllib.error.URLError, OSError) as err:
        sys.exit(f"supervisor-status: {what} unreachable ({type(err).__name__})")
    json.loads(body)
    print(body.strip())


if __name__ == "__main__":
    main()
