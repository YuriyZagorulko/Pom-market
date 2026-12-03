import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  HistoricalDataApp,
  type HistoricalClient,
} from "@pom/historical-data-ui/historical-data-app";

afterEach(() => {
  cleanup();
});

class HttpError extends Error {
  constructor(
    public status: number,
    message: string,
  ) {
    super(message);
    this.name = "HttpError";
  }
}

const statusOk = {
  capture_enabled: true,
  capture_permission_enabled: true,
  connection_status: "connected",
  supervisor_desired: "running",
  admin_recording_status: "recording_active",
  recording_phase: "recording_active",
  recording_active: true,
  parquet_bytes: 2048,
};

const marketOk = {
  condition_id: "0xabc",
  yes_token_id: "1",
  question: "Will Iran close the Strait?",
  recording_status: "recording",
  connection_status: "connected",
  events: 10,
  bytes: 100,
  segments: 1,
  gaps: 0,
  l2_ready: true,
  backtest_ready: true,
  data_quality: "ok",
  record_enabled: true,
};

const marketsOk = { items: [marketOk], total: 1, total_markets: 1 };

function mockClient(handlers: {
  status: () => Promise<unknown>;
  markets: () => Promise<unknown>;
}): HistoricalClient & { request: ReturnType<typeof vi.fn> } {
  const request = vi.fn(async (path: string) => {
    if (path === "/api/v1/historical-data/status") return handlers.status();
    if (path.startsWith("/api/v1/historical-data/markets?")) return handlers.markets();
    throw new Error(`unexpected ${path}`);
  });
  return { request };
}

function statusCalls(client: { request: ReturnType<typeof vi.fn> }) {
  return client.request.mock.calls.filter(([path]) => path === "/api/v1/historical-data/status");
}

function marketsCalls(client: { request: ReturnType<typeof vi.fn> }) {
  return client.request.mock.calls.filter(([path]) => String(path).startsWith("/api/v1/historical-data/markets?"));
}

describe("HistoricalDataApp independent status and markets loading", () => {
  it("renders status and markets when both endpoints return 200", async () => {
    const client = mockClient({
      status: async () => statusOk,
      markets: async () => marketsOk,
    });
    render(<HistoricalDataApp mode="admin" client={client} />);

    expect(await screen.findByText("Will Iran close the Strait?")).toBeInTheDocument();
    expect(screen.getByText("Recording status")).toBeInTheDocument();
    expect(screen.getByText(/running/)).toBeInTheDocument();
    expect(screen.queryByText(/CLOB_CAPTURE_DATA_DIR/)).not.toBeInTheDocument();
    expect(statusCalls(client)).toHaveLength(1);
    expect(marketsCalls(client)).toHaveLength(1);
  });

  it("keeps recording status when markets returns 4xx for CLOB_CAPTURE_DATA_DIR", async () => {
    const client = mockClient({
      status: async () => statusOk,
      markets: async () => {
        throw new HttpError(400, "CLOB_CAPTURE_DATA_DIR is required");
      },
    });
    render(<HistoricalDataApp mode="admin" client={client} />);

    expect(await screen.findByText(/Desired \(supervisor\):/)).toBeInTheDocument();
    expect(screen.getByText(/running/)).toBeInTheDocument();
    expect(await screen.findByText(/CLOB_CAPTURE_DATA_DIR is not configured/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry markets" })).toBeInTheDocument();
    expect(screen.queryByText("Will Iran close the Strait?")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Refresh" })).toBeEnabled();
  });

  it("keeps recording status when markets returns 500", async () => {
    const client = mockClient({
      status: async () => statusOk,
      markets: async () => {
        throw new HttpError(500, "internal server error");
      },
    });
    render(<HistoricalDataApp mode="admin" client={client} />);

    expect(await screen.findByText(/Desired \(supervisor\):/)).toBeInTheDocument();
    expect(await screen.findByText("internal server error")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry markets" })).toBeInTheDocument();
    expect(screen.queryByText("Will Iran close the Strait?")).not.toBeInTheDocument();
  });

  it("shows markets when status fails and markets succeeds", async () => {
    const client = mockClient({
      status: async () => {
        throw new HttpError(500, "status unavailable");
      },
      markets: async () => marketsOk,
    });
    render(<HistoricalDataApp mode="admin" client={client} />);

    expect(await screen.findByText("Will Iran close the Strait?")).toBeInTheDocument();
    expect(await screen.findByText("status unavailable")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry status" })).toBeInTheDocument();
    expect(screen.queryByText(/Desired \(supervisor\):/)).not.toBeInTheDocument();
  });

  it("shows independent errors when both endpoints fail", async () => {
    const client = mockClient({
      status: async () => {
        throw new HttpError(503, "status down");
      },
      markets: async () => {
        throw new HttpError(500, "markets down");
      },
    });
    render(<HistoricalDataApp mode="admin" client={client} />);

    expect(await screen.findByText("status down")).toBeInTheDocument();
    expect(await screen.findByText("markets down")).toBeInTheDocument();
    expect(screen.getByText("Historical Market Data")).toBeInTheDocument();
    expect(screen.getByText("Import from Polymarket")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry status" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry markets" })).toBeInTheDocument();
  });

  it("retries markets after failure without discarding status", async () => {
    let marketsShouldFail = true;
    const client = mockClient({
      status: async () => statusOk,
      markets: async () => {
        if (marketsShouldFail) {
          throw new HttpError(400, "CLOB_CAPTURE_DATA_DIR is required");
        }
        return marketsOk;
      },
    });
    render(<HistoricalDataApp mode="admin" client={client} />);

    expect(await screen.findByText(/Desired \(supervisor\):/)).toBeInTheDocument();
    expect(await screen.findByRole("button", { name: "Retry markets" })).toBeInTheDocument();
    expect(statusCalls(client)).toHaveLength(1);

    marketsShouldFail = false;
    fireEvent.click(screen.getByRole("button", { name: "Retry markets" }));

    expect(await screen.findByText("Will Iran close the Strait?")).toBeInTheDocument();
    expect(screen.getByText(/Desired \(supervisor\):/)).toBeInTheDocument();
    expect(screen.getByText(/running/)).toBeInTheDocument();
    expect(screen.queryByText(/CLOB_CAPTURE_DATA_DIR is not configured/)).not.toBeInTheDocument();
    expect(statusCalls(client)).toHaveLength(1);
    expect(marketsCalls(client)).toHaveLength(2);
  });

  it("requests watchlist scope by default and can switch to archive", async () => {
    const client = mockClient({
      status: async () => statusOk,
      markets: async () => ({ ...marketsOk, total_active: 30, total_archive: 82, total_all: 112, scope: "watchlist" }),
    });
    render(<HistoricalDataApp mode="admin" client={client} />);
    expect(await screen.findByText("Will Iran close the Strait?")).toBeInTheDocument();
    const firstCall = marketsCalls(client)[0]?.[0] as string;
    expect(firstCall).toContain("scope=watchlist");

    fireEvent.change(screen.getByLabelText("Catalog scope"), { target: { value: "archive" } });
    await waitFor(() => expect(marketsCalls(client).length).toBeGreaterThanOrEqual(2));
    const archiveCall = marketsCalls(client).find(([path]) => String(path).includes("scope=archive"));
    expect(archiveCall).toBeDefined();
  });

  it("does not apply a stale markets response after a newer request", async () => {
    let resolveFirst: (value: unknown) => void = () => undefined;
    const first = new Promise((resolve) => {
      resolveFirst = resolve;
    });
    let marketsCallsCount = 0;
    const client = mockClient({
      status: async () => statusOk,
      markets: async () => {
        marketsCallsCount += 1;
        if (marketsCallsCount === 1) return first;
        return {
          items: [{ ...marketOk, question: "Latest catalog row" }],
          total: 1,
          total_markets: 1,
        };
      },
    });
    render(<HistoricalDataApp mode="admin" client={client} />);
    expect(await screen.findByText(/Desired \(supervisor\):/)).toBeInTheDocument();

    fireEvent.change(screen.getByPlaceholderText("Search name, slug, condition, event"), {
      target: { value: "latest" },
    });

    await waitFor(() => expect(marketsCalls(client).length).toBeGreaterThanOrEqual(2));
    resolveFirst(marketsOk);

    expect(await screen.findByText("Latest catalog row")).toBeInTheDocument();
    expect(screen.queryByText("Will Iran close the Strait?")).not.toBeInTheDocument();
  });
});
