#!/usr/bin/env python3
"""Provenance check of the release run before production-deploy.yml downloads its artifact.

Usage: check-release-run.py RUN_JSON PUBLISH_CONCLUSIONS --repo OWNER/NAME --workflow-id ID
                            --sha SHA --mode automatic|manual

RUN_JSON is `GET /repos/{repo}/actions/runs/{id}`. PUBLISH_CONCLUSIONS holds the conclusion of
every job named "Publish to GHCR" in that run, one per line.

Both modes: the run belongs to this repository (not a fork), is the backend image workflow
(workflow id and path), ran on main, and its single "Publish to GHCR" job succeeded.
Automatic: additionally a push of exactly SHA whose whole run concluded success.
Manual: a push run must be of exactly SHA. A workflow_dispatch publish run may have built
another ref; there the artifact identity check (verify-deploy-authorization.sh) binds SHA.
"""
import argparse
import json
import sys

WORKFLOW_PATH = ".github/workflows/backend-image.yml"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("run_json")
    ap.add_argument("publish")
    ap.add_argument("--repo", required=True)
    ap.add_argument("--workflow-id", required=True, type=int)
    ap.add_argument("--sha", required=True)
    ap.add_argument("--mode", required=True, choices=("automatic", "manual"))
    a = ap.parse_args()

    run = json.load(open(a.run_json))
    publish = [line.strip() for line in open(a.publish) if line.strip()]
    errors = []

    def want(field, got, expected):
        if got != expected:
            errors.append(f"{field} is {got!r}, expected {expected!r}")

    want("repository", (run.get("repository") or {}).get("full_name"), a.repo)
    want("head_repository", (run.get("head_repository") or {}).get("full_name"), a.repo)
    want("workflow_id", run.get("workflow_id"), a.workflow_id)
    want("path", run.get("path"), WORKFLOW_PATH)
    want("head_branch", run.get("head_branch"), "main")
    want("status", run.get("status"), "completed")
    if publish != ["success"]:
        errors.append(f"Publish to GHCR conclusions are {publish}, expected exactly one success")

    event = run.get("event")
    if a.mode == "automatic":
        want("event", event, "push")
        want("conclusion", run.get("conclusion"), "success")
        want("head_sha", run.get("head_sha"), a.sha)
    else:
        if event not in ("push", "workflow_dispatch"):
            errors.append(f"event is {event!r}, expected push or workflow_dispatch")
        if event == "push":
            want("head_sha", run.get("head_sha"), a.sha)

    if errors:
        for e in errors:
            print(f"check-release-run: run {run.get('id')}: {e}", file=sys.stderr)
        return 1
    print(f"check-release-run: run {run.get('id')} ({event}, {run.get('head_sha')}) is a published "
          f"backend image release of {a.repo}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
