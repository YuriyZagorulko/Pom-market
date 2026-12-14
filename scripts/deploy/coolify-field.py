#!/usr/bin/env python3
"""Extract one field from a Coolify API response read on stdin.

Usage: coolify-field.py FIELD OUT

The API body and its HTTP status are read as ``body + "\\n" + status`` (curl -w). Only the
requested field is written to OUT; the application record is never stored (it carries
webhook secrets). Prints the HTTP status.
"""
import json
import sys

field, out = sys.argv[1:3]
data = sys.stdin.read()
body, _, code = data.rpartition("\n")
try:
    doc = json.loads(body) if body.strip() else {}
    val = doc.get(field)
except ValueError:
    val = ""
if val is None:
    val = ""
if not isinstance(val, str):
    val = json.dumps(val)
with open(out, "w", encoding="utf-8") as fh:
    fh.write(val)
print((code or "000").strip())
