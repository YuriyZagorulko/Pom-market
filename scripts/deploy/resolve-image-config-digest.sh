#!/usr/bin/env bash
# Print OCI image config digest (sha256:…) for a local or loaded docker image reference.
set -euo pipefail

IMAGE_REF="${1:?image reference required}"

python3 - "$IMAGE_REF" <<'PY'
import json
import subprocess
import sys

ref = sys.argv[1]
proc = subprocess.run(
    ["docker", "save", ref],
    check=True,
    capture_output=True,
)
import tarfile
import io

with tarfile.open(fileobj=io.BytesIO(proc.stdout), mode="r:") as tar:
    manifest = tar.extractfile("manifest.json")
    if manifest is None:
        raise SystemExit("resolve-image-config-digest: manifest.json missing in docker save")
    data = json.load(manifest)
entry = data[0] if isinstance(data, list) else data
cfg = entry.get("Config", "")
if not cfg.startswith("blobs/sha256/"):
    raise SystemExit(f"resolve-image-config-digest: unexpected Config path {cfg!r}")
print("sha256:" + cfg.rsplit("/", 1)[-1])
PY