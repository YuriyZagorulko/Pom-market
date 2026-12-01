import { describe, expect, it } from "vitest";

import { canStartRecording, startRecordingLabel } from "./recording-controls";

describe("canStartRecording", () => {
  it("allows resume when desired is running but capture process is down", () => {
    expect(
      canStartRecording(
        { supervisor_desired: "running", capture_process_running: false, supervisor_operation: "idle" },
        null,
      ),
    ).toBe(true);
  });

  it("blocks start when already recording", () => {
    expect(
      canStartRecording(
        { supervisor_desired: "running", capture_process_running: true, recording_active: true },
        null,
      ),
    ).toBe(false);
  });

  it("allows reconcile while process is up but recording is not active yet", () => {
    expect(
      canStartRecording(
        { supervisor_desired: "running", capture_process_running: true, recording_active: false },
        null,
      ),
    ).toBe(true);
  });

  it("allows cold start when desired is stopped", () => {
    expect(
      canStartRecording({ supervisor_desired: "stopped", capture_process_running: false }, null),
    ).toBe(true);
  });

  it("blocks while operation is starting", () => {
    expect(canStartRecording({ supervisor_operation: "starting" }, null)).toBe(false);
  });
});

describe("startRecordingLabel", () => {
  it("shows Resume when recovering a stopped process", () => {
    expect(
      startRecordingLabel({ supervisor_desired: "running", capture_process_running: false }, null),
    ).toBe("Resume recording");
  });
});