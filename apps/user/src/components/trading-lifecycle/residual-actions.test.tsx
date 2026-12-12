import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ApiClient } from "@pom/api-client";
import { ResidualActions } from "./residual-actions";

afterEach(() => cleanup());

function mock(execute = vi.fn().mockResolvedValue({ status: "executed", duplicate: false, result: {} })) {
  const request = vi.fn(async (path: string, init?: RequestInit) => {
    const body = init?.body ? JSON.parse(init.body as string) : undefined;
    if (path.endsWith("/preview")) {
      return {
        preview: {
          action: "sell", leg: body.leg, requested_shares: body.shares, available_shares: "10", exceeds_position: false,
          estimate: { fillable: body.shares, vwap: "0.45", limit_price: "0.42", net: "4.4", fee: "0.05", slippage_usd: "0.01", reason: null },
          estimated_realized_pnl: "0.4",
        },
        blocked: null,
        book_errors: {},
        generated_at: 1_800_000_000,
        requires_confirmation: true,
      };
    }
    if (path.endsWith("/actions")) return execute(body);
    throw new Error(`unexpected ${path}`);
  });
  return { client: { request } as unknown as ApiClient, request, execute };
}

describe("ResidualActions", () => {
  it("sell: preview first, confirm executes once with the preview's idempotency key", async () => {
    const { client, request, execute } = mock();
    const done = vi.fn();
    render(<ResidualActions client={client} residualId="r1" status="open" held={{ yes: 10, no: 0 }} paired={0} liveOrders={0} onDone={done} />);
    fireEvent.click(screen.getByRole("button", { name: "Sell all YES" }));
    await waitFor(() => expect(screen.getByTestId("residual-action-preview")).toHaveTextContent("VWAP 0.45"));
    expect(execute).not.toHaveBeenCalled();
    const previewCall = request.mock.calls.find(([p]) => String(p).endsWith("/preview"))!;
    const previewKey = JSON.parse(previewCall[1]!.body as string).idempotency_key;
    fireEvent.click(screen.getByTestId("confirmation-modal-confirm"));
    await waitFor(() => expect(execute).toHaveBeenCalledTimes(1));
    expect(execute.mock.calls[0][0]).toMatchObject({ action: "sell", leg: "YES", shares: "10", confirm: true, idempotency_key: previewKey });
    await waitFor(() => expect(done).toHaveBeenCalled());
  });

  it("refuses a sell larger than the position before any request", async () => {
    const { client, request } = mock();
    render(<ResidualActions client={client} residualId="r1" status="open" held={{ yes: 10, no: 0 }} paired={0} liveOrders={0} onDone={() => undefined} />);
    fireEvent.change(screen.getByLabelText("Shares to sell"), { target: { value: "25" } });
    fireEvent.click(screen.getByRole("button", { name: "Preview sell" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Only 10 YES shares are held");
    expect(request).not.toHaveBeenCalled();
  });

  it("cancel in the confirmation does not execute", async () => {
    const { client, execute } = mock();
    render(<ResidualActions client={client} residualId="r1" status="open" held={{ yes: 10, no: 0 }} paired={0} liveOrders={0} onDone={() => undefined} />);
    fireEvent.click(screen.getByRole("button", { name: "Sell all YES" }));
    await screen.findByTestId("residual-action-preview");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(execute).not.toHaveBeenCalled();
  });

  it("a duplicate response is reported, not repeated", async () => {
    const { client } = mock(vi.fn().mockResolvedValue({ status: "executed", duplicate: true, result: {} }));
    render(<ResidualActions client={client} residualId="r1" status="open" held={{ yes: 10, no: 0 }} paired={0} liveOrders={0} onDone={() => undefined} />);
    fireEvent.click(screen.getByRole("button", { name: "Sell all YES" }));
    await screen.findByTestId("residual-action-preview");
    fireEvent.click(screen.getByTestId("confirmation-modal-confirm"));
    expect(await screen.findByRole("status")).toHaveTextContent("already executed with this key");
  });

  it("resolved residuals are history: trading buttons disabled", () => {
    const { client } = mock();
    render(<ResidualActions client={client} residualId="r1" status="resolved" held={{ yes: 0, no: 0 }} paired={0} liveOrders={0} onDone={() => undefined} />);
    expect(screen.getByRole("button", { name: "Close residual…" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Preview sell" })).toBeDisabled();
  });
});
