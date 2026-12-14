#!/usr/bin/env python3
"""Compare Coolify's stored release env keys with the release, without storing the response.

Usage: coolify-env-compare.py RELEASE_JSON  (API body + status on stdin, curl -w)
Prints one line per release key to stderr (same/differs/missing; release values are image
references and digests, never credentials) and "HTTP_CODE RC" to stdout. RC: 0 all same,
3 differs/missing, 1 unusable (non-JSON, missing read access, unreachable).
"""
import json
import sys

release = json.load(open(sys.argv[1], encoding="utf-8"))
data = sys.stdin.read()
body, _, code = data.rpartition("\n")
code = (code or "000").strip()
try:
    doc = json.loads(body) if body.strip() else None
except ValueError:
    doc = None
if doc is None:
    print("coolify-env-sync: Coolify returned a body that is not JSON", file=sys.stderr)
    print(f"{code} 1")
    sys.exit(0)
rows = doc.get("data", doc) if isinstance(doc, dict) else doc
if not isinstance(rows, list):
    print("coolify-env-sync: unexpected envs response shape", file=sys.stderr)
    print(f"{code} 1")
    sys.exit(0)
stored = {}
for row in rows:
    if not isinstance(row, dict) or row.get("is_preview"):
        continue
    if row.get("key") in release:
        stored.setdefault(row["key"], []).append(row.get("value"))
rc = 0
for key, want in release.items():
    values = stored.get(key, [])
    if not values:
        print(f"coolify-env-sync: {key} missing in Coolify (release {want})", file=sys.stderr)
        rc = 3
    elif any(v is None for v in values):
        print(f"coolify-env-sync: {key} value not readable with this token (needs read access to values)", file=sys.stderr)
        rc = 1
    elif any(v != want for v in values):
        other = sorted({v for v in values if v != want})
        print(f"coolify-env-sync: {key} differs: Coolify {', '.join(other)} release {want}" + (f" ({len(values)} rows)" if len(values) > 1 else ""), file=sys.stderr)
        rc = 3
    else:
        print(f"coolify-env-sync: {key} same ({want})", file=sys.stderr)
print(f"{code} {rc}")
