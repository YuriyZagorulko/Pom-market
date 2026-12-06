import { describe, expect, it } from "vitest";
import {
  DEFAULT_RUN_STALE_SECS,
  formatDuration,
  formatEta,
  formatEventsLine,
  formatHeartbeat,
  formatIntegrityScope,
  heartbeatAgeSeconds,
  isRunStalled,
  progressPercent,
  runStatusLabel,
  stageLabel,
} from "./historical-replay-progress";

describe("historical-replay-progress", () => {
  it("labels known stages", () => {
    expect(stageLabel("gdsm_execution")).toBe("GDSM execution");
    expect(stageLabel("tape_metrics_scan")).toBe("Scanning historical data");
    expect(stageLabel("dataset_preparation")).toBe("Dataset preparation");
    expect(stageLabel("queued")).toBe("Queued");
  });

  it("formats events without inventing totals", () => {
    expect(formatEventsLine({ events_processed: 100 })).toContain("100");
    expect(formatEventsLine({ events_processed: 5, events_total: 10 })).toBe("5 / 10 events");
    expect(formatEventsLine({ events_processed: 5, events_total: 10, events_total_is_estimate: true })).toBe(
      "5 / ~10 events",
    );
  });

  it("computes percent from steps", () => {
    expect(progressPercent({ total_steps: 100, completed_steps: 25 })).toBe(25);
  });

  it("does not derive a percentage from an estimate alone", () => {
    expect(progressPercent({ events_total: 1000, events_processed: 250, events_total_is_estimate: true })).toBeNull();
    expect(progressPercent({ total_steps: 100, completed_steps: 10, events_total_is_estimate: true })).toBe(10);
    expect(progressPercent({ events_processed: 10 })).toBeNull();
  });

  it("does not fabricate ETA display", () => {
    expect(formatEta(null)).toBe("—");
    expect(formatEta(undefined)).toBe("—");
  });

  it("formats elapsed time", () => {
    expect(formatDuration(125)).toBe("2m 5s");
  });

  it("treats a running run with a live lease as healthy", () => {
    const now = Date.parse("2024-01-01T00:10:00Z");
    const lockedAt = new Date(now - 5_000).toISOString();
    expect(isRunStalled("running", lockedAt, undefined, now)).toBe(false);
  });

  it("calls a running run stalled only after the lease window expires", () => {
    const now = Date.parse("2024-01-01T00:10:00Z");
    const fresh = new Date(now - (DEFAULT_RUN_STALE_SECS - 1) * 1000).toISOString();
    const stale = new Date(now - (DEFAULT_RUN_STALE_SECS + 1) * 1000).toISOString();
    expect(isRunStalled("running", fresh, undefined, now)).toBe(false);
    expect(isRunStalled("running", stale, undefined, now)).toBe(true);
    expect(isRunStalled("running", null, undefined, now)).toBe(false);
  });

  it("prefers the backend health verdict when present", () => {
    expect(isRunStalled("running", null, true)).toBe(true);
    expect(isRunStalled("running", new Date().toISOString(), false)).toBe(false);
    expect(isRunStalled("completed", null, true)).toBe(false);
    expect(isRunStalled("paused", null, true)).toBe(false);
  });

  it("distinguishes queued from running and stalled", () => {
    expect(runStatusLabel("ready", false)).toBe("queued");
    expect(runStatusLabel("running", false)).toBe("running");
    expect(runStatusLabel("running", true)).toBe("stalled");
    expect(runStatusLabel("completed", false)).toBe("completed");
  });

  it("reports the real heartbeat age instead of implying activity", () => {
    const now = Date.parse("2026-12-06T12:00:00.000Z");
    expect(heartbeatAgeSeconds(undefined, now)).toBeNull();
    expect(heartbeatAgeSeconds({ last_progress_at: "not a date" }, now)).toBeNull();
    expect(
      heartbeatAgeSeconds({ last_progress_at: "2026-12-06T11:59:45.000Z" }, now),
    ).toBe(15);
    expect(formatHeartbeat({ last_progress_at: "2026-12-06T11:59:45.000Z" }, now)).toBe(
      "15s ago",
    );
    expect(formatHeartbeat(undefined, now)).toBe("—");
  });

  it("describes the integrity scope without claiming an unchecked archive", () => {
    expect(formatIntegrityScope(undefined)).toBe("—");
    expect(formatIntegrityScope({ integrity_archive_checked: false })).toBe("not checked");
    expect(
      formatIntegrityScope({
        integrity_archive_checked: true,
        integrity_verified_files: 118,
        integrity_unverified_files: 2,
      }),
    ).toBe("118 verified · 2 unverified");
  });
});