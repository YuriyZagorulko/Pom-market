"use client";

import { FormEvent, useState } from "react";
import { useResource } from "@/components/desk";
import { SimpleFieldLabel } from "@/components/simple-field-label";
import { useSession } from "@/lib/session";

type Run = {
  id: string;
  status: string;
  dataset: string;
  report?: {
    confidence?: string;
    net_pnl_ex_estimates?: string;
    fees_quality?: string;
    liquidity_rewards?: string;
    queue_model?: string;
    train_pnl?: string;
    holdout_pnl?: string;
    equity_curve?: string[];
  } | null;
  error?: string | null;
};

function EquityCurve({ points }: { points: string[] }) {
  const values = points.map((point) => Number(point)).filter((value) => Number.isFinite(value));
  if (values.length < 2) return <span>—</span>;
  const min = Math.min(...values);
  const max = Math.max(...values);
  const span = max - min || 1;
  const path = values
    .map((value, index) => {
      const x = (index / (values.length - 1)) * 120;
      const y = 28 - ((value - min) / span) * 24;
      return `${index === 0 ? "M" : "L"}${x.toFixed(1)} ${y.toFixed(1)}`;
    })
    .join(" ");
  return (
    <svg width="120" height="32" viewBox="0 0 120 32" aria-label="equity curve">
      <path d={path} fill="none" stroke="currentColor" strokeWidth="1.5" />
    </svg>
  );
}

export function CopyStrategyBacktestPanel({ showTitle = true }: { showTitle?: boolean }) {
  const { client } = useSession();
  const strategies = useResource<Array<{ id: string; display_name?: string; sizing_mode?: string }>>("/api/v1/strategies");
  const runs = useResource<Run[]>("/api/v1/backtests", { refreshMs: 4000 });
  const [strategyId, setStrategyId] = useState("");
  const [fromMs, setFromMs] = useState("0");
  const [toMs, setToMs] = useState("60000");
  const [capital, setCapital] = useState("10000");
  const [latency, setLatency] = useState("0");
  const [queue, setQueue] = useState("conservative");
  const [holdout, setHoldout] = useState("");
  const [preflight, setPreflight] = useState("");
  const [message, setMessage] = useState("");

  async function onPreflight(event: FormEvent) {
    event.preventDefault();
    setMessage("");
    try {
      const body = await client.request<Record<string, unknown>>("/api/v1/backtests/preflight", {
        method: "POST",
        body: JSON.stringify({ dataset: "sample", from_ms: Number(fromMs), to_ms: Number(toMs) }),
      });
      setPreflight(JSON.stringify(body));
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  async function onRun(event: FormEvent) {
    event.preventDefault();
    setMessage("");
    try {
      await client.request("/api/v1/backtests", {
        method: "POST",
        body: JSON.stringify({
          strategy_id: strategyId,
          dataset: "sample",
          from_ms: Number(fromMs),
          to_ms: Number(toMs),
          initial_capital: capital,
          latency_ms: Number(latency),
          queue_model: queue,
          holdout_start_ms: holdout ? Number(holdout) : null,
        }),
      });
      setMessage("Queued. This ledger is separate from Paper and Live.");
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  return (
    <section>
      {showTitle ? <h2 style={{ marginTop: 0 }}>Copy Strategy Backtest</h2> : null}
      <p className="warn" style={{ fontSize: 14 }}>
        Simulated orders stay in the backtest ledger. They do not change Paper or Live positions. The public sample
        uses a synthetic clock, not a downloaded exchange archive. A price touch is not a fill. Rewards are unavailable
        unless a historical snapshot is present.
      </p>
      <form className="panel form-grid" onSubmit={onRun} style={{ maxWidth: 960 }}>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-strategy">Strategy</SimpleFieldLabel>
          <select id="bt-strategy" value={strategyId} onChange={(e) => setStrategyId(e.target.value)} required>
            <option value="">Select</option>
            {(strategies.data ?? []).map((row) => (
              <option key={row.id} value={row.id}>
                {row.display_name || row.id} · {row.sizing_mode}
              </option>
            ))}
          </select>
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-from">From ms</SimpleFieldLabel>
          <input id="bt-from" value={fromMs} onChange={(e) => setFromMs(e.target.value)} inputMode="numeric" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-to">To ms</SimpleFieldLabel>
          <input id="bt-to" value={toMs} onChange={(e) => setToMs(e.target.value)} inputMode="numeric" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-capital">Initial capital</SimpleFieldLabel>
          <input id="bt-capital" value={capital} onChange={(e) => setCapital(e.target.value)} inputMode="decimal" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-latency">Latency ms</SimpleFieldLabel>
          <input id="bt-latency" value={latency} onChange={(e) => setLatency(e.target.value)} inputMode="numeric" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-queue">Queue model</SimpleFieldLabel>
          <select id="bt-queue" value={queue} onChange={(e) => setQueue(e.target.value)}>
            <option value="conservative">Conservative</option>
            <option value="probabilistic">Probabilistic</option>
            <option value="optimistic">Optimistic</option>
          </select>
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="bt-holdout" optional>
            Holdout start ms
          </SimpleFieldLabel>
          <input
            id="bt-holdout"
            value={holdout}
            onChange={(e) => setHoldout(e.target.value)}
            placeholder="optional"
          />
        </div>
        <div className="form-grid-actions">
          <button type="button" className="ghost" onClick={onPreflight}>
            Check coverage
          </button>
          <button type="submit">Queue backtest</button>
        </div>
      </form>
      {preflight ? <pre className="panel">{preflight}</pre> : null}
      {message ? <p>{message}</p> : null}
      <table>
        <thead>
          <tr>
            <th>Run</th>
            <th>Status</th>
            <th>Confidence</th>
            <th>Net ex estimates</th>
            <th>Fees</th>
            <th>Rewards</th>
            <th>Train / holdout</th>
            <th>Equity</th>
          </tr>
        </thead>
        <tbody>
          {(runs.data ?? []).map((run) => (
            <tr key={run.id}>
              <td>{run.id.slice(0, 8)}</td>
              <td>{run.status}</td>
              <td>{run.report?.confidence || run.error || "—"}</td>
              <td>{run.report?.net_pnl_ex_estimates || "—"}</td>
              <td>{run.report?.fees_quality || "—"}</td>
              <td>{run.report?.liquidity_rewards || "—"}</td>
              <td>
                {run.report?.train_pnl || "—"} / {run.report?.holdout_pnl || "—"}
              </td>
              <td>
                <EquityCurve points={run.report?.equity_curve ?? []} />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}
