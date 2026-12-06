/** Poll interval for replay run list while jobs are queued or in progress. */
export const REPLAY_RUN_LIST_POLL_MS = 2_500;

export type ReplayRunPollRow = { status: string };

const ACTIVE_STATUSES = new Set(["ready", "running", "paused"]);

export function replayRunStatusNeedsPolling(status: string): boolean {
  return ACTIVE_STATUSES.has(status);
}

export function replayRunListNeedsPolling(runs: ReplayRunPollRow[]): boolean {
  return runs.some((row) => replayRunStatusNeedsPolling(row.status));
}

export type ReplayRunsListPollerDeps = {
  intervalMs: number;
  /** Fetches runs; return value drives whether polling continues. */
  fetchRuns: () => Promise<ReplayRunPollRow[]>;
  onRuns?: (runs: ReplayRunPollRow[]) => void;
  isDocumentHidden?: () => boolean;
  setIntervalFn?: typeof setInterval;
  clearIntervalFn?: typeof clearInterval;
  addVisibilityListener?: (handler: () => void) => void;
  removeVisibilityListener?: (handler: () => void) => void;
};

/**
 * Fetches the run list once on start, then polls only while {@link replayRunListNeedsPolling}.
 * Pauses the timer while the document is hidden; refetches once when visible again.
 */
export class ReplayRunsListPoller {
  private timer: ReturnType<typeof setInterval> | undefined;

  private inFlight = false;

  private stopped = false;

  private readonly setIntervalFn: typeof setInterval;

  private readonly clearIntervalFn: typeof clearInterval;

  private readonly onVisibilityChange: () => void;

  constructor(private readonly deps: ReplayRunsListPollerDeps) {
    this.setIntervalFn = deps.setIntervalFn ?? setInterval;
    this.clearIntervalFn = deps.clearIntervalFn ?? clearInterval;
    this.onVisibilityChange = () => {
      if (this.stopped) return;
      if (this.deps.isDocumentHidden?.()) {
        this.clearTimer();
        return;
      }
      void this.tick();
    };
  }

  start(): void {
    this.stopped = false;
    this.deps.addVisibilityListener?.(this.onVisibilityChange);
    void this.tick();
  }

  stop(): void {
    this.stopped = true;
    this.clearTimer();
    this.deps.removeVisibilityListener?.(this.onVisibilityChange);
  }

  private clearTimer(): void {
    if (this.timer !== undefined) {
      this.clearIntervalFn(this.timer);
      this.timer = undefined;
    }
  }

  private reschedule(runs: ReplayRunPollRow[]): void {
    this.clearTimer();
    if (this.stopped || this.deps.isDocumentHidden?.()) return;
    if (!replayRunListNeedsPolling(runs)) return;
    this.timer = this.setIntervalFn(() => void this.tick(), this.deps.intervalMs);
  }

  async tick(): Promise<void> {
    if (this.stopped) return;
    if (this.deps.isDocumentHidden?.()) return;
    if (this.inFlight) return;
    this.inFlight = true;
    try {
      const runs = await this.deps.fetchRuns();
      if (this.stopped) return;
      this.deps.onRuns?.(runs);
      this.reschedule(runs);
    } finally {
      this.inFlight = false;
    }
  }
}