import { afterEach, describe, expect, it, vi } from "vitest";

import {
  findMatchingActiveRun,
  replayConfigMatchesRun,
  submitReplayLaunch,
  type ReplayLaunchBody,
  type ReplayRunSummary,
} from "./historical-replay-submit";

const body: ReplayLaunchBody = {
  capital: "1000",
  markets: [
    { condition_id: "0xaaa", yes_token: "y1", no_token: "n1", end_ts: 1_900_000_000 },
    { condition_id: "0xbbb", yes_token: "y2", no_token: "n2", end_ts: 1_900_000_100 },
  ],
  from_ms: 1_700_000_000_000,
  to_ms: 1_700_000_100_000,
  playback_speed: "max",
};

function runConfig(overrides: Record<string, unknown> = {}) {
  return {
    capital: "1000",
    markets: [
      { condition_id: "0xbbb", yes_token: "y2", no_token: "n2", end_ts: 1_900_000_100 },
      { condition_id: "0xaaa", yes_token: "y1", no_token: "n1", end_ts: 1_900_000_000 },
    ],
    from_ms: 1_700_000_000_000,
    to_ms: 1_700_000_100_000,
    ...overrides,
  };
}

function activeRun(overrides: Partial<ReplayRunSummary> = {}): ReplayRunSummary {
  return {
    id: "run-1",
    status: "running",
    created_at: "2024-01-01T00:00:00Z",
    config: runConfig(),
    ...overrides,
  };
}

class FakeClient {
  calls: { path: string; init?: RequestInit }[] = [];

  constructor(private readonly handler: (path: string, init?: RequestInit) => Promise<unknown>) {}

  request<T>(path: string, init?: RequestInit): Promise<T> {
    this.calls.push({ path, init });
    return this.handler(path, init) as Promise<T>;
  }

  callsTo(path: string) {
    return this.calls.filter(
      (call) => call.path === path || call.path.startsWith(`${path}?`),
    );
  }
}

function httpError(status: number, message: string) {
  return Object.assign(new Error(message), { status });
}

afterEach(() => {
  vi.useRealTimers();
});

describe("replayConfigMatchesRun", () => {
  it("matches when only market order and capital formatting differ", () => {
    expect(replayConfigMatchesRun(runConfig({ capital: "1000.00" }), body)).toBe(true);
  });

  it("rejects different capital, window or market set", () => {
    expect(replayConfigMatchesRun(runConfig({ capital: "500" }), body)).toBe(false);
    expect(replayConfigMatchesRun(runConfig({ from_ms: 1 }), body)).toBe(false);
    expect(
      replayConfigMatchesRun(
        runConfig({ markets: [{ condition_id: "0xaaa", yes_token: "y1", no_token: "n1" }] }),
        body,
      ),
    ).toBe(false);
    expect(replayConfigMatchesRun({}, body)).toBe(false);
  });
});

describe("findMatchingActiveRun", () => {
  it("ignores terminal runs and picks the active one", () => {
    const runs = [
      activeRun({ id: "done", status: "completed" }),
      activeRun({ id: "live", status: "ready" }),
    ];
    expect(findMatchingActiveRun(runs, body)?.id).toBe("live");
  });

  it("returns undefined when nothing matches", () => {
    expect(findMatchingActiveRun([activeRun({ id: "other", config: runConfig({ capital: "42" }) })], body)).toBeUndefined();
    expect(findMatchingActiveRun(undefined, body)).toBeUndefined();
  });
});

describe("submitReplayLaunch", () => {
  it("posts once and reports a newly created run", async () => {
    const client = new FakeClient(async () => ({
      id: "run-new",
      status: "ready",
      existing: false,
      queued: true,
      message: "Replay submitted successfully",
    }));
    const result = await submitReplayLaunch({ client, body });
    expect(result.id).toBe("run-new");
    expect(result.existing).toBe(false);
    expect(result.queued).toBe(true);
    expect(client.callsTo("/api/v1/historical-replay/launch")).toHaveLength(1);
    expect(client.calls).toHaveLength(1);
  });

  it("surfaces 4xx/5xx without reconciling or resubmitting", async () => {
    const client = new FakeClient(async () => {
      throw httpError(422, "no sealed archive segments match this replay window");
    });
    await expect(submitReplayLaunch({ client, body })).rejects.toThrow(
      /no sealed archive segments/,
    );
    expect(client.callsTo("/api/v1/historical-replay/launch")).toHaveLength(1);
    expect(client.callsTo("/api/v1/historical-replay")).toHaveLength(0);
  });

  it("reconciles a timeout against the Runs list instead of submitting again", async () => {
    vi.useFakeTimers();
    const client = new FakeClient(async (path, init) => {
      if (path === "/api/v1/historical-replay/launch") {
        return new Promise((resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            void resolve;
            reject(Object.assign(new Error("aborted"), { name: "AbortError" }));
          });
        });
      }
      return { runs: [activeRun({ id: "run-existing", status: "running" })] };
    });
    const pending = submitReplayLaunch({ client, body, timeoutMs: 1_000 });
    await vi.advanceTimersByTimeAsync(1_001);
    const result = await pending;
    expect(result.id).toBe("run-existing");
    expect(result.existing).toBe(true);
    expect(result.reconciled).toBe(true);
    expect(client.callsTo("/api/v1/historical-replay/launch")).toHaveLength(1);
    expect(client.callsTo("/api/v1/historical-replay")).toHaveLength(1);
  });

  it("reports an actionable error when a timeout leaves no matching run", async () => {
    const client = new FakeClient(async (path) => {
      if (path === "/api/v1/historical-replay/launch") {
        throw new Error("Failed to fetch");
      }
      return { runs: [activeRun({ id: "unrelated", config: runConfig({ capital: "7" }) })] };
    });
    await expect(submitReplayLaunch({ client, body })).rejects.toThrow(/timed out/i);
    expect(client.callsTo("/api/v1/historical-replay/launch")).toHaveLength(1);
  });

  it("rejects a launch reply without a run id", async () => {
    const client = new FakeClient(async () => ({ status: "ready" }));
    await expect(submitReplayLaunch({ client, body })).rejects.toThrow(/run id/);
  });
});
