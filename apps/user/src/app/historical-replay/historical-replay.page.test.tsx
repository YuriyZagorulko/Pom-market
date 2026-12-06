import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const hoisted = vi.hoisted(() => ({
  client: { request: vi.fn() },
}));

vi.mock("@/lib/session", () => ({
  useSession: () => ({ client: hoisted.client, user: { id: "user-1" }, ready: true }),
}));

import HistoricalReplayPage from "./page";

const DATASETS = {
  indexed: true,
  markets: [
    {
      condition_id: "cond-1",
      events: 10,
      segments: 2,
      gaps: 0,
      min_ts_ms: 1_700_000_000_000,
      max_ts_ms: 1_700_000_100_000,
      l2_ready: true,
      manifest_ok: true,
      tokens: {
        "yes-tok": { token_id: "yes-tok", books: 5 },
        "no-tok": { token_id: "no-tok", books: 5 },
      },
    },
  ],
};

const META = {
  items: [
    {
      condition_id: "cond-1",
      question: "Will the strait stay open?",
      end_ts_sec: 1_900_000_000,
      catalog_scope: "watchlist",
      on_active_watchlist: true,
      has_capture_dataset: true,
    },
  ],
};

function launchReply(overrides: Record<string, unknown> = {}) {
  return {
    id: "run-aaaaaaaa-1111",
    status: "ready",
    existing: false,
    queued: true,
    message: "Replay submitted successfully",
    ...overrides,
  };
}

function existingRun(status = "running") {
  return {
    id: "run-existing-2222",
    status,
    progress: {},
    config: {
      capital: "1000",
      markets: [
        { condition_id: "cond-1", yes_token: "yes-tok", no_token: "no-tok", end_ts: 1_900_000_000 },
      ],
      from_ms: 1_700_000_000_000,
      to_ms: 1_700_000_100_000,
    },
    created_at: "2024-01-01T00:00:00Z",
  };
}

type Handler = (path: string, init?: RequestInit) => Promise<unknown>;

function wire(handler: Handler) {
  hoisted.client.request.mockImplementation((path: string, init?: RequestInit) => {
    if (path.startsWith("/api/v1/historical-replay/datasets")) return Promise.resolve(DATASETS);
    if (path.startsWith("/api/v1/historical-data/markets")) return Promise.resolve(META);
    if (path === "/api/v1/historical-replay/launch") return handler(path, init);
    if (path === "/api/v1/historical-replay/bulk-delete") return handler(path, init);
    if (path.startsWith("/api/v1/historical-replay?")) return handler(path, init);
    if (path === "/api/v1/historical-replay") return handler(path, init);
    if (path.startsWith("/api/v1/historical-replay/")
      && !path.endsWith("/status")
      && !path.includes("/journal")
      && !path.includes("/decisions")) {
      return handler(path, init);
    }
    if (path.endsWith("/status")) {
      return Promise.resolve({
        stalled: false,
        worker_active: true,
        locked_at: new Date().toISOString(),
      });
    }
    return Promise.resolve({});
  });
}

function launchCalls() {
  return hoisted.client.request.mock.calls.filter(
    ([path]) => path === "/api/v1/historical-replay/launch",
  );
}

async function renderReady() {
  render(<HistoricalReplayPage />);
  const button = await screen.findByRole("button", { name: /validate & run replay/i });
  await waitFor(() => expect(button).toBeEnabled());
  return button;
}

afterEach(() => {
  cleanup();
  hoisted.client.request.mockReset();
});


describe("Historical Replay submission", () => {
  it("sends exactly one launch request for a rapid double click", async () => {
    let resolveLaunch: (value: unknown) => void = () => undefined;
    wire((path) => {
      if (path === "/api/v1/historical-replay/launch") {
        return new Promise((resolve) => {
          resolveLaunch = resolve;
        });
      }
      return Promise.resolve({ runs: [existingRun("ready")] });
    });
    const button = await renderReady();

    fireEvent.click(button);
    fireEvent.click(button);
    fireEvent.click(button);

    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: /submitting historical replay/i }),
      ).toBeDisabled(),
    );
    expect(launchCalls()).toHaveLength(1);

    resolveLaunch(launchReply());
    await screen.findByText(/replay submitted successfully/i);
    await waitFor(() => expect(launchCalls()).toHaveLength(1));
  });

  it("refreshes Runs and reports the new run id after launch", async () => {
    wire((path) => {
      if (path === "/api/v1/historical-replay/launch") return Promise.resolve(launchReply());
      return Promise.resolve({ runs: [existingRun("ready")] });
    });
    const button = await renderReady();
    fireEvent.click(button);

    await screen.findByText(/run-aaaaaaaa/i);
    expect(screen.getAllByText("queued").length).toBeGreaterThan(0);
  });

  it("tells the user when the run already existed", async () => {
    wire((path) => {
      if (path === "/api/v1/historical-replay/launch") {
        return Promise.resolve(
          launchReply({
            id: "run-existing-2222",
            status: "running",
            existing: true,
            message: "Replay already exists and is running",
          }),
        );
      }
      return Promise.resolve({ runs: [existingRun("running")] });
    });
    const button = await renderReady();
    fireEvent.click(button);
    await screen.findByText(/replay already exists and is running/i);
  });

  it("shows the server error and allows a retry", async () => {
    let attempts = 0;
    wire((path) => {
      if (path === "/api/v1/historical-replay/launch") {
        attempts += 1;
        if (attempts === 1) {
          return Promise.reject(
            Object.assign(new Error("no sealed archive segments match this replay window"), {
              status: 422,
            }),
          );
        }
        return Promise.resolve(launchReply());
      }
      return Promise.resolve({ runs: [] });
    });
    const button = await renderReady();
    fireEvent.click(button);

    await screen.findByText(/no sealed archive segments/i);
    const retry = await screen.findByRole("button", { name: /validate & run replay/i });
    await waitFor(() => expect(retry).toBeEnabled());
    fireEvent.click(retry);
    await screen.findByText(/replay submitted successfully/i);
    expect(launchCalls()).toHaveLength(2);
  });

  it("shows an already-active run discovered during page initialization", async () => {
    wire((path) => {
      if (path === "/api/v1/historical-replay/launch") return Promise.resolve(launchReply());
      return Promise.resolve({ runs: [existingRun("running")] });
    });
    render(<HistoricalReplayPage />);
    await waitFor(() => expect(screen.getAllByText("running").length).toBeGreaterThan(0));
    expect(launchCalls()).toHaveLength(0);
  });
});

function runRow(id: string, status: string) {
  return {
    id,
    status,
    progress: {},
    config: { markets: [] },
    created_at: "2024-01-01T00:00:00Z",
  };
}

function listPage(rows: unknown[], page = 1, totalItems = rows.length, pageSize = 25) {
  return {
    runs: rows,
    pagination: {
      page,
      page_size: pageSize,
      total_items: totalItems,
      total_pages: totalItems > 0 ? Math.ceil(totalItems / pageSize) : 0,
    },
  };
}

function listCalls() {
  return hoisted.client.request.mock.calls.filter(([path]) =>
    String(path).startsWith("/api/v1/historical-replay?"),
  );
}

describe("Historical Replay run management", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("paginates on the server and navigates forward", async () => {
    wire((path) => {
      const requested = new URL(path, "http://local").searchParams.get("page");
      return Promise.resolve(
        listPage([runRow(`run-p${requested}`, "completed")], Number(requested), 60),
      );
    });
    render(<HistoricalReplayPage />);
    await screen.findByText(/Showing 1–25 of 60 Replay runs/);
    expect(listCalls()[0][0]).toContain("page=1");

    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    await waitFor(() => expect(listCalls().some(([path]) => String(path).includes("page=2"))).toBe(true));
    await screen.findByText(/Showing 26–50 of 60 Replay runs/);
  });

  it("selects only deletable rows and posts a bulk delete", async () => {
    vi.spyOn(window, "confirm").mockReturnValue(true);
    wire((path, init) => {
      if (path === "/api/v1/historical-replay/bulk-delete") {
        const body = JSON.parse(String(init?.body ?? "{}"));
        return Promise.resolve({ requested: body.ids.length, deleted: body.ids, rejected: [] });
      }
      return Promise.resolve(
        listPage([runRow("run-done", "completed"), runRow("run-live", "running")], 1, 2),
      );
    });
    render(<HistoricalReplayPage />);
    await screen.findByText(/Showing 1–2 of 2 Replay runs/);

    fireEvent.click(screen.getByLabelText("Select all deletable replays on this page"));
    const bulk = await screen.findByRole("button", { name: /Delete selected \(1\)/ });
    fireEvent.click(bulk);

    await waitFor(() =>
      expect(
        hoisted.client.request.mock.calls.some(
          ([path, init]) =>
            path === "/api/v1/historical-replay/bulk-delete" &&
            String(init?.body ?? "").includes("run-done") &&
            !String(init?.body ?? "").includes("run-live"),
        ),
      ).toBe(true),
    );
    await screen.findByText(/Replay deleted\./);
  });

  it("asks before deleting one replay and respects cancel", async () => {
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    wire(() => Promise.resolve(listPage([runRow("run-done", "completed")], 1, 1)));
    render(<HistoricalReplayPage />);
    await screen.findByText(/Showing 1–1 of 1 Replay runs/);

    const deleteButtons = screen.getAllByRole("button", { name: "Delete" });
    fireEvent.click(deleteButtons[0]);
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(
      hoisted.client.request.mock.calls.some(([, init]) => init?.method === "DELETE"),
    ).toBe(false);

    confirm.mockReturnValue(true);
    fireEvent.click(screen.getAllByRole("button", { name: "Delete" })[0]);
    await waitFor(() =>
      expect(
        hoisted.client.request.mock.calls.some(
          ([path, init]) => path === "/api/v1/historical-replay/run-done" && init?.method === "DELETE",
        ),
      ).toBe(true),
    );
  });

  it("blocks selection and deletion for active replays", async () => {
    wire(() => Promise.resolve(listPage([runRow("run-live", "running")], 1, 1)));
    render(<HistoricalReplayPage />);
    await screen.findByText(/Showing 1–1 of 1 Replay runs/);

    const checkbox = screen.getByLabelText("Select replay run-live") as HTMLInputElement;
    expect(checkbox.disabled).toBe(true);
    expect(screen.getByRole("button", { name: "Delete" })).toBeDisabled();
    expect(screen.getByText(/cannot be deleted — stop them first/i)).toBeInTheDocument();
  });

  it("shows an empty state when there are no runs", async () => {
    wire(() => Promise.resolve(listPage([], 1, 0)));
    render(<HistoricalReplayPage />);
    await screen.findByText(/No Replay runs yet/);
  });
});
