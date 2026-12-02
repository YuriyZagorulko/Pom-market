/** Start/stop affordances for GDSM paper execution on the strategy detail page. */

export type GdsmStrategyStatus = "draft" | "running" | "stopped" | "halted" | string;

export type GdsmPaperBusy = "start" | "stop" | null;

export function isPaperRunning(status: GdsmStrategyStatus): boolean {
  return status === "running";
}

export function isPaperStopped(status: GdsmStrategyStatus): boolean {
  return status === "stopped" || status === "draft" || status === "halted";
}

export function canStartPaper(
  status: GdsmStrategyStatus,
  universeLen: number,
  busy: GdsmPaperBusy,
): boolean {
  if (busy !== null) return false;
  if (isPaperRunning(status)) return false;
  if (universeLen === 0) return false;
  return isPaperStopped(status);
}

export function canStopPaper(status: GdsmStrategyStatus, busy: GdsmPaperBusy): boolean {
  if (busy !== null) return false;
  return isPaperRunning(status);
}

export function startPaperLabel(status: GdsmStrategyStatus, busy: GdsmPaperBusy): string {
  if (busy === "start") return "Starting...";
  if (isPaperRunning(status)) return "Start Paper";
  return "Start Paper";
}

export function stopPaperLabel(status: GdsmStrategyStatus, busy: GdsmPaperBusy): string {
  if (busy === "stop") return "Stopping...";
  return "Stop Paper";
}

export const EMPTY_UNIVERSE_START_HINT =
  "No markets selected. Add markets before starting.";