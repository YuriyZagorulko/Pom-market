"use client";

import { FormEvent, useEffect, useMemo, useState } from "react";
import { useSearchParams } from "next/navigation";
import { SimpleFieldLabel } from "@/components/simple-field-label";
import { useSession } from "@/lib/session";

type TokenInfo = { books: number; trades: number; gaps: number };
type MarketInfo = {
  condition_id: string;
  events: number;
  segments: number;
  gaps: number;
  min_ts_ms?: number | null;
  max_ts_ms?: number | null;
  l2_ready: boolean;
  trades_present: boolean;
  manifest_ok: boolean;
  tokens: Record<string, TokenInfo>;
  providers: string[];
};
type Point = { ts: number; value: string };
type Report = {
  initial_capital: string;
  final_capital: string;
  net_pnl: string;
  roi: string;
  max_drawdown: string;
  orders: number;
  fills: number;
  partial_fills: number;
  rejected: number;
  merges: number;
  fees: string;
  realized_pnl: string;
  unrealized_pnl: string;
  equity_curve: Point[];
  drawdown_curve: Point[];
  cumulative_pnl: Point[];
  daily_pnl: { day: number; pnl: string }[];
  journal: { ts: number; notes: string[]; placed: string[]; fills: number; merges: number }[];
  open_inventory: { condition_id: string; yes_shares: string; no_shares: string; paired: string; residual_yes: string; residual_no: string }[];
  assumptions: string[];
  fingerprint: string;
  gaps: number;
};

export function GdsmHistoricalBacktestPanel({ showTitle = true }: { showTitle?: boolean }) {
  const { client } = useSession();
  const searchParams = useSearchParams();
  const linkedCondition = searchParams.get("condition") || "";
  const [catalog, setCatalog] = useState<MarketInfo[]>([]);
  const [catalogError, setCatalogError] = useState("");
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<Record<string, { yes: string; no: string }>>({});
  const [capital, setCapital] = useState("10000");
  const [fee, setFee] = useState("0");
  const [endTs, setEndTs] = useState("");
  const [fromMs, setFromMs] = useState("");
  const [toMs, setToMs] = useState("");
  const [message, setMessage] = useState("");
  const [report, setReport] = useState<Report | null>(null);
  const [compare, setCompare] = useState<Report | null>(null);
  const [status, setStatus] = useState("idle");
  const [saved, setSaved] = useState<{ id: string; status: string; fingerprint: string; report: Report | null }[]>([]);

  useEffect(() => {
    if (!linkedCondition) return;
    void loadCatalog(false).then(() => {
      setQuery(linkedCondition);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps -- load once per deep link
  }, [linkedCondition]);

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return catalog.filter((market) => !needle || market.condition_id.toLowerCase().includes(needle));
  }, [catalog, query]);

  async function loadCatalog(refresh: boolean) {
    setMessage("");
    const params = new URLSearchParams({ limit: "200", scope: "all" });
    if (refresh) params.set("refresh", "true");
    const body = await client.request<{
      items: Array<{
        condition_id: string;
        question?: string | null;
        yes_token_id: string;
        no_token_id?: string | null;
        events: number;
        segments: number;
        gaps: number;
        first_ms?: number | null;
        last_ms?: number | null;
        l2_ready: boolean;
        l2_yes?: boolean;
        l2_no?: boolean;
        backtest_ready?: boolean;
        backtest_blockers?: string[];
        end_ts_sec?: number | null;
      }>;
      error?: string;
    }>(`/api/v1/historical-data/markets?${params}`);
    setCatalog(
      (body.items ?? []).map((row) => {
        const no = row.no_token_id || "";
        const yes = row.yes_token_id;
        const tokens: Record<string, TokenInfo> = {};
        if (yes) tokens[yes] = { books: row.l2_yes ? 1 : 0, trades: 0, gaps: 0 };
        if (no) tokens[no] = { books: row.l2_no ? 1 : 0, trades: 0, gaps: 0 };
        return {
          condition_id: row.condition_id,
          events: row.events,
          segments: row.segments,
          gaps: row.gaps,
          min_ts_ms: row.first_ms,
          max_ts_ms: row.last_ms,
          l2_ready: row.l2_ready,
          trades_present: false,
          manifest_ok: true,
          tokens,
          providers: ["polymarket_clob/l2_capture"],
          title: row.question || row.condition_id,
          end_ts_sec: row.end_ts_sec,
          backtest_ready: row.backtest_ready,
          blockers: row.backtest_blockers,
          yes_token_id: yes,
          no_token_id: no,
        } as MarketInfo & {
          title?: string;
          end_ts_sec?: number | null;
          backtest_ready?: boolean;
          blockers?: string[];
          yes_token_id?: string;
          no_token_id?: string;
        };
      }),
    );
    setCatalogError(body.error ?? "");
  }

  function chooseAllReady() {
    const next: Record<string, { yes: string; no: string }> = {};
    for (const market of catalog.filter((item) => item.l2_ready)) {
      const meta = market as MarketInfo & { yes_token_id?: string; no_token_id?: string };
      next[market.condition_id] = {
        yes: meta.yes_token_id || selected[market.condition_id]?.yes || "",
        no: meta.no_token_id || selected[market.condition_id]?.no || "",
      };
    }
    setSelected(next);
    const first = catalog.find((item) => item.l2_ready) as (MarketInfo & { end_ts_sec?: number | null }) | undefined;
    if (first?.end_ts_sec) setEndTs(String(first.end_ts_sec));
  }

  function selectMarket(row: MarketInfo & { yes_token_id?: string; no_token_id?: string; end_ts_sec?: number | null }) {
    setSelected({
      ...selected,
      [row.condition_id]: {
        yes: row.yes_token_id || "",
        no: row.no_token_id || "",
      },
    });
    if (row.end_ts_sec) setEndTs(String(row.end_ts_sec));
    if (row.min_ts_ms) setFromMs(String(row.min_ts_ms));
    if (row.max_ts_ms) setToMs(String(row.max_ts_ms));
  }

  async function loadSaved() {
    setMessage("");
    const body = await client.request<{ id: string; status: string; fingerprint: string; report: Report | null }[] | { error?: string }>(
      "/api/v1/historical-backtests",
    );
    if (Array.isArray(body)) setSaved(body);
    else setMessage(body.error ?? "Saved runs are unavailable");
  }

  async function onDemo(event: FormEvent) {
    event.preventDefault();
    setStatus("running");
    setMessage("");
    try {
      const body = await client.request<{ report: Report }>("/api/v1/historical-backtests/demo", {
        method: "POST",
        body: JSON.stringify({ capital, fee_bps: Number(fee) }),
      });
      setReport(body.report);
      setStatus("completed");
    } catch (err) {
      setStatus("failed");
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  async function onCompare(event: FormEvent) {
    event.preventDefault();
    setMessage("");
    try {
      const body = await client.request<{ report: Report }>("/api/v1/historical-backtests/demo", {
        method: "POST",
        body: JSON.stringify({ capital, fee_bps: 100 }),
      });
      setCompare(body.report);
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  async function onArchive(event: FormEvent) {
    event.preventDefault();
    setStatus("running");
    setMessage("");
    const markets = Object.entries(selected).map(([condition_id, tokens]) => {
      const meta = catalog.find((row) => row.condition_id === condition_id) as (MarketInfo & { end_ts_sec?: number | null }) | undefined;
      return {
        condition_id,
        yes_token: tokens.yes,
        no_token: tokens.no,
        end_ts: Number(endTs || meta?.end_ts_sec || 0),
      };
    });
    if (markets.some((market) => !market.yes_token || !market.no_token || market.yes_token === market.no_token || !market.end_ts)) {
      setStatus("blocked");
      setMessage(
        "Pick markets from the shared catalog so YES, NO, and expiration are filled automatically. Missing metadata blocks archive runs.",
      );
      return;
    }
    const period = {
      from_ms: fromMs.trim() ? Number(fromMs) : undefined,
      to_ms: toMs.trim() ? Number(toMs) : undefined,
    };
    try {
      const gate = await client.request<{ ready: boolean; reasons: string[] }>("/api/v1/historical-backtests/preflight", {
        method: "POST",
        body: JSON.stringify({ markets, sources: ["polymarket_clob/l2_capture"], ...period }),
      });
      if (!gate.ready) {
        setStatus("blocked");
        setMessage(gate.reasons.join(" "));
        return;
      }
      const body = await client.request<{ report: Report }>("/api/v1/historical-backtests", {
        method: "POST",
        body: JSON.stringify({ capital, fee_bps: Number(fee), markets, sources: ["polymarket_clob/l2_capture"], ...period }),
      });
      setReport(body.report);
      setStatus("completed");
    } catch (err) {
      setStatus("failed");
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  return (
    <section>
      {showTitle ? <h2 style={{ marginTop: 0 }}>GDSM Historical Backtest</h2> : null}
      <p className="warn" style={{ fontSize: 14 }}>
        GDSM runs through the same paper step used by the live paper loop. Fills, merges, and inventory stay in this
        simulation. The archive files and the Paper ledger are not changed.
      </p>
      <form className="panel form-grid" onSubmit={onDemo} style={{ maxWidth: 960 }}>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="hb-strategy">Strategy</SimpleFieldLabel>
          <select id="hb-strategy" defaultValue="gdsm">
            <option value="gdsm">GDSM</option>
          </select>
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="hb-capital">Initial capital</SimpleFieldLabel>
          <input id="hb-capital" value={capital} onChange={(event) => setCapital(event.target.value)} inputMode="decimal" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="hb-fee">Fee bps</SimpleFieldLabel>
          <input id="hb-fee" value={fee} onChange={(event) => setFee(event.target.value)} inputMode="numeric" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="hb-end-ts">Expiration, unix seconds</SimpleFieldLabel>
          <input
            id="hb-end-ts"
            value={endTs}
            onChange={(event) => setEndTs(event.target.value)}
            placeholder="required for an archive run"
          />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="hb-from" optional>
            From, unix ms
          </SimpleFieldLabel>
          <input id="hb-from" value={fromMs} onChange={(event) => setFromMs(event.target.value)} placeholder="optional" />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="hb-to" optional>
            To, unix ms
          </SimpleFieldLabel>
          <input id="hb-to" value={toMs} onChange={(event) => setToMs(event.target.value)} placeholder="optional" />
        </div>
        <div className="form-grid-actions">
          <button type="submit">Run synthetic tape</button>
          <button type="button" className="ghost" onClick={onCompare}>
            Compare with 100 bps
          </button>
          <button type="button" className="ghost" onClick={() => loadCatalog(false)}>
            Load catalog
          </button>
          <button type="button" className="ghost" onClick={() => loadCatalog(true)}>
            Refresh catalog
          </button>
          <button type="button" className="ghost" onClick={() => void loadSaved()}>
            Saved runs
          </button>
        </div>
        <p>Status: {status}</p>
        {saved.length ? (
          <ul>
            {saved.map((row) => (
              <li key={row.id}>
                <button type="button" className="ghost" onClick={() => row.report && setReport(row.report)} disabled={!row.report}>
                  {row.status} {row.fingerprint.slice(0, 12)}
                </button>
              </li>
            ))}
          </ul>
        ) : null}
        {message ? <p className="warn">{message}</p> : null}
      </form>
      <section className="panel">
        <h2>Archive markets</h2>
        {catalogError ? <p className="warn">{catalogError}</p> : null}
        <label>
          Search
          <input value={query} onChange={(event) => setQuery(event.target.value)} placeholder="condition id" />
        </label>
        <p>Choose markets from the shared catalog. Token IDs and expiration come from admin metadata when available.</p>
        <button type="button" onClick={chooseAllReady}>
          Mark every market with both books
        </button>
        <table>
          <thead>
            <tr>
              <th>Market</th>
              <th>Span</th>
              <th>Events</th>
              <th>Gaps</th>
              <th>L2</th>
              <th>YES</th>
              <th>NO</th>
            </tr>
          </thead>
          <tbody>
            {visible.map((market) => {
              const tokens = Object.keys(market.tokens);
              const choice = selected[market.condition_id] ?? { yes: "", no: "" };
              return (
                <tr key={market.condition_id}>
                  <td>
                    <button type="button" className="ghost" onClick={() => selectMarket(market as MarketInfo & { yes_token_id?: string; no_token_id?: string; end_ts_sec?: number | null })}>
                      {(market as { title?: string }).title || market.condition_id}
                    </button>
                  </td>
                  <td>{market.min_ts_ms ?? "—"} – {market.max_ts_ms ?? "—"}</td>
                  <td>{market.events}</td>
                  <td>{market.gaps}</td>
                  <td>{market.l2_ready ? "ready" : "incomplete"}</td>
                  <td>
                    <select
                      value={choice.yes}
                      onChange={(event) => setSelected({ ...selected, [market.condition_id]: { ...choice, yes: event.target.value } })}
                    >
                      <option value="">Assign YES</option>
                      {tokens.map((token) => <option key={token}>{token}</option>)}
                    </select>
                  </td>
                  <td>
                    <select
                      value={choice.no}
                      onChange={(event) => setSelected({ ...selected, [market.condition_id]: { ...choice, no: event.target.value } })}
                    >
                      <option value="">Assign NO</option>
                      {tokens.map((token) => <option key={token}>{token}</option>)}
                    </select>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
        <form onSubmit={onArchive}>
          <button type="submit">Run selected markets</button>
        </form>
      </section>
      {report ? <Result title="Result" report={report} /> : null}
      {compare ? <Result title="Comparison, 100 bps" report={compare} /> : null}
    </section>
  );
}

function Result({ title, report }: { title: string; report: Report }) {
  return (
    <section className="panel">
      <h2>{title}</h2>
      <p>
        Capital {report.initial_capital} → {report.final_capital}. Net {report.net_pnl}. ROI {report.roi}. Drawdown{" "}
        {report.max_drawdown}. Fees {report.fees}. Fills {report.fills}. Partial {report.partial_fills}. Rejected{" "}
        {report.rejected}. Merges {report.merges}. Gaps {report.gaps}.
      </p>
      <p>Realized {report.realized_pnl}. Unrealized pair {report.unrealized_pnl}. Fingerprint {report.fingerprint}</p>
      <Chart label="Equity" points={report.equity_curve} />
      <Chart label="Drawdown" points={report.drawdown_curve} />
      <Chart label="Cumulative PnL" points={report.cumulative_pnl} />
      <Chart label="Daily PnL, UTC day" points={report.daily_pnl.map((row) => ({ ts: row.day, value: row.pnl }))} />
      <h3>Inventory</h3>
      <table>
        <thead>
          <tr><th>Market</th><th>YES</th><th>NO</th><th>Paired</th><th>Residual YES</th><th>Residual NO</th></tr>
        </thead>
        <tbody>
          {report.open_inventory.map((row) => (
            <tr key={row.condition_id}>
              <td>{row.condition_id}</td>
              <td>{row.yes_shares}</td>
              <td>{row.no_shares}</td>
              <td>{row.paired}</td>
              <td>{row.residual_yes}</td>
              <td>{row.residual_no}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <h3>Journal</h3>
      <table>
        <thead>
          <tr><th>Time</th><th>Placed</th><th>Fills</th><th>Merges</th><th>Notes</th></tr>
        </thead>
        <tbody>
          {report.journal.filter((row) => row.notes.length || row.placed.length || row.fills || row.merges).map((row) => (
            <tr key={row.ts}>
              <td>{row.ts}</td>
              <td>{row.placed.join(", ")}</td>
              <td>{row.fills}</td>
              <td>{row.merges}</td>
              <td>{row.notes.join("; ")}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <h3>Assumptions</h3>
      <ul>{report.assumptions.map((item) => <li key={item}>{item}</li>)}</ul>
    </section>
  );
}

function Chart({ label, points }: { label: string; points: Point[] }) {
  const values = points.map((point) => Number(point.value)).filter((value) => Number.isFinite(value));
  if (values.length < 2) return <p>{label}: not enough points</p>;
  const min = Math.min(...values);
  const max = Math.max(...values);
  const span = max - min || 1;
  const path = values
    .map((value, index) => {
      const x = (index / (values.length - 1)) * 280;
      const y = 70 - ((value - min) / span) * 60;
      return `${index === 0 ? "M" : "L"}${x.toFixed(1)} ${y.toFixed(1)}`;
    })
    .join(" ");
  return (
    <figure>
      <figcaption>{label}</figcaption>
      <svg width="280" height="80" viewBox="0 0 280 80" role="img" aria-label={label}>
        <path d={path} fill="none" stroke="currentColor" strokeWidth="1.5" />
      </svg>
    </figure>
  );
}
