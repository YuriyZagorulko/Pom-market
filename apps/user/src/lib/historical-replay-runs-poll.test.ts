import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  REPLAY_RUN_LIST_POLL_MS,
  ReplayRunsListPoller,
  replayRunListNeedsPolling,
  replayRunStatusNeedsPolling,
} from "./historical-replay-runs-poll";

describe("replayRunStatusNeedsPolling", () => {
  it("treats ready, running, and paused as active", () => {
    expect(replayRunStatusNeedsPolling("ready")).toBe(true);
    expect(replayRunStatusNeedsPolling("running")).toBe(true);
    expect(replayRunStatusNeedsPolling("paused")).toBe(true);
  });

  it("treats terminal and draft states as inactive", () => {
    expect(replayRunStatusNeedsPolling("completed")).toBe(false);
    expect(replayRunStatusNeedsPolling("failed")).toBe(false);
    expect(replayRunStatusNeedsPolling("stopped")).toBe(false);
    expect(replayRunStatusNeedsPolling("draft")).toBe(false);
  });
});

async function settleAsyncPoll() {
  await Promise.resolve();
  await Promise.resolve();
}

describe("ReplayRunsListPoller", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  function makePoller(fetchRuns: () => Promise<{ status: string }[]>, opts?: { hidden?: boolean }) {
    let hidden = opts?.hidden ?? false;
    const fetchMock = vi.fn(fetchRuns);
    let visibilityHandler: (() => void) | undefined;

    const poller = new ReplayRunsListPoller({
      intervalMs: REPLAY_RUN_LIST_POLL_MS,
      fetchRuns: fetchMock,
      isDocumentHidden: () => hidden,
      addVisibilityListener: (handler) => {
        visibilityHandler = handler;
      },
      removeVisibilityListener: () => {
        visibilityHandler = undefined;
      },
    });

    return {
      poller,
      fetchMock,
      setHidden: (value: boolean) => {
        hidden = value;
        visibilityHandler?.();
      },
    };
  }

  it("performs one initial GET when there are no active jobs", async () => {
    const { poller, fetchMock } = makePoller(async () => [{ status: "completed" }]);
    poller.start();
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(20_000);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    poller.stop();
  });

  it("polls on interval while a job is running", async () => {
    const { poller, fetchMock } = makePoller(async () => [{ status: "running" }]);
    poller.start();
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(REPLAY_RUN_LIST_POLL_MS);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    poller.stop();
  });

  it("stops polling after jobs reach terminal states", async () => {
    let phase = 0;
    const { poller, fetchMock } = makePoller(async () => {
      phase += 1;
      return phase === 1 ? [{ status: "running" }] : [{ status: "completed" }];
    });
    poller.start();
    await settleAsyncPoll();

    await vi.advanceTimersByTimeAsync(REPLAY_RUN_LIST_POLL_MS);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(2);

    await vi.advanceTimersByTimeAsync(20_000);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    poller.stop();
  });

  it("does not poll while the document is hidden", async () => {
    const { poller, fetchMock, setHidden } = makePoller(async () => [{ status: "running" }], {
      hidden: true,
    });
    poller.start();
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(0);

    setHidden(false);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    setHidden(true);
    await vi.advanceTimersByTimeAsync(20_000);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    poller.stop();
  });

  it("cleans up on stop (no further fetches)", async () => {
    const { poller, fetchMock } = makePoller(async () => [{ status: "running" }]);
    poller.start();
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    poller.stop();
    await vi.advanceTimersByTimeAsync(20_000);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("skips overlapping ticks while a fetch is in flight", async () => {
    let resolveFetch: (value: { status: string }[]) => void;
    const pending = new Promise<{ status: string }[]>((resolve) => {
      resolveFetch = resolve;
    });
    const { poller, fetchMock } = makePoller(() => pending);
    poller.start();
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(REPLAY_RUN_LIST_POLL_MS);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    resolveFetch!([{ status: "running" }]);
    await settleAsyncPoll();
    await vi.advanceTimersByTimeAsync(REPLAY_RUN_LIST_POLL_MS);
    await settleAsyncPoll();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    poller.stop();
  });
});

describe("replayRunListNeedsPolling", () => {
  it("is false for an empty list", () => {
    expect(replayRunListNeedsPolling([])).toBe(false);
  });

  it("is true when any row needs polling", () => {
    expect(replayRunListNeedsPolling([{ status: "completed" }, { status: "ready" }])).toBe(true);
  });
});