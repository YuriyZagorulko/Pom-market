#!/usr/bin/env python3
"""Post-deploy verification of every production component against one release.

Checks the real running state (containers, the supervisor process), never .env values:

  Component | Expected commit | Expected digest | Actual commit | Actual digest | Health

  api, worker, historical-replay-worker, clob-capture  backend image of the release
  migrate                                              last run exited 0 on the release; a
                                                       one-shot container the cutover did not
                                                       retain is accepted
  capture-supervisor                                   systemd MainPID executable sha256 ==
                                                       the release's pom-capture-supervisor,
                                                       /status: capture on the release image,
                                                       no digest_mismatch, desired running,
                                                       recorder state running and heartbeat
                                                       fresh
  admin, user                                          frontend images of the release
  CONFIRM_LIVE_TRADING                                 exactly "false" in api and worker

A component passes only when its container is running (healthy where it has a health check),
it is the only running container of its service, its image is the release digest (config
digest, or the registry manifest digest that the containerd image store reports), and the
image's revision label is the release commit. Any other result blocks SUCCESS: exit 1.

Environment:
  BACKEND_IMAGE_ENV        release env (POM_* identity keys; read as data, never sourced)
  RELEASE_MANIFEST         release-manifest.json (v2) for the executable sha256 values
  POM_COMPOSE_PROJECT      compose project of api/worker/replay/admin/user/migrate
  CAPTURE_PROJECT          compose project of clob-capture (default pom-market-capture)
  CAPTURE_SUPERVISOR_ENV   supervisor env file (token and bind are read by supervisor-status.py)
  CAPTURE_SUPERVISOR_UNIT  systemd user unit (default pom-capture-supervisor)
  CAPTURE_SUPERVISOR_BIN   installed binary (default ~/.local/bin/pom-capture-supervisor)
  SKIP_MIGRATE             1 = the migrate row is informational
  CAPTURE_HEARTBEAT_MAX_MS  a recorder heartbeat older than this fails (default 180000)
  VERIFY_OUT_JSON          where to write the table as JSON (optional)
  VERIFY_ATTEMPTS / VERIFY_INTERVAL_SEC  retries while components start (default 24 x 10 s)
  DOCKER_BIN, SYSTEMCTL_BIN, POM_PROC_ROOT  test overrides
"""
import hashlib
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))


def read_env(path):
    env = {}
    for line in open(path, encoding="utf-8"):
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        env[k] = v
    return env


def run(cmd, check=False):
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if check and proc.returncode != 0:
        raise RuntimeError(f"{cmd[0]} failed")
    return proc


DOCKER = os.environ.get("DOCKER_BIN", "docker")
SYSTEMCTL = os.environ.get("SYSTEMCTL_BIN", "systemctl")
PROC_ROOT = os.environ.get("POM_PROC_ROOT", "/proc")
FMT = (
    "{{.Id}}|{{.Image}}|{{.State.Status}}|{{.State.ExitCode}}|"
    "{{if index .State \"Health\"}}{{.State.Health.Status}}{{else}}none{{end}}|"
    '{{index .Config.Labels "org.opencontainers.image.revision"}}'
)


def containers(project, service, all_states=False):
    # Names, not ids: a supervised capture container can be recreated between listing and
    # inspecting, and the name resolves the current container while the old id 404s.
    cmd = [DOCKER, "ps"]
    if all_states:
        cmd.append("-a")
    cmd += [
        "--filter", f"label=com.docker.compose.project={project}",
        "--filter", f"label=com.docker.compose.service={service}",
        "--format", "{{.Names}}",
    ]
    return [line for line in run(cmd).stdout.split() if line]


def inspect(cid):
    out = run([DOCKER, "inspect", cid, "--format", FMT]).stdout.strip()
    parts = out.split("|")
    if len(parts) != 6:
        return None
    keys = ("id", "image", "status", "exit_code", "health", "revision")
    return dict(zip(keys, parts))


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def short(d):
    return d if not d or len(d) < 20 else d[:19] + "…"


class Release:
    def __init__(self):
        env = read_env(os.environ["BACKEND_IMAGE_ENV"])
        self.sha = env.get("POM_GIT_SHA_FULL", "")
        self.backend = {
            "image": env.get("POM_BACKEND_IMAGE", ""),
            "digests": {d for d in (env.get("POM_BACKEND_IMAGE_CONFIG_DIGEST"), env.get("POM_REGISTRY_MANIFEST_DIGEST")) if d},
            "config": env.get("POM_BACKEND_IMAGE_CONFIG_DIGEST", ""),
        }
        self.frontends = {}
        for app in ("admin", "user"):
            up = app.upper()
            self.frontends[app] = {
                "image": env.get(f"POM_{up}_IMAGE", ""),
                "digests": {d for d in (env.get(f"POM_{up}_IMAGE_CONFIG_DIGEST"), env.get(f"POM_{up}_REGISTRY_MANIFEST_DIGEST")) if d},
                "config": env.get(f"POM_{up}_IMAGE_CONFIG_DIGEST", ""),
            }
        manifest = json.load(open(os.environ["RELEASE_MANIFEST"], encoding="utf-8"))
        if (manifest.get("git") or {}).get("sha_full") != self.sha:
            raise SystemExit("verify-release-components: release manifest is for another commit")
        exe = (manifest.get("executables") or {}).get("pom-capture-supervisor") or {}
        self.supervisor_sha256 = exe.get("sha256", "")


def container_row(rel, name, project, service, art, require_health, one_shot=False):
    row = {
        "component": name,
        "expected_commit": rel.sha,
        "expected_digest": art["config"],
        "actual_commit": "",
        "actual_digest": "",
        "health": "missing",
        "ok": False,
        "problems": [],
    }
    if one_shot:
        ids = containers(project, service, all_states=True)
    else:
        ids = containers(project, service)
        stopped_or_old = [c for c in containers(project, service, all_states=True) if c not in ids]
        if stopped_or_old:
            row["note"] = f"{len(stopped_or_old)} stopped container(s) of this service present"
    if not ids:
        if one_shot:
            # `docker compose up migrate` normally leaves the exited container, but a cleanup
            # (or --rm) may remove it. The cutover runs migrate and fails the deploy if it did
            # not exit 0; an absent one-shot here is not a missing running component.
            row["health"] = "not retained"
            row["note"] = "one-shot container not retained after exit 0; the cutover ran it before verification"
            row["ok"] = True
        else:
            row["problems"].append("no running container")
        return row
    if len(ids) > 1 and not one_shot:
        row["problems"].append(f"{len(ids)} running containers (old container still running)")
    infos = []
    for _ in range(3):
        infos = [inspect(c) for c in ids]
        if infos and all(i is not None for i in infos):
            break
        time.sleep(1)
        ids = containers(project, service, all_states=one_shot)
        if not ids:
            break
    if not ids or not infos or any(i is None for i in infos):
        row["problems"].append("inspect failed")
        return row
    info = infos[0]
    row["actual_digest"] = info["image"]
    row["actual_commit"] = info["revision"]
    if one_shot:
        row["health"] = f"{info['status']} (exit {info['exit_code']})"
        if info["status"] != "exited" or info["exit_code"] != "0":
            row["problems"].append("did not exit 0")
    else:
        row["health"] = info["health"] if info["health"] != "none" else info["status"]
        if info["status"] != "running":
            row["problems"].append(f"state {info['status']}")
        if require_health and info["health"] != "healthy":
            row["problems"].append(f"health {info['health']}")
    for other in infos:
        if other["image"] not in art["digests"]:
            row["problems"].append(f"image {other['image'] or 'unknown'} is not the release")
        if other["revision"] != rel.sha:
            row["problems"].append(f"revision label {other['revision'] or 'none'} is not the release commit")
    row["ok"] = not row["problems"]
    return row


def supervisor_status(what):
    env_file = os.environ.get("CAPTURE_SUPERVISOR_ENV", "")
    proc = run([sys.executable, os.path.join(HERE, "supervisor-status.py"), env_file, what])
    if proc.returncode != 0:
        return None, (proc.stderr.strip() or f"{what} failed")
    try:
        return json.loads(proc.stdout), ""
    except ValueError:
        return None, f"{what} is not JSON"


def supervisor_row(rel):
    unit = os.environ.get("CAPTURE_SUPERVISOR_UNIT", "pom-capture-supervisor")
    binary = os.environ.get("CAPTURE_SUPERVISOR_BIN", os.path.expanduser("~/.local/bin/pom-capture-supervisor"))
    row = {
        "component": "capture-supervisor",
        "expected_commit": rel.sha,
        "expected_digest": f"sha256:{rel.supervisor_sha256}" if rel.supervisor_sha256 else "",
        "actual_commit": "",
        "actual_digest": "",
        "health": "missing",
        "ok": False,
        "problems": [],
    }
    if not rel.supervisor_sha256:
        row["problems"].append("release manifest has no pom-capture-supervisor sha256")
        return row
    show = run([SYSTEMCTL, "--user", "show", unit, "-p", "ActiveState", "-p", "MainPID"]).stdout
    props = dict(line.split("=", 1) for line in show.splitlines() if "=" in line)
    active, pid = props.get("ActiveState", ""), props.get("MainPID", "0")
    row["health"] = active or "unknown"
    if active != "active" or pid in ("", "0"):
        row["problems"].append(f"unit {unit} is {active or 'unknown'}")
        return row
    try:
        running_sha = sha256_file(os.path.join(PROC_ROOT, pid, "exe"))
    except OSError:
        row["problems"].append("cannot read the running executable")
        return row
    row["actual_digest"] = f"sha256:{running_sha}"
    if running_sha == rel.supervisor_sha256:
        row["actual_commit"] = rel.sha
    else:
        row["actual_commit"] = "not this release"
        row["problems"].append("the running supervisor is not the release executable (old binary or not restarted)")
    try:
        if sha256_file(binary) != rel.supervisor_sha256:
            row["problems"].append(f"{binary} is not the release executable (a restart would run it)")
    except OSError:
        row["problems"].append(f"{binary} missing")
    health, err = supervisor_status("health")
    if health is None or health.get("status") != "ok":
        row["problems"].append(f"/health not ok ({err or (health or {}).get('status')})")
    status, err = supervisor_status("status")
    if status is None:
        row["problems"].append(f"/status unavailable ({err})")
    else:
        bi = status.get("backend_image") or {}
        desired = (status.get("supervisor") or {}).get("desired")
        if bi.get("expected_image") != rel.backend["image"]:
            row["problems"].append(f"supervisor expects {bi.get('expected_image')}, not the release image")
        if bi.get("digest_mismatch") is not False:
            row["problems"].append(f"digest_mismatch={bi.get('digest_mismatch')}")
        if bi.get("running_container_image") not in rel.backend["digests"]:
            row["problems"].append("supervisor sees capture on another image")
        if desired != "running":
            row["problems"].append(f"capture desired state {desired}")
        if bi.get("stale_capture_pin_ignored"):
            row["note"] = f"stale POM_CAPTURE_IMAGE pin still in .env (ignored): {bi['stale_capture_pin_ignored']}"
        cap = status.get("capture") or {}
        rec = cap.get("recorder") or {}
        rec_state = rec.get("state")
        if rec_state not in (None, "running"):
            row["problems"].append(f"capture recorder {rec_state} ({rec.get('reason') or 'no reason'})")
        try:
            heartbeat = float(rec.get("heartbeat_age_ms"))
        except (TypeError, ValueError):
            heartbeat = None
        if heartbeat is not None and heartbeat > float(os.environ.get("CAPTURE_HEARTBEAT_MAX_MS", "180000")):
            row["problems"].append(f"capture recorder heartbeat {int(heartbeat)} ms old")
        row["health"] = f"{active}, health {(health or {}).get('status')}, desired {desired}, recorder {rec_state or 'unknown'}"
    row["ok"] = not row["problems"]
    return row


def live_trading_rows(project):
    rows = []
    for service in ("api", "worker"):
        row = {
            "component": f"CONFIRM_LIVE_TRADING ({service})",
            "expected_commit": "-",
            "expected_digest": "false",
            "actual_commit": "-",
            "actual_digest": "",
            "health": "-",
            "ok": False,
            "problems": [],
        }
        ids = containers(project, service)
        if not ids:
            row["problems"].append("no running container")
        else:
            # Exit status only: the value is compared inside the container, never printed.
            proc = run([DOCKER, "exec", ids[0], "sh", "-c", 'test "$CONFIRM_LIVE_TRADING" = false'])
            row["actual_digest"] = "false" if proc.returncode == 0 else "NOT false"
            if proc.returncode != 0:
                row["problems"].append("CONFIRM_LIVE_TRADING is not false")
        row["ok"] = not row["problems"]
        rows.append(row)
    return rows


def collect(rel):
    project = os.environ["POM_COMPOSE_PROJECT"]
    capture_project = os.environ.get("CAPTURE_PROJECT", "pom-market-capture")
    rows = [
        container_row(rel, "api", project, "api", rel.backend, True),
        container_row(rel, "worker", project, "worker", rel.backend, True),
        container_row(rel, "historical-replay-worker", project, "historical-replay-worker", rel.backend, True),
        container_row(rel, "clob-capture", capture_project, "clob-capture", rel.backend, False),
        supervisor_row(rel),
        container_row(rel, "admin", project, "admin", rel.frontends["admin"], True),
        container_row(rel, "user", project, "user", rel.frontends["user"], True),
    ]
    migrate = container_row(rel, "migrate", project, "migrate", rel.backend, False, one_shot=True)
    if os.environ.get("SKIP_MIGRATE") == "1":
        migrate["note"] = "SKIP_MIGRATE=1: informational"
        migrate["ok"] = True
    rows.append(migrate)
    rows += live_trading_rows(project)
    return rows


def table(rows):
    out = [
        "| Component | Expected commit | Expected digest | Actual commit | Actual digest | Health | Result |",
        "|---|---|---|---|---|---|---|",
    ]
    for r in rows:
        result = "OK" if r["ok"] else "FAIL: " + "; ".join(r["problems"])
        if r.get("note"):
            result += f" ({r['note']})"
        out.append(
            f"| {r['component']} | {r['expected_commit'][:12]} | {short(r['expected_digest'])} | "
            f"{(r['actual_commit'] or '-')[:16]} | {short(r['actual_digest']) or '-'} | {r['health']} | {result} |"
        )
    return "\n".join(out)


def main():
    rel = Release()
    if not rel.sha or not rel.backend["digests"]:
        raise SystemExit("verify-release-components: release env has no identity")
    for app, art in rel.frontends.items():
        if not art["digests"]:
            raise SystemExit(f"verify-release-components: release env has no {app} image")
    attempts = int(os.environ.get("VERIFY_ATTEMPTS", "24"))
    interval = float(os.environ.get("VERIFY_INTERVAL_SEC", "10"))
    rows = []
    for attempt in range(1, attempts + 1):
        rows = collect(rel)
        if all(r["ok"] for r in rows):
            break
        if attempt < attempts:
            time.sleep(interval)
    ok = all(r["ok"] for r in rows)
    print(f"verify-release-components: release {rel.sha}")
    print(table(rows))
    out = os.environ.get("VERIFY_OUT_JSON")
    if out:
        with open(out, "w", encoding="utf-8") as f:
            json.dump({"release": rel.sha, "ok": ok, "components": rows}, f, indent=2)
            f.write("\n")
    if not ok:
        failed = ", ".join(r["component"] for r in rows if not r["ok"])
        raise SystemExit(f"verify-release-components: FAILED ({failed}); the deploy is not a success")
    print("verify-release-components: OK every component runs the release")


if __name__ == "__main__":
    main()
