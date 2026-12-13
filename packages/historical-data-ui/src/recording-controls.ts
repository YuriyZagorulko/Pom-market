/** Start/stop affordances for admin historical capture controls. */

export type RecordingControlStatus = {
  supervisor_desired?: string;
  supervisor_operation?: string;
  capture_process_running?: boolean;
  recording_active?: boolean;
  recording_phase?: string;
  /** Six operator states from the API: starting, running, stopping, stopped, error, degraded. */
  recording_state?: string;
  connection_status?: string;
  supervisor_last_error?: string | null;
};

export function canStartRecording(
  status: RecordingControlStatus,
  busy: "start" | "stop" | null,
): boolean {
  if (busy !== null) return false;
  if (status.supervisor_operation === "starting") return false;
  if (recordingState(status) === "stopping") return false;
  if (status.recording_active) return false;
  if (status.supervisor_desired === "stopped") return true;
  if (!status.capture_process_running) return true;
  // Idempotent reconcile while desired=running (reconnecting, warming up, supervisor drift).
  return true;
}

export function startRecordingLabel(
  status: RecordingControlStatus,
  busy: "start" | "stop" | null,
): string {
  if (busy === "start") return "Starting…";
  if (recordingState(status) === "stopping") return "Stopping…";
  if (status.supervisor_last_error) return "Retry recording";
  if (status.recording_active) return "Recording";
  const phase = status.recording_phase ?? "";
  if (phase === "connecting" || status.connection_status === "reconnecting") return "Reconnecting…";
  if (phase === "error") return "Error — retry";
  if (status.supervisor_desired === "running" && !status.capture_process_running) {
    return "Resume recording";
  }
  if (status.supervisor_desired === "running" && status.capture_process_running) {
    return "Recording (degraded)";
  }
  return "Start recording";
}

export type RecordingState = "starting" | "running" | "stopping" | "stopped" | "error" | "degraded";

const STATE_LABELS: Record<RecordingState, string> = {
  starting: "Starting",
  running: "Running",
  stopping: "Stopping",
  stopped: "Stopped",
  error: "Error",
  degraded: "Degraded",
};

/**
 * The recorder state shown to operators. The API's `recording_state` is authoritative
 * (derived from Capture V2 `status.json`); `recording_phase` is the fallback for an API
 * that predates it.
 */
export function recordingState(status: RecordingControlStatus): RecordingState {
  const direct = status.recording_state;
  if (direct && direct in STATE_LABELS) return direct as RecordingState;
  switch (status.recording_phase) {
    case "recording_active":
      return "running";
    case "degraded":
      return "degraded";
    case "stopping":
      return "stopping";
    case "error":
      return "error";
    case "starting":
    case "connecting":
      return "starting";
    default:
      return "stopped";
  }
}

export function recordingStateLabel(status: RecordingControlStatus): string {
  return STATE_LABELS[recordingState(status)];
}
