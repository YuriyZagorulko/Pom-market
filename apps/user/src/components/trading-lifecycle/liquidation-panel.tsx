"use client";

import { useEffect, useState } from "react";
import type { ApiClient } from "@pom/api-client";
import { ConfirmationModal } from "@/components/confirmation-modal";
import {
  HARD_CLOSE_PHRASE,
  type LiquidationPreview,
  hardCloseBlocker,
  newIdempotencyKey,
  num,
  previewSecondsLeft,
  signClass,
  usd,
} from "@/lib/trading-lifecycle";

type GdsmItem = {
  item_id: string;
  market_title: string | null;
  condition_id: string;
  status: string;
  detail: string | null;
  sold_yes: string;
  sold_no: string;
  merged_shares: string;
  remaining_yes: string;
  remaining_no: string;
  proceeds_usd: string;
  fees_usd: string;
  realized_pnl_usd: string;
};

type Operation = {
  id: string;
  status: string;
  error: string | null;
  created_at: string;
  completed_at: string | null;
  items: Array<{ token_id: string; status: string; closed_shares: string; remaining_shares: string; error?: string | null }>;
  gdsm: {
    positions: number;
    closed: number;
    partially_closed: number;
    remaining: number;
    in_progress: number;
    capital_recovered_usd: string;
    fees_usd: string;
    realized_pnl_usd: string;
    items: GdsmItem[];
  } | null;
  report: Record<string, unknown> | null;
};

/** Liquidation Preview (read-only simulation) and the HARD CLOSE confirmation. */
export function LiquidationPanel({
  accountId,
  client,
  disabled,
  onStarted,
}: {
  accountId: string;
  client: ApiClient;
  disabled?: string | null;
  onStarted?: () => void;
}) {
  const [preview, setPreview] = useState<LiquidationPreview | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [now, setNow] = useState(() => Date.now());
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [phrase, setPhrase] = useState("");
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [opId, setOpId] = useState<string | null>(null);
  const [op, setOp] = useState<Operation | null>(null);
  const [startKey, setStartKey] = useState(() => newIdempotencyKey("hc"));

  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);

  useEffect(() => {
    if (!opId) return;
    let stop = false;
    const tick = () =>
      client
        .request<Operation>(`/api/v1/accounts/${accountId}/hard-close/${opId}`)
        .then((o) => {
          if (!stop) setOp(o);
        })
        .catch(() => undefined);
    void tick();
    const t = setInterval(tick, 3000);
    return () => {
      stop = true;
      clearInterval(t);
    };
  }, [accountId, client, opId]);

  async function calculate() {
    setLoading(true);
    setError("");
    try {
      const p = await client.request<LiquidationPreview>(`/api/v1/accounts/${accountId}/hard-close/preview`);
      setPreview(p);
      setNow(Date.now());
    } catch (e) {
      setError(e instanceof Error ? e.message : "preview failed");
    } finally {
      setLoading(false);
    }
  }

  const blocker = hardCloseBlocker(preview, phrase, now);
  const left = previewSecondsLeft(preview?.valid_until, now);

  async function start() {
    if (blocker || !preview) return;
    setBusy(true);
    setError("");
    try {
      const res = await client.request<{ operation_id: string }>(`/api/v1/accounts/${accountId}/hard-close`, {
        method: "POST",
        body: JSON.stringify({ confirmation: HARD_CLOSE_PHRASE, preview_id: preview.preview_id, reason: reason || undefined }),
        headers: { "Idempotency-Key": startKey },
      });
      setOpId(res.operation_id);
      setConfirmOpen(false);
      setPhrase("");
      setStartKey(newIdempotencyKey("hc"));
      onStarted?.();
    } catch (e) {
      setError(e instanceof Error ? e.message : "HARD CLOSE failed to start");
    } finally {
      setBusy(false);
    }
  }

  const g = preview?.gdsm;
  return (
    <section className="panel" aria-label="Liquidation preview" style={{ display: "grid", gap: 10 }}>
      <div className="row">
        <h3 style={{ margin: 0 }}>Liquidation Preview</h3>
        <div style={{ display: "flex", gap: 8 }}>
          <button type="button" className="ghost" onClick={() => void calculate()} disabled={loading}>
            {loading ? "Calculating…" : preview ? "Recalculate preview" : "Calculate preview"}
          </button>
          <button
            type="button"
            className="danger"
            disabled={Boolean(disabled) || !preview}
            title={disabled ?? undefined}
            onClick={() => {
              setError("");
              setConfirmOpen(true);
            }}
          >
            HARD CLOSE…
          </button>
        </div>
      </div>
      <p className="muted" style={{ margin: 0 }}>
        Simulation only: walks the current bid depth at the HARD CLOSE limit with fees. No order is placed by the preview.
      </p>
      {disabled && <p className="warn" style={{ margin: 0 }}>{disabled}</p>}
      {error && <p className="error" role="alert">{error}</p>}
      {preview && g && (
        <>
          <p data-testid="preview-freshness" className={left > 0 ? "muted" : "error"} style={{ margin: 0 }}>
            Generated {new Date(preview.generated_at).toLocaleTimeString()} ·{" "}
            {left > 0 ? `valid for ${left}s` : "stale: recalculate before confirming"} · books {g.data.books_loaded}/
            {g.data.books_requested}
            {g.data.book_errors > 0 && <span className="error"> · {g.data.book_errors} book errors</span>}
            {!g.data.reliable && <span className="warn"> · some estimates are unreliable</span>}
          </p>
          <div className="metrics-grid">
            <Metric label="Position cost" value={usd(g.totals.position_cost_usd)} />
            <Metric label="Mark to market" value={g.totals.mark_complete ? usd(g.totals.mark_to_market_usd) : `${usd(g.totals.mark_to_market_usd)} (incomplete)`} />
            <Metric label="Unrealized P&L" value={usd(g.totals.unrealized_pnl_usd)} tone={signClass(g.totals.unrealized_pnl_usd)} />
            <Metric label="Est. proceeds" value={usd(g.totals.estimated_liquidation_proceeds_usd)} />
            <Metric label="Est. fees" value={usd(g.totals.estimated_fees_usd)} />
            <Metric label="Est. slippage" value={usd(g.totals.estimated_slippage_usd)} />
            <Metric label="Est. liquidation P&L" value={usd(g.totals.estimated_liquidation_pnl_usd)} tone={signClass(g.totals.estimated_liquidation_pnl_usd)} />
            <Metric label="Realized P&L to date" value={usd(g.totals.realized_pnl_to_date_usd)} tone={signClass(g.totals.realized_pnl_to_date_usd)} />
            <Metric label="Equity now" value={usd(g.totals.current_equity_usd)} />
            <Metric label="Est. final equity" value={usd(g.totals.estimated_final_equity_usd)} />
            <Metric label="Not liquidatable" value={String(g.totals.not_liquidatable)} tone={g.totals.not_liquidatable ? "negative" : ""} />
            <Metric label="Partially liquidatable" value={String(g.totals.partially_liquidatable)} tone={g.totals.partially_liquidatable ? "negative" : ""} />
          </div>
          {g.positions.length === 0 ? (
            <p className="muted">No open GDSM positions on this account.</p>
          ) : (
            <div style={{ overflowX: "auto" }}>
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Market</th>
                    <th>Strategy</th>
                    <th>YES / NO</th>
                    <th>Avg YES / NO</th>
                    <th>Bid YES / NO</th>
                    <th>Plan</th>
                    <th>VWAP YES / NO</th>
                    <th>Proceeds</th>
                    <th>Fees</th>
                    <th>Slippage</th>
                    <th>Unrealized</th>
                    <th>Est. realized</th>
                    <th>Liquidatable</th>
                  </tr>
                </thead>
                <tbody>
                  {g.positions.map((p) => {
                    const v = p.valuation;
                    const s = v.recommended === "sell_all" && v.sell_all ? v.sell_all : v.merge_then_sell;
                    return (
                      <tr key={`${p.strategy_id}:${v.condition_id}`}>
                        <td title={v.condition_id}>{v.title || v.condition_id}</td>
                        <td>{p.strategy_name}{p.archived && <span className="warn"> (archived: excluded)</span>}</td>
                        <td>{num(v.yes_shares)} / {num(v.no_shares)}</td>
                        <td>{num(v.yes_avg, 4)} / {num(v.no_avg, 4)}</td>
                        <td>
                          {v.yes.available ? num(v.yes.best_bid, 3) : <span className="error">no book</span>} /{" "}
                          {v.no.available ? num(v.no.best_bid, 3) : <span className="error">no book</span>}
                        </td>
                        <td title={v.recommendation_reason}>
                          {v.recommended === "sell_all" ? "Sell all" : Number(s.merge_shares) > 0 ? `Merge ${num(s.merge_shares)} + sell rest` : "Sell"}
                        </td>
                        <td>{num(s.sell_yes.vwap, 4)} / {num(s.sell_no.vwap, 4)}</td>
                        <td>{usd(p.estimated_proceeds_usd)}</td>
                        <td>{usd(p.estimated_fees_usd)}</td>
                        <td>{usd(p.estimated_slippage_usd)}</td>
                        <td className={signClass(v.unrealized_pnl)}>{usd(v.unrealized_pnl)}</td>
                        <td className={signClass(p.estimated_realized_pnl_usd)}>{usd(p.estimated_realized_pnl_usd)}</td>
                        <td>
                          <span className={v.liquidatable === "full" ? "ok" : "error"}>{v.liquidatable}</span>
                          {v.reasons.length > 0 && <div className="muted" style={{ fontSize: 11 }}>{v.reasons.join("; ")}</div>}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
          <p className="muted" style={{ fontSize: 12, margin: 0 }}>{g.disclaimer}</p>
        </>
      )}

      {op && <OperationStatus op={op} />}

      <ConfirmationModal
        open={confirmOpen}
        title="Confirm HARD CLOSE"
        destructive
        busy={busy}
        busyMessage="Starting HARD CLOSE…"
        error={error}
        confirmLabel="Start HARD CLOSE"
        confirmDisabled={Boolean(blocker)}
        onCancel={() => setConfirmOpen(false)}
        onConfirm={() => void start()}
        description={
          <div style={{ display: "grid", gap: 8 }}>
            <p style={{ margin: 0 }}>
              Cancels every BUY order, then merges or sells every position on this account with aggressive limit
              orders (PAPER). Fills are final. Positions that cannot be sold stay open and become residuals.
            </p>
            {preview && g ? (
              <div data-testid="hard-close-confirm-preview">
                <strong>Latest preview</strong> ({left > 0 ? `valid ${left}s` : "stale"}): {g.totals.positions} positions ·
                est. proceeds {usd(g.totals.estimated_liquidation_proceeds_usd)} · fees {usd(g.totals.estimated_fees_usd)} ·
                est. P&L {usd(g.totals.estimated_liquidation_pnl_usd)} · not liquidatable {g.totals.not_liquidatable}
              </div>
            ) : null}
            {preview && left <= 0 && (
              <button type="button" className="ghost" onClick={() => void calculate()} disabled={loading}>
                {loading ? "Recalculating…" : "Recalculate preview"}
              </button>
            )}
            <label>
              Reason (recorded)
              <input value={reason} onChange={(e) => setReason(e.target.value)} maxLength={500} />
            </label>
            <label>
              Type {HARD_CLOSE_PHRASE} to confirm
              <input
                value={phrase}
                onChange={(e) => setPhrase(e.target.value)}
                placeholder={`Type ${HARD_CLOSE_PHRASE}`}
                autoComplete="off"
                aria-label="Hard close confirmation phrase"
              />
            </label>
            {blocker && <p className="warn" style={{ margin: 0 }}>{blocker}</p>}
          </div>
        }
      />
    </section>
  );
}

function Metric({ label, value, tone }: { label: string; value: string; tone?: string }) {
  return (
    <div className="metric-card">
      <span className="muted" style={{ fontSize: 12 }}>{label}</span>
      <strong className={tone}>{value}</strong>
    </div>
  );
}

/** Real operation state from the server; no simulated progress. */
export function OperationStatus({ op }: { op: Operation }) {
  const g = op.gdsm;
  return (
    <div className="panel" data-testid="hard-close-operation">
      <p style={{ margin: 0 }}>
        HARD CLOSE operation <strong>{op.status}</strong>
        {op.completed_at ? ` · finished ${new Date(op.completed_at).toLocaleString()}` : " · running on the worker"}
      </p>
      {g && g.positions > 0 && (
        <>
          <p className="muted" style={{ margin: "4px 0" }}>
            GDSM positions: {g.closed} closed · {g.partially_closed} partial · {g.remaining} remaining · {g.in_progress} in progress ·
            recovered {usd(g.capital_recovered_usd)} · fees {usd(g.fees_usd)} · realized {usd(g.realized_pnl_usd)}
          </p>
          <table className="data-table">
            <thead>
              <tr><th>Market</th><th>Status</th><th>Merged</th><th>Sold YES / NO</th><th>Left YES / NO</th><th>Proceeds</th><th>Detail</th></tr>
            </thead>
            <tbody>
              {g.items.map((it) => (
                <tr key={it.item_id}>
                  <td>{it.market_title ?? it.condition_id}</td>
                  <td>{it.status}</td>
                  <td>{num(it.merged_shares)}</td>
                  <td>{num(it.sold_yes)} / {num(it.sold_no)}</td>
                  <td>{num(it.remaining_yes)} / {num(it.remaining_no)}</td>
                  <td>{usd(it.proceeds_usd)}</td>
                  <td className={["failed", "partial", "dust", "excluded"].includes(it.status) ? "error" : "muted"}>{it.detail}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
      {op.items.length > 0 && (
        <p className="muted" style={{ margin: "4px 0" }}>
          Copy positions: {op.items.filter((i) => i.status === "closed").length}/{op.items.length} closed
        </p>
      )}
    </div>
  );
}
