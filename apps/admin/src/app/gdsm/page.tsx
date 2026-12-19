"use client";

import { useEffect, useState } from "react";
import { Desk } from "@/components/desk";
import { useSession } from "@/lib/session";

type Row = {
  id: string;
  user_id: string;
  name: string;
  status: string;
  quote_mode: string;
  sim_mode: string;
  bankroll_usd: string;
  available_cash_usd: string;
  reserved_cash_usd: string;
  invested_capital_usd: string;
  realized_pnl_usd: string;
  config: { maker_quoting?: Record<string, unknown> | null };
};

type MakerSummary = {
  slots: { limit: number; active: number; waiting: number; waiting_limit: number; positions: number; unpaired_usd: string };
  markets: Array<{
    condition_id: string;
    title: string;
    in_slot: boolean;
    waiting: boolean;
    paused_until: number | null;
    buy: { leg: string; code: string; chosen: string | null; standard: string | null; reason: string } | null;
    sell: { leg: string; code: string; chosen: string | null; standard: string | null; reason: string } | null;
    exit: { action: string; reason: string } | null;
  }>;
  execution: {
    decisions: Record<string, number>;
    protection: Record<string, number>;
    fills: { at_limit_after_queue: number; through_the_limit: number; mean_wait_secs: number | null };
  };
  performance: {
    realized_pnl: string;
    unrealized_pnl_mid: string | null;
    mtm_equity: string | null;
    turnover_usd: number;
    capital_turnover: number | null;
  };
  pnl_by_mechanism: Record<string, string>;
};

/** The strategy components that are on. A config without the block runs the defaults: all on. */
function makerSwitches(stored: Record<string, unknown> | null | undefined): string {
  const block: Record<string, unknown> = {
    adaptive_price: true,
    inventory_skew: true,
    adverse_selection: true,
    opportunity_scoring: true,
    complete_initial_entry: true,
    ...(stored ?? {}),
  };
  const on = [
    ["adaptive_price", "adaptive price"],
    ["inventory_skew", "inventory skew"],
    ["adverse_selection", "adverse-selection protection"],
    ["opportunity_scoring", "opportunity scoring"],
    ["complete_initial_entry", "first-purchase completion"],
  ]
    .filter(([key]) => Boolean(block[key]))
    .map(([, label]) => label);
  if (Number(block.waiting_max_markets ?? 0) > 0) on.push(`waiting inventory (${block.waiting_max_markets})`);
  return on.length > 0 ? on.join(", ") : "every component off";
}

export default function Page() {
  return (
    <Desk>
      <List />
    </Desk>
  );
}

function List() {
  const { client } = useSession();
  const [rows, setRows] = useState<Row[]>([]);
  const [error, setError] = useState("");
  const [maker, setMaker] = useState<Record<string, MakerSummary>>({});
  const loadMaker = (id: string) =>
    client
      .request<MakerSummary>(`/api/v1/admin/gdsm/${id}/maker`)
      .then((summary) => setMaker((current) => ({ ...current, [id]: summary })))
      .catch((err) => setError(err instanceof Error ? err.message : "failed"));
  useEffect(() => {
    client
      .request<Row[]>("/api/v1/admin/gdsm")
      .then(setRows)
      .catch((err) => setError(err instanceof Error ? err.message : "failed"));
  }, [client]);
  return (
    <section>
      <h1>GDSM</h1>
      <p className="muted">Read-only. These rows are not copy strategies. Stopping a user strategy and changing its settings stay on the user desk.</p>
      {error && <p className="error">{error}</p>}
      {!error && rows.length === 0 && <p>No GDSM strategies.</p>}
      {rows.map((row) => (
        <div key={row.id} className="card">
          <b>{row.name}</b>
          <div>{row.status} · {row.quote_mode} · {row.sim_mode}</div>
          <div className="muted">User {row.user_id}</div>
          <div>Bankroll {row.bankroll_usd} · available {row.available_cash_usd} · reserved {row.reserved_cash_usd} · invested {row.invested_capital_usd} · realized {row.realized_pnl_usd}</div>
          <div>Entry, quoting and exits: {makerSwitches(row.config?.maker_quoting)}</div>
          {row.config?.maker_quoting && (
            <details>
              <summary>Entry and quoting settings</summary>
              <pre>{JSON.stringify(row.config.maker_quoting, null, 2)}</pre>
            </details>
          )}
          <button type="button" onClick={() => loadMaker(row.id)}>
            {maker[row.id] ? "Refresh strategy diagnostics" : "Show strategy diagnostics"}
          </button>
          {maker[row.id] && <MakerPanel summary={maker[row.id]} />}
        </div>
      ))}
    </section>
  );
}

function MakerPanel({ summary }: { summary: MakerSummary }) {
  const d = summary.execution.decisions;
  const p = summary.pnl_by_mechanism;
  const wait = summary.execution.fills.mean_wait_secs;
  const perf = summary.performance;
  return (
    <div>
      <div>
        Realized {perf.realized_pnl} · unrealized {perf.unrealized_pnl_mid ?? "unavailable"} · MTM equity {perf.mtm_equity ?? "unavailable"} · turnover ${perf.turnover_usd.toFixed(2)}
        {perf.capital_turnover === null ? "" : ` (${perf.capital_turnover.toFixed(2)}× bankroll)`}
      </div>
      <div>
        Active slots {summary.slots.active} / {summary.slots.limit} · waiting inventory {summary.slots.waiting} / {summary.slots.waiting_limit} · open positions {summary.slots.positions} · unpaired {summary.slots.unpaired_usd}
      </div>
      <div>
        Result: MERGE {p.merge} · profitable SELL {p.profit_sell} · resolution and other {p.settlement_and_other} · realized {p.realized_total}
      </div>
      <div className="muted">
        Bids: {d.buy_standard ?? 0} at the best bid · {d.buy_adaptive ?? 0} adaptive · {d.buy_uncertain ?? 0} at the best bid for lack of prints · {d.buy_refused_expected_value ?? 0} refused on expected value · {d.buy_refused_adverse_selection ?? 0} refused on adverse selection. Asks: {d.sell_standard ?? 0} standard · {d.sell_adaptive ?? 0} adaptive.
        Fills: {summary.execution.fills.at_limit_after_queue} at the limit · {summary.execution.fills.through_the_limit} through it · mean wait {wait === null ? "—" : `${(wait / 60).toFixed(1)} min`}.
        Pauses {summary.execution.protection.adverse_pauses ?? 0} · bids withdrawn {summary.execution.protection.adverse_cancels ?? 0}.
      </div>
      {summary.markets.map((m) => (
        <div key={m.condition_id} className="muted">
          {m.title || m.condition_id} · {m.waiting ? "waiting inventory" : m.in_slot ? "active slot" : "watched"}
          {m.paused_until ? " · entries paused" : ""}
          {m.buy ? ` · BUY ${m.buy.leg}: ${m.buy.code}${m.buy.chosen ? ` at ${m.buy.chosen}` : ""} — ${m.buy.reason}` : ""}
          {m.sell ? ` · SELL ${m.sell.leg}: ${m.sell.code}${m.sell.chosen ? ` at ${m.sell.chosen}` : ""}` : ""}
          {m.exit ? ` · exit ${m.exit.action}: ${m.exit.reason}` : ""}
        </div>
      ))}
    </div>
  );
}
