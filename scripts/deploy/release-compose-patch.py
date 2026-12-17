#!/usr/bin/env python3
"""Rewrite a Coolify-hosted compose file for a release cutover.

The Coolify application still carries the compose it was created from. Its
``docker_compose_raw`` is the repository file (two-space indentation, an
``x-pom-backend`` anchor) and the generated ``docker-compose.yaml`` on the host uses four
spaces plus Coolify labels. Both carry ``build:`` blocks and the mutable
``pom-market-<app>:prod`` frontend tags. The cutover runs ``docker compose up --no-build
--pull never``, so a running service is never built by Coolify; this patch also removes the
trap for a later Coolify Deploy:

  * every ``build:`` block is removed (the ``x-pom-backend`` anchor included);
  * admin/user images become ``${POM_ADMIN_IMAGE}``/``${POM_USER_IMAGE}`` (the CI images of
    the release, already pulled by registry digest);
  * ``pull_policy: never`` is added where an image is declared directly;
  * the worker gets the GDSM event-execution defaults of the release templates
    (``docker-compose.prod.yml`` / ``docker-compose.coolify.yml``) when its ``environment``
    does not name them: the stored compose predates them, so without this the release
    values never reach the worker. A value set in the env file still wins;
  * with ``--market-labels`` a Traefik router for the extra public hostname is added to the
    user service (the generated compose has labels; the raw compose does not need them
    because Coolify generates labels from docker_compose_domains).

Usage: release-compose-patch.py SRC DST [--app-uuid UUID] [--market-domain DOMAIN]
                                  [--market-labels]
Exit 0: DST written (possibly identical when the file has no target service).
"""
import argparse
import re
import sys

TARGET_SERVICES = {"migrate", "api", "worker", "historical-replay-worker", "admin", "user"}
FRONTENDS = {"admin": "POM_ADMIN_IMAGE", "user": "POM_USER_IMAGE"}
# Worker environment the release templates declare and an older stored compose lacks.
# Kept equal to docker-compose.coolify.yml by test-production-deploy-gates.sh.
WORKER_ENV_DEFAULTS = (
    ("GDSM_EVENT_EXECUTION", "true"),
    ("GDSM_CERTIFIED_MARKETS", "200"),
    ("GDSM_TECHNICAL_MAX_MARKETS", "200"),
)
SERVICE_LINE = re.compile(r"^(\s*)([A-Za-z0-9_.-]+):\s*$")
TOP_LINE = re.compile(r"^[A-Za-z0-9_.-]+:")


def indent_of(line):
    return len(line) - len(line.lstrip(" "))


def strip_build(lines):
    """Remove every build: block (key plus its more-indented children)."""
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        m = re.match(r"^(\s*)build:\s*$", line)
        if m:
            base = len(m.group(1))
            i += 1
            while i < len(lines) and (lines[i].strip() == "" or indent_of(lines[i]) > base):
                i += 1
            continue
        out.append(line)
        i += 1
    return out


def has_key(lines, key, indent):
    return any(re.match(rf"^\s{{{indent}}}{re.escape(key)}:\s*", l) for l in lines)


def ensure_pull_policy(lines, key_indent):
    if has_key(lines, "pull_policy", key_indent) or not has_key(lines, "image", key_indent):
        return lines
    out, inserted = [], False
    for line in lines:
        out.append(line)
        if not inserted and re.match(rf"^\s{{{key_indent}}}image:\s*", line):
            out.append(" " * key_indent + "pull_policy: never")
            inserted = True
    return out


def market_labels(uuid, domain):
    stem = f"{uuid}-user-market" if uuid else "pom-market-user-market"
    http, https = f"http-{stem}", f"https-{stem}"
    return [
        f"traefik.http.routers.{http}.entryPoints=http",
        f"traefik.http.routers.{http}.middlewares=redirect-to-https",
        f"traefik.http.routers.{http}.rule=Host(`{domain}`) && PathPrefix(`/`)",
        f"traefik.http.routers.{http}.service={http}",
        f"traefik.http.routers.{https}.entryPoints=https",
        f"traefik.http.routers.{https}.middlewares=gzip-no-media",
        f"traefik.http.routers.{https}.rule=Host(`{domain}`) && PathPrefix(`/`)",
        f"traefik.http.routers.{https}.service={https}",
        f"traefik.http.routers.{https}.tls=true",
        f"traefik.http.routers.{https}.tls.certresolver=letsencrypt",
        f"traefik.http.services.{http}.loadbalancer.server.port=4323",
        f"traefik.http.services.{https}.loadbalancer.server.port=4323",
    ]


def ensure_worker_env(block, key_indent):
    """Add the missing WORKER_ENV_DEFAULTS to the service's environment (mapping or list)."""
    missing = [
        (key, value)
        for key, value in WORKER_ENV_DEFAULTS
        if not any(re.match(rf"^\s*(- )?['\"]?{key}\b", line) for line in block)
    ]
    if not missing:
        return block
    start = next(
        (i for i, l in enumerate(block) if re.match(rf"^\s{{{key_indent}}}environment:\s*$", l)),
        None,
    )
    if start is None:
        tail = len(block)
        while tail > 1 and block[tail - 1].strip() == "":
            tail -= 1
        child = key_indent + (key_indent - indent_of(block[0]))
        added = [" " * key_indent + "environment:"] + [
            f"{' ' * child}{key}: '${{{key}:-{value}}}'" for key, value in missing
        ]
        return block[:tail] + added + block[tail:]
    end = start + 1
    while end < len(block) and (block[end].strip() == "" or indent_of(block[end]) > key_indent):
        end += 1
    children = [l for l in block[start + 1 : end] if l.strip() and not l.lstrip().startswith("#")]
    if not children:
        # `environment:` with no entries under it; leave an unusual shape alone.
        return block
    child = indent_of(children[0])
    if children[0].lstrip().startswith("- "):
        added = [f"{' ' * child}- {key}=${{{key}:-{value}}}" for key, value in missing]
    else:
        added = [f"{' ' * child}{key}: '${{{key}:-{value}}}'" for key, value in missing]
    last = start + 1
    for i in range(start + 1, end):
        if block[i].strip():
            last = i + 1
    return block[:last] + added + block[last:]


def patch_service(name, block, key_indent, uuid, market_domain, market_labels_on):
    block = strip_build(block)
    if name == "worker":
        block = ensure_worker_env(block, key_indent)
    out = []
    replaced_image = False
    for line in block:
        m = re.match(rf"^(\s{{{key_indent}}})image:\s*(.*)$", line)
        if m and name in FRONTENDS:
            var = FRONTENDS[name]
            out.append(f"{' ' * key_indent}image: '${{{var}:?Set {var} to the release {name} image}}'")
            replaced_image = True
        else:
            out.append(line)
    block = out
    if not has_key(block, "pull_policy", key_indent):
        out, inserted = [], False
        for line in block:
            out.append(line)
            if not inserted and re.match(rf"^\s{{{key_indent}}}image:\s*", line):
                out.append(" " * key_indent + "pull_policy: never")
                inserted = True
        block = out
    if name == "user" and market_domain and market_labels_on and f"Host(`{market_domain}`)" not in "\n".join(block):
        items = market_labels(uuid, market_domain)
        out, inserted = [], False
        for line in block:
            out.append(line)
            if not inserted and re.match(rf"^\s{{{key_indent}}}labels:\s*$", line):
                out.extend(" " * (key_indent + 4) + f"- '{item}'" for item in items)
                inserted = True
        if not inserted:
            out, inserted = [], False
            for line in block:
                out.append(line)
                if not inserted and re.match(rf"^\s{{{key_indent}}}pull_policy:\s*", line):
                    out.append(" " * key_indent + "labels:")
                    out.extend(" " * (key_indent + 4) + f"- '{item}'" for item in items)
                    inserted = True
        block = out
    return block


def patch_services(block, uuid, market_domain, market_labels_on):
    service_indent = None
    for line in block[1:]:
        if line.strip() and not line.lstrip().startswith("#") and indent_of(line) > 0:
            service_indent = indent_of(line)
            break
    if service_indent is None:
        return strip_build(block)
    header, sub, cur = [block[0]], [], []
    for line in block[1:]:
        m = SERVICE_LINE.match(line)
        if m and len(m.group(1)) == service_indent:
            if cur:
                sub.append(cur)
            cur = [line]
        else:
            cur.append(line)
    if cur:
        sub.append(cur)
    out = list(header)
    for service in sub:
        name = SERVICE_LINE.match(service[0]).group(2)
        key_indent = None
        for line in service[1:]:
            if line.strip() and not line.lstrip().startswith("#") and indent_of(line) > service_indent:
                key_indent = indent_of(line)
                break
        if name in TARGET_SERVICES and key_indent is not None:
            out.extend(patch_service(name, service, key_indent, uuid, market_domain, market_labels_on))
        else:
            out.extend(strip_build(service))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("src")
    ap.add_argument("dst")
    ap.add_argument("--app-uuid", default="")
    ap.add_argument("--market-domain", default="")
    ap.add_argument("--market-labels", action="store_true")
    args = ap.parse_args()
    try:
        lines = open(args.src, encoding="utf-8").read().splitlines()
    except OSError as exc:
        sys.exit(f"release-compose-patch: cannot read {args.src}: {exc}")

    blocks, cur = [], []
    for line in lines:
        if TOP_LINE.match(line):
            if cur:
                blocks.append(cur)
            cur = [line]
        else:
            cur.append(line)
    if cur:
        blocks.append(cur)

    out, seen = [], set()
    for block in blocks:
        head = block[0]
        if head.startswith("services:"):
            patched = patch_services(block, args.app_uuid, args.market_domain, args.market_labels)
            out.extend(patched)
            for service in TARGET_SERVICES:
                if any(re.match(rf"^\s*{re.escape(service)}:\s*$", l) for l in patched):
                    seen.add(service)
        else:
            # Extension anchors (x-pom-backend) may carry the build: and image of every backend
            # role. Remove the build and keep the anchor image unpullable.
            block = strip_build(block)
            if head.startswith("x-pom-"):
                key_indent = next((indent_of(l) for l in block[1:] if l.strip() and not l.lstrip().startswith("#")), None)
                if key_indent:
                    block = ensure_pull_policy(block, key_indent)
            out.extend(block)
    if not seen:
        sys.stderr.write("release-compose-patch: no target services found; file copied without service changes\n")
    try:
        with open(args.dst, "w", encoding="utf-8") as fh:
            fh.write("\n".join(out).rstrip() + "\n")
    except OSError as exc:
        sys.exit(f"release-compose-patch: cannot write {args.dst}: {exc}")


if __name__ == "__main__":
    main()
