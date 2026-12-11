"use client";

import { useState } from "react";
import type { ApiClient } from "@pom/api-client";
import { ConfirmationModal } from "@/components/confirmation-modal";
import {
  type ActionDraft,
  OPERATOR_SETTABLE_STATUSES,
  actionBody,
  isTradingAction,
  newIdempotencyKey,
  num,
  usd,
  validateDraft,
} from "@/lib/trading-lifecycle";

type Preview = {
  preview: Record<string, unknown>;
  blocked: string | null;
  book_errors: Record<string, string>;
  generated_at: number;
  requires_confirmation: boolean;
};

type Pending = { draft: ActionDraft; key: string; preview: Preview | null };

const LABEL: Record<ActionDraft["action"], string> = {
  cancel_orders: "Cancel orders",
  merge: "Merge pairs",
  sell: "Sell",
  close: "Close residual (merge/sell all)",
  acknowledge: "Acknowledge",
  note: "Add note",
  set_status: "Change status",
};

/**
 * Every action: validate -> preview (trading actions) -> confirm -> execute once.
 * The idempotency key is fixed when the preview is taken, so a double submit or a retry
 * after a network error cannot execute twice.
 */
export function ResidualActions({
  client,
  residualId,
  status,
  held,
  paired,
  liveOrders,
  onDone,
}: {
  client: ApiClient;
  residualId: string;
  status: string;
  held: { yes: number; no: number };
  paired: number;
  liveOrders: number;
  onDone: () => void;
}) {
  const [sellLeg, setSellLeg] = useState<"YES" | "NO">(held.yes >= held.no ? "YES" : "NO");
  const [shares, setShares] = useState("");
  const [minPrice, setMinPrice] = useState("");
  const [note, setNote] = useState("");
  const [nextStatus, setNextStatus] = useState("monitoring");
  const [pending, setPending] = useState<Pending | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState("");
  const resolved = status === "resolved";

  async function begin(draft: ActionDraft) {
    setError("");
    setResult("");
    const invalid = validateDraft(draft, held);
    if (invalid) {
      setError(invalid);
      return;
    }
    const key = newIdempotencyKey(`res-${draft.action}`);
    if (!isTradingAction(draft.action)) {
      setPending({ draft, key, preview: null });
      return;
    }
    setBusy(true);
    try {
      const preview = await client.request<Preview>(`/api/v1/residuals/${residualId}/preview`, {
        method: "POST",
        body: JSON.stringify(actionBody(draft, key, false)),
      });
      setPending({ draft, key, preview });
    } catch (e) {
      setError(e instanceof Error ? e.message : "preview failed");
    } finally {
      setBusy(false);
    }
  }

  async function execute() {
    if (!pending) return;
    setBusy(true);
    setError("");
    try {
      const res = await client.request<{ status: string; duplicate: boolean; result: unknown }>(
        `/api/v1/residuals/${residualId}/actions`,
        { method: "POST", body: JSON.stringify(actionBody(pending.draft, pending.key, true)) },
      );
      setResult(
        `${LABEL[pending.draft.action]}: ${res.status}${res.duplicate ? " (already executed with this key; nothing repeated)" : ""}`,
      );
      setPending(null);
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : "action failed");
    } finally {
      setBusy(false);
    }
  }

  const p = pending?.preview?.preview as Record<string, unknown> | undefined;
  const est = (p?.estimate ?? (p?.scenario as Record<string, unknown> | undefined)) as Record<string, unknown> | undefined;

  return (
    <section className="panel" aria-label="Residual actions" style={{ display: "grid", gap: 10 }}>
      <h3 style={{ margin: 0 }}>Actions</h3>
      {resolved && <p className="muted" style={{ margin: 0 }}>Resolved: this residual is history. Nothing to trade.</p>}
      {error && <p className="error" role="alert" style={{ margin: 0 }}>{error}</p>}
      {result && <p className="ok" role="status" style={{ margin: 0 }}>{result}</p>}
      <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
        <button type="button" disabled={busy || resolved || liveOrders === 0} onClick={() => void begin({ action: "cancel_orders" })}>
          Cancel orders ({liveOrders})
        </button>
        <button type="button" disabled={busy || resolved || paired <= 0} onClick={() => void begin({ action: "merge" })}>
          Merge {num(paired)} pairs
        </button>
        <button type="button" disabled={busy || resolved || held.yes <= 0} onClick={() => void begin({ action: "sell", leg: "YES", shares: String(held.yes) })}>
          Sell all YES
        </button>
        <button type="button" disabled={busy || resolved || held.no <= 0} onClick={() => void begin({ action: "sell", leg: "NO", shares: String(held.no) })}>
          Sell all NO
        </button>
        <button type="button" className="danger" disabled={busy || resolved || (held.yes <= 0 && held.no <= 0)} onClick={() => void begin({ action: "close" })}>
          Close residual…
        </button>
        <button type="button" className="ghost" disabled={busy || resolved || status === "acknowledged"} onClick={() => void begin({ action: "acknowledge" })}>
          Acknowledge
        </button>
      </div>
      <form
        className="filters"
        onSubmit={(e) => {
          e.preventDefault();
          void begin({ action: "sell", leg: sellLeg, shares, min_price: minPrice });
        }}
      >
        <label>
          Sell
          <select value={sellLeg} onChange={(e) => setSellLeg(e.target.value as "YES" | "NO")} aria-label="Sell outcome">
            <option value="YES">YES ({num(held.yes)})</option>
            <option value="NO">NO ({num(held.no)})</option>
          </select>
        </label>
        <label>
          Shares
          <input value={shares} onChange={(e) => setShares(e.target.value)} inputMode="decimal" aria-label="Shares to sell" />
        </label>
        <label>
          Min price
          <input value={minPrice} onChange={(e) => setMinPrice(e.target.value)} inputMode="decimal" placeholder="optional" aria-label="Minimum price" />
        </label>
        <button type="submit" disabled={busy || resolved}>Preview sell</button>
      </form>
      <form
        className="filters"
        onSubmit={(e) => {
          e.preventDefault();
          void begin({ action: "note", note });
        }}
      >
        <label style={{ flex: 1 }}>
          Note
          <input value={note} onChange={(e) => setNote(e.target.value)} maxLength={4000} aria-label="Note" />
        </label>
        <button type="submit" disabled={busy}>Add note</button>
        <label>
          Status
          <select value={nextStatus} onChange={(e) => setNextStatus(e.target.value)} aria-label="New status">
            {OPERATOR_SETTABLE_STATUSES.map((s) => <option key={s} value={s}>{s.replace(/_/g, " ")}</option>)}
          </select>
        </label>
        <button type="button" disabled={busy || resolved} onClick={() => void begin({ action: "set_status", status: nextStatus })}>
          Change status
        </button>
      </form>
      <p className="muted" style={{ margin: 0, fontSize: 12 }}>
        RESOLVED is set automatically only when the position is verified flat with no live orders.
      </p>

      <ConfirmationModal
        open={pending !== null}
        title={pending ? `Confirm: ${LABEL[pending.draft.action]}` : ""}
        destructive={pending ? isTradingAction(pending.draft.action) : false}
        busy={busy}
        error={error}
        confirmLabel={pending && isTradingAction(pending.draft.action) ? "Execute (PAPER)" : "Save"}
        confirmDisabled={Boolean(pending?.preview?.blocked)}
        onCancel={() => setPending(null)}
        onConfirm={() => void execute()}
        description={
          pending ? (
            <div style={{ display: "grid", gap: 6 }} data-testid="residual-action-preview">
              {pending.preview?.blocked && <p className="error" style={{ margin: 0 }}>{pending.preview.blocked}</p>}
              {pending.draft.action === "sell" && p && (
                <p style={{ margin: 0 }}>
                  Sell {num(p.requested_shares as string)} {String(p.leg)} (held {num(p.available_shares as string)})
                  {p.exceeds_position ? <strong className="error"> exceeds the position</strong> : null}
                  {est && (
                    <>
                      <br />Fillable {num(est.fillable as string)} · VWAP {num(est.vwap as string, 4)} · limit {num(est.limit_price as string, 4)} · net{" "}
                      {usd(est.net as string)} · fee {usd(est.fee as string)} · slippage {usd(est.slippage_usd as string)}
                      <br />Est. realized P&L {usd(p.estimated_realized_pnl as string | null)}
                      {est.reason ? <><br /><span className="warn">{String(est.reason)}</span></> : null}
                    </>
                  )}
                </p>
              )}
              {pending.draft.action === "merge" && p && (
                <p style={{ margin: 0 }}>
                  Merge {num(p.shares as string)} pairs → collateral {usd(p.collateral as string)} · realized {usd(p.realized_pnl as string)}
                </p>
              )}
              {pending.draft.action === "close" && est && (
                <p style={{ margin: 0 }}>
                  Merge {num(est.merge_shares as string)} then sell the rest · proceeds {usd(est.proceeds as string)} · fees {usd(est.fees as string)} ·
                  realized {usd(est.realized_pnl as string)} · left YES {num(est.remaining_yes as string)} / NO {num(est.remaining_no as string)}
                </p>
              )}
              {pending.draft.action === "cancel_orders" && p && (
                <p style={{ margin: 0 }}>
                  Request cancel of {String(p.live_orders)} live orders. {String(p.note)}
                </p>
              )}
              {pending.draft.action === "note" && <p style={{ margin: 0 }}>Add note: “{pending.draft.note}”</p>}
              {pending.draft.action === "set_status" && <p style={{ margin: 0 }}>Set status to {pending.draft.status}.</p>}
              {pending.draft.action === "acknowledge" && <p style={{ margin: 0 }}>Acknowledge this residual. The position stays open.</p>}
              {pending.preview && Object.keys(pending.preview.book_errors ?? {}).length > 0 && (
                <p className="warn" style={{ margin: 0 }}>Book errors: {Object.values(pending.preview.book_errors).join("; ")}</p>
              )}
              {isTradingAction(pending.draft.action) && (
                <p className="muted" style={{ margin: 0, fontSize: 12 }}>
                  Estimate from books fetched {pending.preview ? new Date(pending.preview.generated_at * 1000).toLocaleTimeString() : "—"}. The executed
                  result uses the books at execution time and is shown in the action history.
                </p>
              )}
            </div>
          ) : null
        }
      />
    </section>
  );
}
