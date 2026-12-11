import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ApiClient } from "@pom/api-client";
import { LiquidationPanel } from "./liquidation-panel";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function preview(validForMs: number) {
  const now = Date.now();
  return {
    preview_id: "prev-1",
    generated_at: new Date(now).toISOString(),
    valid_until: new Date(now + validForMs).toISOString(),
    gdsm: {
      generated_at: Math.floor(now / 1000),
      valid_for_secs: 120,
      positions: [],
      totals: {
        capital_deployed_usd: "0", position_cost_usd: "10", mark_to_market_usd: "9", mark_complete: true,
        unrealized_pnl_usd: "-1", realized_pnl_to_date_usd: "0", estimated_liquidation_proceeds_usd: "8.5",
        estimated_fees_usd: "0.1", estimated_slippage_usd: "0.2", estimated_liquidation_pnl_usd: "-1.5",
        current_equity_usd: "100", estimated_final_equity_usd: "98.5", retained_position_cost_usd: "0",
        positions: 1, not_liquidatable: 0, partially_liquidatable: 0, archived_positions: 0,
      },
      data: { books_requested: 2, books_loaded: 2, book_errors: 0, oldest_book_fetched_at: null, newest_book_fetched_at: null, reliable: true, unreliable_positions: 0 },
      disclaimer: "Estimates only.",
    },
  };
}

function client(validForMs: number, start = vi.fn().mockResolvedValue({ operation_id: "op-1" })) {
  return {
    request: vi.fn(async (path: string, init?: RequestInit) => {
      if (path.endsWith("/hard-close/preview")) return preview(validForMs);
      if (path.endsWith("/hard-close") && init?.method === "POST") return start(JSON.parse(init.body as string));
      if (path.includes("/hard-close/op-1")) return { id: "op-1", status: "in_progress", items: [], gdsm: null, created_at: "", completed_at: null, error: null, report: null };
      throw new Error(`unexpected ${path}`);
    }),
  } as unknown as ApiClient;
}

describe("LiquidationPanel HARD CLOSE confirmation", () => {
  it("cannot open the confirmation before a preview exists", () => {
    render(<LiquidationPanel accountId="a1" client={client(60_000)} />);
    expect(screen.getByRole("button", { name: "HARD CLOSE…" })).toBeDisabled();
  });

  it("shows the latest preview and needs the exact phrase; starts once with the preview id", async () => {
    const start = vi.fn().mockResolvedValue({ operation_id: "op-1" });
    render(<LiquidationPanel accountId="a1" client={client(60_000, start)} />);
    fireEvent.click(screen.getByRole("button", { name: "Calculate preview" }));
    await waitFor(() => expect(screen.getByTestId("preview-freshness")).toHaveTextContent(/valid for/));
    fireEvent.click(screen.getByRole("button", { name: "HARD CLOSE…" }));
    expect(screen.getByTestId("hard-close-confirm-preview")).toHaveTextContent("est. proceeds $8.50");
    const confirm = screen.getByTestId("confirmation-modal-confirm");
    expect(confirm).toBeDisabled();
    fireEvent.change(screen.getByLabelText("Hard close confirmation phrase"), { target: { value: "close all" } });
    expect(confirm).toBeDisabled();
    fireEvent.change(screen.getByLabelText("Hard close confirmation phrase"), { target: { value: "CLOSE ALL" } });
    expect(confirm).toBeEnabled();
    fireEvent.click(confirm);
    await waitFor(() => expect(start).toHaveBeenCalledTimes(1));
    expect(start.mock.calls[0][0]).toMatchObject({ confirmation: "CLOSE ALL", preview_id: "prev-1" });
    await waitFor(() => expect(screen.getByTestId("hard-close-operation")).toHaveTextContent("in_progress"));
  });

  it("a stale preview disables confirmation and offers recalculation", async () => {
    const start = vi.fn();
    render(<LiquidationPanel accountId="a1" client={client(-1000, start)} />);
    fireEvent.click(screen.getByRole("button", { name: "Calculate preview" }));
    await waitFor(() => expect(screen.getByTestId("preview-freshness")).toHaveTextContent(/stale/));
    fireEvent.click(screen.getByRole("button", { name: "HARD CLOSE…" }));
    fireEvent.change(screen.getByLabelText("Hard close confirmation phrase"), { target: { value: "CLOSE ALL" } });
    expect(screen.getByTestId("confirmation-modal-confirm")).toBeDisabled();
    expect(screen.getByText(/The preview is stale/)).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: "Recalculate preview" }).length).toBeGreaterThan(0);
    expect(start).not.toHaveBeenCalled();
  });

  it("is disabled with the reason when the account cannot hard close", () => {
    render(<LiquidationPanel accountId="a1" client={client(60_000)} disabled="EMERGENCY STOP is active" />);
    expect(screen.getByText("EMERGENCY STOP is active")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "HARD CLOSE…" })).toBeDisabled();
  });
});
