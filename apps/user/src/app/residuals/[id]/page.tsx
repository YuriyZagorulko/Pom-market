"use client";

import Link from "next/link";
import { useParams } from "next/navigation";
import { useState } from "react";
import { Desk, useResource } from "@/components/desk";
import { ResidualActions } from "@/components/trading-lifecycle/residual-actions";
import { useSession } from "@/lib/session";
import { ageLabel, marketUrl, num, signClass, usd } from "@/lib/trading-lifecycle";

export default function ResidualDetailPage() {
  return (
    <Desk>
      <ResidualDetail />
    </Desk>
  );
}

type Level = { price: string; size: string };
type BookView = {
  available: boolean;
  best_bid?: string | null;
  best_ask?: string | null;
  spread?: string | null;
  bids?: Level[];
  asks?: Level[];
  bid_depth_usd?: string;
  min_order_size?: string;
  book_age_secs?: number | null;
  fetched_at?: number;
};

type Detail = {
  residual: Record<string, unknown> & {
    id: string;
    status: string;
    reason: string;
    source: string;
    opened_at: string;
    resolved_at: string | null;
    acknowledged_at: string | null;
  };
  strategy: { id: string; name: string; status: string; config: Record<string, unknown> };
  account: { id: string; name: string; trading_control_state: string };
  market: {
    condition_id: string;
    title: string | null;
    event_group: string | null;
    end_ts: number | null;
    in_universe: boolean;
    engine_phase: string;
    first_fill_ts: number | null;
    last_fill_ts: number | null;
    meta: { question?: string | null; url?: string | null; slug?: string | null; closed?: boolean | null; accepting_orders?: boolean | null; end_date?: string | null; resolution_status?: string | null; available: boolean; error?: string | null };
  };
  position: {
    yes_shares: string;
    no_shares: string;
    yes_cost: string;
    no_cost: string;
    yes_avg: string;
    no_avg: string;
    paired: string;
    unpaired_yes: string;
    unpaired_no: string;
    merged_shares: string;
    realized_pnl: string;
  };
  history: {
    fills: Array<{ ts: number; outcome: string; side: string; role: string | null; shares: string; price: string; cost: string; fee: string; fill_id: string }>;
    bought: Record<string, { shares: string; notional: string; fees: string; fills: number; average_price: string | null }>;
    sold: Record<string, { shares: string; notional: string; fees: string; fills: number; average_price: string | null }>;
    merges: Array<Record<string, unknown>>;
    orders: Array<{ id: string; outcome: string; side: string; limit: string; shares: string; filled: string; status: string; live: boolean; placed_ts: number; cancellation_reason?: string | null }>;
    open_orders: number;
  };
  live_market: {
    fetched_at: number;
    yes: BookView;
    no: BookView;
    book_errors: Record<string, string>;
    last_trade: { YES: string | null; NO: string | null };
    recent_trades: Array<{ outcome: string; side: string | null; price: string; size: string; ts: number }> | null;
    trades_error: string | null;
    price_history: { YES: Array<{ t: number; p: string }> | null; NO: Array<{ t: number; p: string }> | null; error: string | null };
    change_24h: { YES: string | null; NO: string | null };
  };
  analysis: {
    valuation: { mark_value: string | null; unrealized_pnl: string | null; cost_basis: string; recommended: string; recommendation_reason: string; liquidatable: string; reasons: string[] };
    options: Array<Record<string, unknown> & { key: string; label: string; note?: string; realized_pnl?: string | null; proceeds?: string | null }>;
    cost_basis: string;
    pair_cost: string | null;
  };
  notes: Array<{ id: string; body: string; created_at: string }>;
  actions: Array<{ id: string; action: string; status: string; created_at: string; actor_id: string | null; error: string | null; result: unknown }>;
};

function ResidualDetail() {
  const params = useParams<{ id: string }>();
  const id = params?.id ?? "";
  const { client } = useSession();
  const detail = useResource<Detail>(`/api/v1/residuals/${id}`, { enabled: Boolean(id) });
  const [refreshedAt, setRefreshedAt] = useState<number | null>(null);
  const d = detail.data;

  if (detail.error) return <p className="error">{detail.error}</p>;
  if (!d) return <p className="muted">Loading residual…</p>;
  const url = marketUrl(d.market.meta);
  const now = Date.now();

  return (
    <section style={{ display: "grid", gap: 14 }}>
      <p style={{ margin: 0 }}><Link href="/residuals">← Manual residuals</Link></p>
      <div className="row">
        <div>
          <h1 style={{ margin: 0 }}>{d.market.title ?? d.market.condition_id}</h1>
          <span className="muted">
            {d.strategy.name} · {d.account.name} ({d.account.trading_control_state}) · phase {d.market.engine_phase}
          </span>
        </div>
        <span data-testid="residual-status" className={`status-badge ${d.residual.status === "resolved" ? "capital-funded" : d.residual.status === "needs_attention" ? "capital-not-funded" : "capital-partial"}`}>
          {d.residual.status.replace(/_/g, " ")}
        </span>
      </div>
      <p className="muted" style={{ margin: 0 }}>
        {d.residual.reason} · source {d.residual.source} · opened {new Date(d.residual.opened_at).toLocaleString()}
        {d.residual.resolved_at && ` · resolved ${new Date(d.residual.resolved_at).toLocaleString()}`}
      </p>
      <div style={{ display: "flex", gap: 8 }}>
        <button
          type="button"
          className="ghost"
          onClick={() => {
            detail.reload();
            setRefreshedAt(Date.now());
          }}
        >
          Refresh market data
        </button>
        <button type="button" className="ghost" onClick={() => detail.reload()}>
          Recalculate scenarios
        </button>
        <span className="muted" style={{ alignSelf: "center", fontSize: 13 }}>
          Books fetched {ageLabel(d.live_market.fetched_at * 1000, now)} ago{refreshedAt ? " (refreshed)" : ""}
        </span>
      </div>

      <div className="grid" style={{ gridTemplateColumns: "repeat(auto-fill, minmax(280px, 1fr))" }}>
        <div className="panel">
          <h3 style={{ marginTop: 0 }}>Market</h3>
          <p style={{ margin: 0, fontSize: 13 }}>
            {d.market.meta.question ?? d.market.title}
            <br />Condition <code>{d.market.condition_id}</code>
            <br />Ends {d.market.end_ts ? new Date(d.market.end_ts * 1000).toLocaleString() : d.market.meta.end_date ?? "—"}
            <br />Status: {d.market.meta.closed ? "closed" : d.market.meta.accepting_orders === false ? "not accepting orders" : "open"}
            {d.market.meta.resolution_status && ` · ${d.market.meta.resolution_status}`}
            <br />In strategy universe: {d.market.in_universe ? "yes" : "no"}
            {url && (<><br /><a href={url} target="_blank" rel="noreferrer">Open on Polymarket ↗</a></>)}
            {!d.market.meta.available && <><br /><span className="warn">Market metadata unavailable: {d.market.meta.error}</span></>}
          </p>
        </div>
        <div className="panel">
          <h3 style={{ marginTop: 0 }}>Position</h3>
          <p style={{ margin: 0, fontSize: 13 }}>
            YES {num(d.position.yes_shares)} @ {num(d.position.yes_avg, 4)} (cost {usd(d.position.yes_cost)})
            <br />NO {num(d.position.no_shares)} @ {num(d.position.no_avg, 4)} (cost {usd(d.position.no_cost)})
            <br />Paired {num(d.position.paired)} · unpaired YES {num(d.position.unpaired_yes)} / NO {num(d.position.unpaired_no)}
            <br />Pair cost {num(d.analysis.pair_cost, 4)} · merged {num(d.position.merged_shares)}
            <br />Realized <span className={signClass(d.position.realized_pnl)}>{usd(d.position.realized_pnl)}</span> · mark{" "}
            {usd(d.analysis.valuation.mark_value)} · unrealized{" "}
            <span className={signClass(d.analysis.valuation.unrealized_pnl)}>{usd(d.analysis.valuation.unrealized_pnl)}</span>
          </p>
        </div>
        <BookPanel title="YES book" book={d.live_market.yes} last={d.live_market.last_trade.YES} change={d.live_market.change_24h.YES} />
        <BookPanel title="NO book" book={d.live_market.no} last={d.live_market.last_trade.NO} change={d.live_market.change_24h.NO} />
      </div>
      {Object.keys(d.live_market.book_errors ?? {}).length > 0 && (
        <p className="error" style={{ margin: 0 }}>Book errors: {Object.values(d.live_market.book_errors).join("; ")}</p>
      )}

      <section className="panel">
        <h3 style={{ marginTop: 0 }}>Profitability and scenarios</h3>
        <p className="muted" style={{ marginTop: 0, fontSize: 13 }}>
          Recommended for liquidation: {d.analysis.valuation.recommended} ({d.analysis.valuation.recommendation_reason}) ·
          liquidatable: {d.analysis.valuation.liquidatable}
          {d.analysis.valuation.reasons.length > 0 && ` · ${d.analysis.valuation.reasons.join("; ")}`}
        </p>
        <table className="data-table" data-testid="scenarios">
          <thead><tr><th>Option</th><th>Proceeds</th><th>Realized P&L</th><th>Notes</th></tr></thead>
          <tbody>
            {d.analysis.options.map((o) => {
              const est = (o.estimate ?? (o.scenario as Record<string, unknown> | undefined)) as Record<string, unknown> | undefined;
              const proceeds = (o.proceeds as string | null | undefined) ?? (est?.net as string | undefined) ?? (est?.proceeds as string | undefined) ?? null;
              const pnl = (o.realized_pnl as string | null | undefined) ?? (est?.realized_pnl as string | undefined) ?? null;
              return (
                <tr key={o.key}>
                  <td>{o.label}</td>
                  <td>{usd(proceeds)}</td>
                  <td className={signClass(pnl)}>{usd(pnl ?? (o.unrealized_pnl as string | null | undefined))}</td>
                  <td className="muted" style={{ fontSize: 12 }}>
                    {o.note ?? (o.reason as string | undefined) ?? (est?.reason as string | undefined) ?? ""}
                    {o.key === "complete_second_leg" && o.detail ? ` · ${describeCompletion(o.detail as Record<string, unknown>)}` : ""}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </section>

      <ResidualActions
        client={client}
        residualId={d.residual.id}
        status={d.residual.status}
        held={{ yes: Number(d.position.yes_shares), no: Number(d.position.no_shares) }}
        paired={Number(d.position.paired)}
        liveOrders={d.history.open_orders}
        onDone={() => detail.reload()}
      />

      <section className="panel">
        <h3 style={{ marginTop: 0 }}>Acquisition history (actual fills)</h3>
        <p className="muted" style={{ marginTop: 0, fontSize: 13 }}>
          Bought YES {num(d.history.bought.YES?.shares)} for {usd(d.history.bought.YES?.notional)} · NO {num(d.history.bought.NO?.shares)} for{" "}
          {usd(d.history.bought.NO?.notional)} · sold YES {num(d.history.sold.YES?.shares)} / NO {num(d.history.sold.NO?.shares)} ·{" "}
          {d.history.merges.length} merges · {d.history.open_orders} live orders
        </p>
        <table className="data-table">
          <thead><tr><th>Time</th><th>Side</th><th>Outcome</th><th>Shares</th><th>Price</th><th>Cost</th><th>Fee</th><th>Role</th></tr></thead>
          <tbody>
            {d.history.fills.map((f) => (
              <tr key={f.fill_id}>
                <td>{new Date(f.ts * 1000).toLocaleString()}</td>
                <td>{f.side}</td>
                <td>{f.outcome}</td>
                <td>{num(f.shares)}</td>
                <td>{num(f.price, 4)}</td>
                <td>{usd(f.cost)}</td>
                <td>{usd(f.fee, 4)}</td>
                <td>{f.role ?? "—"}</td>
              </tr>
            ))}
          </tbody>
        </table>
        {d.history.orders.length > 0 && (
          <details style={{ marginTop: 8 }}>
            <summary>Orders ({d.history.orders.length})</summary>
            <table className="data-table">
              <thead><tr><th>Placed</th><th>Side</th><th>Outcome</th><th>Limit</th><th>Shares</th><th>Filled</th><th>Status</th><th>Reason</th></tr></thead>
              <tbody>
                {d.history.orders.map((o) => (
                  <tr key={o.id}>
                    <td>{new Date(o.placed_ts * 1000).toLocaleString()}</td>
                    <td>{o.side}</td>
                    <td>{o.outcome}</td>
                    <td>{num(o.limit, 4)}</td>
                    <td>{num(o.shares)}</td>
                    <td>{num(o.filled)}</td>
                    <td>{String(o.status)}{o.live ? " (live)" : ""}</td>
                    <td className="muted" style={{ fontSize: 12 }}>{o.cancellation_reason ?? ""}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </details>
        )}
      </section>

      <section className="panel">
        <h3 style={{ marginTop: 0 }}>Recent trades and price history</h3>
        {d.live_market.trades_error && <p className="warn">Trades unavailable: {d.live_market.trades_error}</p>}
        {d.live_market.recent_trades && d.live_market.recent_trades.length > 0 ? (
          <table className="data-table">
            <thead><tr><th>Time</th><th>Outcome</th><th>Side</th><th>Price</th><th>Size</th></tr></thead>
            <tbody>
              {d.live_market.recent_trades.slice(0, 20).map((t, i) => (
                <tr key={`${t.ts}-${i}`}>
                  <td>{new Date(t.ts * 1000).toLocaleString()}</td>
                  <td>{t.outcome}</td>
                  <td>{t.side ?? "—"}</td>
                  <td>{num(t.price, 4)}</td>
                  <td>{num(t.size)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        ) : (
          <p className="muted">No recent trades returned.</p>
        )}
        {d.live_market.price_history.error && <p className="warn">Price history unavailable: {d.live_market.price_history.error}</p>}
        <div style={{ display: "flex", gap: 16, flexWrap: "wrap" }}>
          <Sparkline label="YES" points={d.live_market.price_history.YES} />
          <Sparkline label="NO" points={d.live_market.price_history.NO} />
        </div>
      </section>

      <section className="panel">
        <h3 style={{ marginTop: 0 }}>Notes and action history</h3>
        {d.notes.length === 0 ? <p className="muted">No notes.</p> : (
          <ul>
            {d.notes.map((n) => <li key={n.id}>{new Date(n.created_at).toLocaleString()}: {n.body}</li>)}
          </ul>
        )}
        <table className="data-table" data-testid="action-history">
          <thead><tr><th>Time</th><th>Action</th><th>Status</th><th>Detail</th></tr></thead>
          <tbody>
            {d.actions.map((a) => (
              <tr key={a.id}>
                <td>{new Date(a.created_at).toLocaleString()}</td>
                <td>{a.action}</td>
                <td className={a.status === "failed" || a.status === "rejected" ? "error" : ""}>{a.status}</td>
                <td className="muted" style={{ fontSize: 12 }}>{a.error ?? summarize(a.result)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </section>
    </section>
  );
}

function describeCompletion(detail: Record<string, unknown>): string {
  if (!detail || typeof detail !== "object") return "";
  const parts = [
    detail.leg ? `buy ${String(detail.leg)} ${num(detail.shares_needed as string)}` : "",
    detail.ask_vwap ? `ask VWAP ${num(detail.ask_vwap as string, 4)}` : "no executable ask",
    detail.max_second_leg_price ? `cap ${num(detail.max_second_leg_price as string, 4)}` : "",
    detail.permission_reason ? String(detail.permission_reason) : "",
  ];
  return parts.filter(Boolean).join(" · ");
}

function summarize(v: unknown): string {
  if (v === null || v === undefined) return "";
  const s = JSON.stringify(v);
  return s.length > 160 ? `${s.slice(0, 160)}…` : s;
}

function BookPanel({ title, book, last, change }: { title: string; book: BookView; last: string | null; change: string | null }) {
  return (
    <div className="panel">
      <h3 style={{ marginTop: 0 }}>{title}</h3>
      {!book.available ? (
        <p className="error" style={{ margin: 0 }}>No book: prices are not estimated.</p>
      ) : (
        <>
          <p style={{ margin: "0 0 6px", fontSize: 13 }}>
            Bid {num(book.best_bid, 3)} · ask {num(book.best_ask, 3)} · spread {num(book.spread, 3)} · bid depth {usd(book.bid_depth_usd)}
            <br />Last trade {num(last, 3)} · 24h change {num(change, 3)} · min order {num(book.min_order_size)}
            {book.book_age_secs !== null && book.book_age_secs !== undefined && ` · venue book age ${book.book_age_secs}s`}
          </p>
          <table className="data-table">
            <thead><tr><th>Bid</th><th>Size</th><th>Ask</th><th>Size</th></tr></thead>
            <tbody>
              {Array.from({ length: Math.min(5, Math.max(book.bids?.length ?? 0, book.asks?.length ?? 0)) }).map((_, i) => (
                <tr key={i}>
                  <td>{num(book.bids?.[i]?.price, 3)}</td>
                  <td>{num(book.bids?.[i]?.size)}</td>
                  <td>{num(book.asks?.[i]?.price, 3)}</td>
                  <td>{num(book.asks?.[i]?.size)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
    </div>
  );
}

function Sparkline({ label, points }: { label: string; points: Array<{ t: number; p: string }> | null }) {
  if (!points || points.length < 2) return <p className="muted">{label}: no price history.</p>;
  const w = 320;
  const h = 80;
  const t0 = points[0].t;
  const t1 = points[points.length - 1].t;
  const ys = points.map((p) => Number(p.p));
  const min = Math.min(...ys);
  const max = Math.max(...ys);
  const span = max - min || 1;
  const path = points
    .map((p, i) => {
      const x = ((p.t - t0) / (t1 - t0 || 1)) * w;
      const y = h - ((Number(p.p) - min) / span) * h;
      return `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`;
    })
    .join(" ");
  return (
    <figure style={{ margin: 0 }}>
      <svg width={w} height={h} role="img" aria-label={`${label} price history`}>
        <path d={path} fill="none" stroke="currentColor" strokeWidth={1.5} />
      </svg>
      <figcaption className="muted" style={{ fontSize: 12 }}>
        {label}: {num(min, 3)}–{num(max, 3)} over {Math.round((t1 - t0) / 3600)}h · last {num(ys[ys.length - 1], 3)}
      </figcaption>
    </figure>
  );
}
