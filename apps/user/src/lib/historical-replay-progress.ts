export type ReplayProgress = {
  status?: string;
  current_stage?: string;
  current_operation?: string;
  progress_percent?: number | null;
  events_total?: number | null;
  events_total_is_estimate?: boolean;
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
  last_progress_at?: string | null;
  error?: string | null;
  partial?: boolean;
  gaps?: number;
  last_ts?: number;
  markets_total?: number;
  markets_completed?: number;
  decisions_evaluated?: number;
  orders_generated?: number;
  orders_filled?: number;
  merges_performed?: number;
  capital_available?: string;
  current_market?: string;
  current_market_ts?: number;
  integrity_verified_files?: number | null;
  integrity_unverified_files?: number | null;
  integrity_archive_checked?: boolean | null;
};

const STAGE_LABELS: Record<string, string> = {
  queued: "Queued",
  claiming: "Claiming job",
  catalog_validation: "Catalog validation",
  tape_metrics_scan: "Scanning historical data",
  dataset_preparation: "Dataset preparation",
  chunk_loading: "Chunk loading",
  engine_initialization: "Engine initialization",
  historical_processing: "Historical processing",
  gdsm_execution: "GDSM execution",
  results_aggregation: "Results aggregation",
  finalization: "Finalizing report",
  completed: "Completed",
  failed: "Failed",
  paused: "Paused",
  stopped: "Stopped",
};

export function stageLabel(stage?: string): string {
  if (!stage) return "—";
  return STAGE_LABELS[stage] ?? stage.replaceAll("_", " ");
}

/**
 * Lease window after which a run is considered stalled. Mirrors the worker's
 * `GDSM_REPLAY_LOCK_STALE_SECS` default: before that, a quiet progress counter is
 * normal (long merge or a 120-step batch) and must not be shown as stalled.
 */
export const DEFAULT_RUN_STALE_SECS = 120;

export function progressPercent(p: ReplayProgress | undefined): number | null {
  if (p?.progress_percent != null && Number.isFinite(p.progress_percent)) {
    return Math.min(100, Math.max(0, p.progress_percent));
  }
  // Measured step basis first: this is the only honest denominator.
  if (p?.total_steps != null && p.total_steps > 0) {
    const done = p.completed_steps ?? 0;
    return Math.min(100, Math.max(0, (done / p.total_steps) * 100));
  }
  if (p?.events_total_is_estimate) {
    // Catalog estimates are a scale, not a measured denominator.
    return null;
  }
  if (p?.events_total != null && p.events_total > 0) {
    const done = p.events_processed ?? 0;
    return Math.min(100, Math.max(0, (done / p.events_total) * 100));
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

/**
 * Seconds since the worker last wrote progress. The UI must show a real heartbeat time
 * instead of implying activity: a long catalog validation or merge legitimately writes
 * few counters, but the heartbeat keeps moving.
 */
export function heartbeatAgeSeconds(
  p: ReplayProgress | undefined,
  now: number = Date.now(),
): number | null {
  const stamp = p?.last_progress_at;
  if (!stamp) return null;
  const at = Date.parse(stamp);
  if (!Number.isFinite(at)) return null;
  return Math.max(0, Math.round((now - at) / 1000));
}

export function formatHeartbeat(
  p: ReplayProgress | undefined,
  now: number = Date.now(),
): string {
  const age = heartbeatAgeSeconds(p, now);
  if (age == null) return "—";
  return `${formatDuration(age)} ago`;
}

/**
 * How many of the scoped segments have an integrity verdict that still matches.
 * The archive is never required to have been checked: "not checked" is a valid state.
 */
export function formatIntegrityScope(p: ReplayProgress | undefined): string {
  if (p?.integrity_archive_checked === false) return "not checked";
  const verified = p?.integrity_verified_files;
  const unverified = p?.integrity_unverified_files;
  if (verified == null && unverified == null) return "—";
  return `${verified ?? 0} verified · ${unverified ?? 0} unverified`;
}

/**
 * A run is stalled only when the worker's lease (`locked_at`) stopped being
 * renewed. A quiet progress counter alone is never enough: long Parquet scans,
 * dataset preparation and 120-step batches legitimately hold the counter still.
 */
export function isRunStalled(
  status: string,
  lockedAt?: string | null,
  stalled?: boolean,
  now: number = Date.now(),
): boolean {
  if (status !== "running") return false;
  if (stalled !== undefined) return stalled;
  if (!lockedAt) return false;
  const ageMs = now - new Date(lockedAt).getTime();
  if (!Number.isFinite(ageMs)) return false;
  return ageMs > DEFAULT_RUN_STALE_SECS * 1000;
}

/** Status text for the Runs table: queued ≠ running ≠ stalled. */
export function runStatusLabel(status: string, stalled: boolean): string {
  if (status === "running" && stalled) return "stalled";
  if (status === "ready") return "queued";
  return status;
}

export function formatEventsLine(p: ReplayProgress | undefined): string {
  if (!p) return "—";
  const done = p.events_processed ?? p.completed_steps ?? 0;
  const total = p.events_total ?? p.total_steps;
  if (total == null || total <= 0) {
    return `${done.toLocaleString()} events processed`;
  }
  const approx = p.events_total_is_estimate ? "~" : "";
  return `${done.toLocaleString()} / ${approx}${total.toLocaleString()} events`;
}

export function formatChunksLine(p: ReplayProgress | undefined): string {
  if (!p) return "—";
  const done = p.chunks_processed ?? 0;
  const total = p.chunks_total;
  if (total == null) return `${done.toLocaleString()} files processed`;
  return `${done.toLocaleString()} / ${total.toLocaleString()} files`;
}