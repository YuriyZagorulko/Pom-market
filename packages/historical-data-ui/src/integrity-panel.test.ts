import { describe, expect, it } from "vitest";

import {
  formatAge,
  formatBytes,
  integrityVerdict,
  isIntegrityRunning,
  type IntegritySummary,
} from "./integrity-panel";

function summary(overrides: Partial<IntegritySummary> = {}): IntegritySummary {
  return {
    status: null,
    never_run: false,
    files_total: 0,
    files_checked: 0,
    files_reused: 0,
    files_new: 0,
    files_changed: 0,
    files_ok: 0,
    files_corrupt: 0,
    files_unreadable: 0,
    files_missing: 0,
    files_removed: 0,
    bytes_checked: 0,
    verified_files: 0,
    verified_bytes: 0,
    problem_files: 0,
    pending: { files: 0, bytes: 0, never_checked: 0, archive_fully_verified: false },
    problems: [],
    ...overrides,
  };
}

describe("integrity panel", () => {
  it("says the archive was never verified when no check has run", () => {
    const text = integrityVerdict(summary({ status: null, never_run: true }));
    expect(text).toContain("never run");
    expect(text).toContain("not been verified");
  });

  it("reports new or changed files as an incomplete verification", () => {
    const text = integrityVerdict(
      summary({
        status: "completed",
        pending: { files: 3, bytes: 100, never_checked: 1, archive_fully_verified: false },
      }),
    );
    expect(text).toContain("not fully verified");
    expect(text).toContain("3");
  });

  it("surfaces problem files ahead of pending work", () => {
    const text = integrityVerdict(
      summary({
        status: "completed_with_errors",
        problem_files: 2,
        pending: { files: 0, bytes: 0, never_checked: 0, archive_fully_verified: false },
      }),
    );
    expect(text).toContain("2 problem file(s)");
  });

  it("treats queued and running checks as in progress", () => {
    expect(isIntegrityRunning(summary({ status: "queued" }))).toBe(true);
    expect(isIntegrityRunning(summary({ status: "running" }))).toBe(true);
    expect(isIntegrityRunning(summary({ status: "completed" }))).toBe(false);
    expect(isIntegrityRunning(null)).toBe(false);
  });

  it("formats sizes and heartbeat ages", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(2048)).toBe("2.0 KB");
    const now = Date.parse("2026-12-06T12:00:00.000Z");
    expect(formatAge("2026-12-06T11:59:30.000Z")).toContain("ago");
    expect(formatAge(null)).toBe("—");
    expect(now).toBeGreaterThan(0);
  });
});
