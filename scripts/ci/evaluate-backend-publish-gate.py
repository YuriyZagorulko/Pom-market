#!/usr/bin/env python3
"""Mirror publish-registry job if: logic from backend-image.yml (semantic regression)."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Optional


@dataclass(frozen=True)
class PublishGateInput:
    event_name: str
    ref: str
    publish_registry: bool
    publish_only: bool
    detect_result: str
    required: str
    qualified_result: str
    gdsm_result: str


def publish_allowed(inp: PublishGateInput) -> bool:
    """Return True when publish-registry would run (matches workflow if:)."""
    if inp.detect_result != "success":
        return False
    if inp.required == "true" and inp.gdsm_result != "success":
        return False

    main_push = (
        inp.event_name == "push"
        and inp.ref == "refs/heads/main"
        and inp.qualified_result == "success"
    )
    dispatch_publish = (
        inp.event_name == "workflow_dispatch"
        and inp.publish_registry
        and (inp.qualified_result == "success" or inp.publish_only)
    )
    return main_push or dispatch_publish


def gdsm_job_runs(inp: PublishGateInput) -> bool:
    """gdsm-db-validation when qualified ok, detect ok, required, main or dispatch publish."""
    if inp.qualified_result != "success":
        return False
    if inp.detect_result != "success":
        return False
    if inp.required != "true":
        return False
    if inp.event_name == "push" and inp.ref == "refs/heads/main":
        return True
    if (
        inp.event_name == "workflow_dispatch"
        and inp.publish_registry
        and not inp.publish_only
    ):
        return True
    return False


CASES = [
    ("main push optional skip", PublishGateInput("push", "refs/heads/main", False, False, "success", "false", "success", "skipped"), True),
    ("main push required pass", PublishGateInput("push", "refs/heads/main", False, False, "success", "true", "success", "success"), True),
    ("main push required fail", PublishGateInput("push", "refs/heads/main", False, False, "success", "true", "success", "failure"), False),
    ("main push required skipped", PublishGateInput("push", "refs/heads/main", False, False, "success", "true", "success", "skipped"), False),
    ("main push detect fail", PublishGateInput("push", "refs/heads/main", False, False, "failure", "false", "success", "skipped"), False),
    ("main push build fail", PublishGateInput("push", "refs/heads/main", False, False, "success", "false", "failure", "skipped"), False),
    ("PR blocked", PublishGateInput("pull_request", "refs/pull/1/merge", False, False, "success", "true", "success", "success"), False),
    ("dispatch publish optional", PublishGateInput("workflow_dispatch", "refs/heads/main", True, False, "success", "false", "success", "skipped"), True),
    ("dispatch publish required ok", PublishGateInput("workflow_dispatch", "refs/heads/main", True, False, "success", "true", "success", "success"), True),
    ("dispatch publish required skipped", PublishGateInput("workflow_dispatch", "refs/heads/main", True, False, "success", "true", "success", "skipped"), False),
    ("dispatch publish-only", PublishGateInput("workflow_dispatch", "refs/heads/main", True, True, "success", "false", "skipped", "skipped"), True),
    ("dispatch detect fail", PublishGateInput("workflow_dispatch", "refs/heads/main", True, False, "failure", "false", "success", "skipped"), False),
    ("resolve fail detect skipped", PublishGateInput("push", "refs/heads/main", False, False, "skipped", "false", "skipped", "skipped"), False),
    ("invalid git_ref resolve skipped", PublishGateInput("workflow_dispatch", "refs/heads/main", True, False, "skipped", "false", "skipped", "skipped"), False),
]


GDSM_CASES = [
    ("main required runs gdsm", PublishGateInput("push", "refs/heads/main", False, False, "success", "true", "success", "success"), True),
    ("PR does not run gdsm in backend wf", PublishGateInput("pull_request", "refs/pull/1/merge", False, False, "success", "true", "success", "skipped"), False),
    ("dispatch publish runs gdsm", PublishGateInput("workflow_dispatch", "refs/heads/main", True, False, "success", "true", "success", "success"), True),
    ("dispatch no publish skips gdsm", PublishGateInput("workflow_dispatch", "refs/heads/main", False, False, "success", "true", "success", "skipped"), False),
]


def main() -> int:
    errors: list[str] = []
    for name, inp, want in CASES:
        got = publish_allowed(inp)
        if got != want:
            errors.append(f"publish {name}: want {want} got {got}")
    for name, inp, want in GDSM_CASES:
        got = gdsm_job_runs(inp)
        if got != want:
            errors.append(f"gdsm {name}: want {want} got {got}")
    if errors:
        for e in errors:
            print(e, flush=True)
        return 1
    print("evaluate-backend-publish-gate: OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())