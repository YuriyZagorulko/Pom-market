import { describe, expect, it } from "vitest";

import { canStartRecording, recordingState, recordingStateLabel, startRecordingLabel } from "./recording-controls";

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
describe("recordingState", () => {
  it("prefers the API recording_state", () => {
    expect(recordingStateLabel({ recording_state: "degraded", recording_phase: "recording_active" })).toBe(
      "Degraded",
    );
  });

  it("maps each gate phase to one of the six states", () => {
    const cases: Array<[string | undefined, string]> = [
      ["recording_active", "running"],
      ["degraded", "degraded"],
      ["stopping", "stopping"],
      ["error", "error"],
      ["starting", "starting"],
      ["connecting", "starting"],
      ["stopped", "stopped"],
      [undefined, "stopped"],
    ];
    for (const [phase, state] of cases) {
      expect(recordingState({ recording_phase: phase })).toBe(state);
    }
  });

  it("ignores an unknown recording_state", () => {
    expect(recordingState({ recording_state: "weird", recording_phase: "recording_active" })).toBe("running");
  });

  it("blocks start and labels the button while stopping", () => {
    expect(canStartRecording({ recording_state: "stopping", supervisor_desired: "stopped" }, null)).toBe(false);
    expect(startRecordingLabel({ recording_state: "stopping" }, null)).toBe("Stopping…");
  });
});
