"use client";

import Link from "next/link";
import { useParams } from "next/navigation";
import { FormEvent, useState } from "react";
import { Desk, useResource } from "@/components/desk";
import { useSession } from "@/lib/session";

type CompareResult = {
  frames: number;
  modes: Array<{ mode: string; realized_pnl: string; equity: string; max_drawdown: string; merges: number; fills: number; unpaired: string }>;
  note: string;
};

type Detail = {
  strategy: {
    id: string;
    name: string;
    status: string;
    quote_mode: string;
    sim_mode: string;
    bankroll_usd: string;
    available_cash_usd: string;
    reserved_cash_usd: string;
    invested_capital_usd: string;
    realized_pnl_usd: string;
    peak_equity_usd: string;
    max_drawdown_usd: string;
    config: Record<string, unknown>;
    engine_state: {
      engine: {
        capital: { available: string; reserved: string; invested: string; realized: string; bankroll: string };
        markets: Record<string, {
          title: string;
          yes_shares: string;
          no_shares: string;
          yes_cost: string;
          no_cost: string;
          merged_shares: string;
          realized: string;
          unpaired_since: number | null;
        }>;
        orders: Array<{ id: string; condition_id: string; leg: string; limit: string; original_shares: string; filled_shares: string; status: string }>;
        merges: Array<{ id: string; condition_id: string; shares: string; pnl: string; collateral: string }>;
        fills: Array<{ id: string; leg: string; price: string; shares: string; quality: string }>;
        regime: string;
        stats?: {
          refusals?: Record<string, number>;
          cancelled?: number;
          second_leg_secs?: number[];
          max_unpaired_usd?: string;
          markets_paired?: number;
          markets_one_sided?: number;
          merge_shares?: string;
          merge_cost?: string;
          merge_pnl?: string;
        };
      };
      universe: Array<{ condition_id: string; title: string; event_group: string; yes_token: string; no_token: string; end_ts: number; tags: string[] }>;
    };
  };
  journal: Array<{ kind: string; payload: Record<string, unknown>; at: string }>;
};

export default function Page() {
  return (
    <Desk>
      <Detail />
    </Desk>
  );
}

function Detail() {
  const params = useParams<{ id: string }>();
  const id = params.id;
  const { data, error, reload } = useResource<Detail>(`/api/v1/gdsm/${id}`, { refreshMs: 8000 });
  const { client } = useSession();
  const [message, setMessage] = useState("");
  const [scan, setScan] = useState<Array<Record<string, unknown>>>([]);
  const [frames, setFrames] = useState("");
  const [comparison, setComparison] = useState<CompareResult | null>(null);

  async function act(path: string, body?: unknown) {
    setMessage("");
    try {
      await client.request(path, { method: "POST", body: body ? JSON.stringify(body) : "{}" });
      reload();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : "request failed");
    }
  }

  async function addMarket(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    const tags = String(form.get("tags") || "geopolitics").split(",").map((t) => t.trim()).filter(Boolean);
    await act(`/api/v1/gdsm/${id}/markets`, {
      condition_id: String(form.get("condition_id") || ""),
      event_group: String(form.get("event_group") || "manual"),
      title: String(form.get("title") || ""),
      yes_token: String(form.get("yes_token") || ""),
      no_token: String(form.get("no_token") || ""),
      end_ts: Number(form.get("end_ts") || 0),
      tags,
      neg_risk: false,
      closed: false,
    });
  }

  if (error) return <p className="error">{error}</p>;
  if (!data) return <p>Loading…</p>;
  const s = data.strategy;
  const engine = s.engine_state.engine;
  const markets = Object.entries(engine.markets ?? {});
  const unpaired = markets.filter(([, m]) => Number(m.yes_shares) !== Number(m.no_shares) && (Number(m.yes_shares) > 0 || Number(m.no_shares) > 0));
  const equity = Number(s.available_cash_usd) + Number(s.reserved_cash_usd) + Number(s.invested_capital_usd);
  const roi = Number(s.bankroll_usd) ? (Number(s.realized_pnl_usd) / Number(s.bankroll_usd)) * 100 : 0;

  return (
    <section>
      <p><Link href="/gdsm">← GDSM</Link></p>
      <h1>{s.name}</h1>
      <p>{s.status} · {s.quote_mode} · {s.sim_mode} · regime {engine.regime}</p>
      <p>
        <button type="button" onClick={() => act(`/api/v1/gdsm/${id}/start`)}>Start paper</button>{" "}
        <button
          type="button"
          onClick={() => {
            if (!window.confirm("Stop cancels every resting order on this strategy, on every market, not only the one on screen.")) return;
            void act(`/api/v1/gdsm/${id}/stop`);
          }}
        >
          Stop
        </button>
        <p className="muted">Stop and Remove cancel all resting GDSM orders for this strategy. They do not cancel orders of other strategies.</p>
      </p>
      {message && <p>{message}</p>}

      <h2>Portfolio</h2>
      <div className="grid">
        <div className="card"><b>Bankroll</b><div>{s.bankroll_usd}</div></div>
        <div className="card"><b>Available</b><div>{s.available_cash_usd}</div></div>
        <div className="card"><b>Reserved</b><div>{s.reserved_cash_usd}</div></div>
        <div className="card"><b>Invested</b><div>{s.invested_capital_usd}</div></div>
        <div className="card"><b>Realized</b><div>{s.realized_pnl_usd}</div></div>
        <div className="card"><b>Equity</b><div>{equity.toFixed(2)}</div></div>
        <div className="card"><b>ROI on bankroll</b><div>{roi.toFixed(2)}%</div></div>
        <div className="card"><b>Max drawdown</b><div>{s.max_drawdown_usd}</div></div>
      </div>

      <h2>Inventory</h2>
      {!markets.length && <p>No fills yet.</p>}
      {markets.map(([cid, m]) => {
        const yes = Number(m.yes_shares);
        const no = Number(m.no_shares);
        const paired = Math.min(yes, no);
        const avgYes = yes ? Number(m.yes_cost) / yes : 0;
        const avgNo = no ? Number(m.no_cost) / no : 0;
        return (
          <div key={cid} className="card">
            <b>{m.title || cid}</b>
            <div>YES {m.yes_shares} @ {avgYes.toFixed(4)} · NO {m.no_shares} @ {avgNo.toFixed(4)}</div>
            <div>Paired {paired.toFixed(4)} · unpaired YES {Math.max(yes - paired, 0).toFixed(4)} · unpaired NO {Math.max(no - paired, 0).toFixed(4)}</div>
            <div>Pair cost {(yes && no) ? (avgYes + avgNo).toFixed(4) : "—"} · merged {m.merged_shares} · realized {m.realized}</div>
            <div className="muted">Waiting since {m.unpaired_since ? new Date(m.unpaired_since * 1000).toISOString() : "flat"}</div>
          </div>
        );
      })}

      <h2>Stuck one-sided markets</h2>
      {!unpaired.length && <p>None.</p>}
      {unpaired.map(([cid, m]) => <div key={cid}>{m.title}: YES {m.yes_shares} / NO {m.no_shares}</div>)}

      <h2>Orders</h2>
      {(engine.orders ?? []).slice(-30).reverse().map((o) => (
        <div key={o.id}>{o.status} {o.leg} {o.filled_shares}/{o.original_shares} @ {o.limit} · {o.condition_id.slice(0, 10)}</div>
      ))}

      <h2>Fills</h2>
      {(engine.fills ?? []).slice(-20).reverse().map((f) => (
        <div key={f.id}>{f.quality} {f.leg} {f.shares} @ {f.price}</div>
      ))}

      <h2>Analytics</h2>
      <div className="grid">
        <div className="card"><b>Markets that paired</b><div>{engine.stats?.markets_paired ?? 0}</div></div>
        <div className="card"><b>One-sided now</b><div>{engine.stats?.markets_one_sided ?? unpaired.length}</div></div>
        <div className="card"><b>Max unpaired</b><div>{engine.stats?.max_unpaired_usd ?? "0"}</div></div>
        <div className="card"><b>Cancelled</b><div>{engine.stats?.cancelled ?? 0}</div></div>
        <div className="card"><b>Avg pair cost</b><div>{(() => {
          const shares = Number(engine.stats?.merge_shares ?? 0);
          const cost = Number(engine.stats?.merge_cost ?? 0);
          return shares > 0 ? (cost / shares).toFixed(4) : "—";
        })()}</div></div>
        <div className="card"><b>Net edge / share</b><div>{(() => {
          const shares = Number(engine.stats?.merge_shares ?? 0);
          const pnl = Number(engine.stats?.merge_pnl ?? 0);
          return shares > 0 ? (pnl / shares).toFixed(4) : "—";
        })()}</div></div>
        <div className="card"><b>Avg time to second leg</b><div>{(() => {
          const rows = engine.stats?.second_leg_secs ?? [];
          if (!rows.length) return "—";
          return `${Math.round(rows.reduce((a, b) => a + b, 0) / rows.length)}s`;
        })()}</div></div>
      </div>
      <div className="grid">
        <div className="card"><b>Fills</b><div>{(engine.fills ?? []).length}</div></div>
        <div className="card"><b>Confirmed</b><div>{(engine.fills ?? []).filter((f) => f.quality === "confirmed_through").length}</div></div>
        <div className="card"><b>Estimated</b><div>{(engine.fills ?? []).filter((f) => f.quality !== "confirmed_through").length}</div></div>
        <div className="card"><b>One-sided markets</b><div>{unpaired.length}</div></div>
        <div className="card"><b>Merges</b><div>{(engine.merges ?? []).length}</div></div>
        <div className="card"><b>Open orders</b><div>{(engine.orders ?? []).filter((o) => o.status === "open" || o.status === "partial" || o.status === "cancel_pending").length}</div></div>
      </div>

      <h2>Merges</h2>
      {(engine.merges ?? []).slice(-20).reverse().map((m) => (
        <div key={m.id}>{m.shares} shares · collateral {m.collateral} · pnl {m.pnl}</div>
      ))}

      <h2>Selected markets</h2>
      {s.engine_state.universe.map((m) => (
        <div key={m.condition_id}>
          {m.title} · {m.event_group} · {m.condition_id.slice(0, 12)}{" "}
          <button type="button" onClick={() => {
            if (!window.confirm("Remove cancels every resting order on this strategy, including markets you are keeping.")) return;
            void client.request(`/api/v1/gdsm/${id}/markets/${m.condition_id}`, { method: "DELETE" }).then(() => reload());
          }}>Remove</button>
        </div>
      ))}

      <h2>Add market</h2>
      <form onSubmit={addMarket} className="grid">
        <label>Condition ID<input name="condition_id" required /></label>
        <label>Title<input name="title" required /></label>
        <label>Event group<input name="event_group" defaultValue="manual" /></label>
        <label>YES token<input name="yes_token" required /></label>
        <label>NO token<input name="no_token" required /></label>
        <label>End unix seconds<input name="end_ts" required /></label>
        <label>Tags<input name="tags" defaultValue="geopolitics" /></label>
        <button type="submit">Add</button>
      </form>

      <h2>Scanner</h2>
      <p className="muted">A quote is not an arbitrage signal. Pair cost uses the bid we would rest and, for the second leg, the ask we would have to pay.</p>
      <button type="button" onClick={async () => {
        const config = { ...s.config, all_binary: true };
        const result = await client.request<{ markets: Array<Record<string, unknown>> }>("/api/v1/gdsm/scan", { method: "POST", body: JSON.stringify({ config }) });
        setScan(result.markets ?? []);
      }}>Scan binary markets</button>
      <button type="button" onClick={async () => {
        const result = await client.request<{ markets: Array<Record<string, unknown>> }>("/api/v1/gdsm/scan", { method: "POST", body: JSON.stringify({ config: s.config }) });
        setScan(result.markets ?? []);
      }}>Scan saved categories</button>
      {scan.slice(0, 20).map((m) => (
        <div key={String(m.condition_id)}>
          {String(m.title)}{" "}
          <button type="button" onClick={() => act(`/api/v1/gdsm/${id}/markets`, m)}>Use</button>
        </div>
      ))}

      <h2>Limits</h2>
      <form
        className="grid"
        onSubmit={(event) => {
          event.preventDefault();
          const form = new FormData(event.currentTarget);
          const config: Record<string, unknown> = { ...s.config };
          for (const key of [
            "reserve_ratio",
            "max_deployed_usd",
            "min_clip_usd",
            "max_clip_usd",
            "max_pair_cost",
            "min_net_edge",
            "max_unpaired_per_market_usd",
            "max_unpaired_total_usd",
            "max_event_group_unpaired_usd",
            "min_liquidity_usd",
            "min_depth_usd",
            "max_spread",
            "max_volatility",
            "event_jump",
            "trend_volatility",
            "merge_fee_per_share",
            "max_daily_loss_usd",
          ]) {
            config[key] = String(form.get(key) || "");
          }
          config.horizon_min_days = Number(form.get("horizon_min_days"));
          config.horizon_max_days = Number(form.get("horizon_max_days"));
          config.fee_bps = Number(form.get("fee_bps"));
          config.capital_cost_bps = Number(form.get("capital_cost_bps"));
          config.second_leg_timeout_secs = Number(form.get("second_leg_timeout_secs"));
          config.include_elections = form.get("include_elections") === "on";
          config.all_binary = form.get("all_binary") === "on";
          config.max_open_orders = Number(form.get("max_open_orders") || 0);
          config.max_concurrent_markets = Number(form.get("max_concurrent_markets") || 0);
          void act(`/api/v1/gdsm/${id}`, { config });
        }}
      >
        {(
          [
            ["reserve_ratio", "Reserve ratio"],
            ["max_deployed_usd", "Max deployed"],
            ["min_clip_usd", "Min clip"],
            ["max_clip_usd", "Max clip"],
            ["max_pair_cost", "Max pair cost"],
            ["min_net_edge", "Min net edge"],
            ["max_unpaired_per_market_usd", "Max unpaired / market"],
            ["max_unpaired_total_usd", "Max unpaired total"],
            ["max_event_group_unpaired_usd", "Max unpaired / event"],
            ["min_liquidity_usd", "Min liquidity"],
            ["min_depth_usd", "Min depth"],
            ["max_spread", "Max spread"],
            ["max_volatility", "Max volatility"],
            ["event_jump", "Event jump"],
            ["trend_volatility", "Trend volatility"],
            ["merge_fee_per_share", "Merge fee / share"],
            ["max_daily_loss_usd", "Max daily loss"],
          ] as const
        ).map(([key, label]) => (
          <label key={key}>
            {label}
            <input name={key} defaultValue={String(s.config[key] ?? "")} />
          </label>
        ))}
        <label>Horizon min days<input name="horizon_min_days" defaultValue={String(s.config.horizon_min_days ?? "")} /></label>
        <label>Horizon max days<input name="horizon_max_days" defaultValue={String(s.config.horizon_max_days ?? "")} /></label>
        <label>Fee bps<input name="fee_bps" defaultValue={String(s.config.fee_bps ?? 0)} /></label>
        <label>Capital cost bps<input name="capital_cost_bps" defaultValue={String(s.config.capital_cost_bps ?? 0)} /></label>
        <label>Second-leg timeout seconds<input name="second_leg_timeout_secs" defaultValue={String(s.config.second_leg_timeout_secs ?? "")} /></label>
        <label>
          <input name="include_elections" type="checkbox" defaultChecked={Boolean(s.config.include_elections)} /> Include elections
        </label>
        <label>
          <input name="all_binary" type="checkbox" defaultChecked={Boolean(s.config.all_binary)} /> Any binary market
        </label>
        <label>Max open orders<input name="max_open_orders" defaultValue={String(s.config.max_open_orders ?? 0)} /></label>
        <label>Max concurrent markets<input name="max_concurrent_markets" defaultValue={String(s.config.max_concurrent_markets ?? 0)} /></label>
        <button type="submit">Save limits</button>
      </form>

      <h2>Mode comparison</h2>
      <p className="muted">
        Paste the same snapshot frames for all three modes. The server replays Simultaneous, Sequential, and Hybrid on that tape with the conservative fill model. An empty tape is rejected.
      </p>
      <textarea value={frames} onChange={(e) => setFrames(e.target.value)} rows={6} placeholder='[[{"condition_id":"..."}]]' />
      <button
        type="button"
        onClick={async () => {
          setMessage("");
          try {
            const parsed = JSON.parse(frames) as unknown;
            const result = await client.request<CompareResult>("/api/v1/gdsm/compare", {
              method: "POST",
              body: JSON.stringify({ bankroll_usd: s.bankroll_usd, config: s.config, frames: parsed }),
            });
            setComparison(result);
          } catch (err) {
            setMessage(err instanceof Error ? err.message : "compare failed");
          }
        }}
      >
        Compare three modes
      </button>
      {comparison && (
        <div>
          <p>{comparison.note}</p>
          {comparison.modes.map((row) => (
            <div key={row.mode}>
              {row.mode}: realized {row.realized_pnl} · equity {row.equity} · merges {row.merges} · fills {row.fills} · unpaired {row.unpaired} · drawdown {row.max_drawdown}
            </div>
          ))}
        </div>
      )}

      <h2>Journal</h2>
      {data.journal.slice(0, 30).map((row, i) => (
        <div key={i}>{row.kind} · {row.at}</div>
      ))}
      <p className="muted">
        Conservative mode fills only when a public trade prints strictly through the bid.
        A touch at the limit is not a fill. Optimistic mode can take the touch and marks that fill estimated.
        Historical compare needs a tape posted to /api/v1/gdsm/compare. This page does not invent one.
      </p>
    </section>
  );
}
