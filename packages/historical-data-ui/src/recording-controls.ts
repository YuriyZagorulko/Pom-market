/** Start/stop affordances for admin historical capture controls. */

export type RecordingControlStatus = {
  supervisor_desired?: string;
  supervisor_operation?: string;
  capture_process_running?: boolean;
  recording_active?: boolean;
  recording_phase?: string;
  connection_status?: string;
  supervisor_last_error?: string | null;
};

export function canStartRecording(
  status: RecordingControlStatus,
  busy: "start" | "stop" | null,
): boolean {
  if (busy !== null) return false;
  if (status.supervisor_operation === "starting") return false;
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