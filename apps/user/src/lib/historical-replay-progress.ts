export type ReplayProgress = {
  status?: string;
  current_stage?: string;
  progress_percent?: number | null;
  events_total?: number | null;
  events_processed?: number;
  chunks_total?: number | null;
  chunks_processed?: number;
  total_steps?: number;
  completed_steps?: number;
  started_at?: string;
  elapsed_seconds?: number | null;
  estimated_remaining_seconds?: number | null;
  events_per_second?: number | null;
  memory_used_bytes?: number | null;
  memory_limit_bytes?: number | null;
  disk_used_bytes?: number | null;
  last_checkpoint_at?: string | null;
  error?: string | null;
  partial?: boolean;
  gaps?: number;
  last_ts?: number;
};

const STAGE_LABELS: Record<string, string> = {
  queued: "Queued",
  catalog_validation: "Catalog validation",
  dataset_preparation: "Dataset preparation",
  chunk_loading: "Chunk loading",
  historical_processing: "Historical processing",
  gdsm_execution: "GDSM execution",
  results_aggregation: "Results aggregation",
  finalization: "Finalization",
  completed: "Completed",
  failed: "Failed",
};

export function stageLabel(stage?: string): string {
  if (!stage) return "—";
  return STAGE_LABELS[stage] ?? stage.replaceAll("_", " ");
}

export function progressPercent(p: ReplayProgress | undefined): number | null {
  if (p?.progress_percent != null && Number.isFinite(p.progress_percent)) {
    return Math.min(100, Math.max(0, p.progress_percent));
  }
  const total = p?.total_steps ?? p?.events_total;
  const done = p?.completed_steps ?? p?.events_processed;
  if (total != null && total > 0 && done != null) {
    return Math.min(100, (done / total) * 100);
  }
  return null;
}

export function formatDuration(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds)) return "—";
  const s = Math.max(0, Math.floor(seconds));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = s % 60;
  if (h > 0) return `${h}h ${m}m ${r}s`;
  if (m > 0) return `${m}m ${r}s`;
  return `${r}s`;
}

export function formatEta(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds)) return "—";
  return formatDuration(seconds);
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes)) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value >= 10 || unit === 0 ? 0 : 1)} ${units[unit]}`;
}

export function formatRate(eventsPerSecond: number | null | undefined): string {
  if (eventsPerSecond == null || !Number.isFinite(eventsPerSecond) || eventsPerSecond <= 0) {
    return "—";
  }
  return `${eventsPerSecond.toFixed(1)} events/s`;
}

export function isRunStalled(
  status: string,
  lockedAt: string | null | undefined,
  stalled?: boolean,
): boolean {
  if (status !== "running") return false;
  if (stalled) return true;
  if (!lockedAt) return false;
  const ms = Date.now() - new Date(lockedAt).getTime();
  return ms > 120_000;
}