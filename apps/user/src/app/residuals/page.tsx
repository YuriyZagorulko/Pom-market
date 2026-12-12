"use client";

import Link from "next/link";
import { useEffect, useState } from "react";
import { Desk, useResource } from "@/components/desk";
import {
  RESIDUAL_STATUSES,
  type ResidualFilters,
  type ResidualRow,
  ageLabel,
  num,
  residualQuery,
  signClass,
  usd,
} from "@/lib/trading-lifecycle";

export default function ResidualsPage() {
  return (
    <Desk>
      <Residuals />
    </Desk>
  );
}

type ListResponse = { residuals: ResidualRow[]; count: number; total_invested_usd: string };

function Residuals() {
  const [filters, setFilters] = useState<ResidualFilters>({ status: "active", sort: "risk" });
  const [draft, setDraft] = useState<ResidualFilters>({ status: "active", sort: "risk" });
  const accounts = useResource<Array<{ id: string; name: string }>>("/api/v1/accounts");

  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const account = params.get("account_id");
    if (account) {
      setFilters((f) => ({ ...f, account_id: account }));
      setDraft((f) => ({ ...f, account_id: account }));
    }
  }, []);

  const list = useResource<ListResponse>(`/api/v1/residuals${residualQuery(filters)}`, { refreshMs: 15000 });
  const set = (k: keyof ResidualFilters) => (e: { target: { value: string } }) => setDraft((d) => ({ ...d, [k]: e.target.value }));

  return (
    <section style={{ display: "grid", gap: 12 }}>
      <div className="row">
        <h1 style={{ margin: 0 }}>Manual residuals</h1>
        <Link href="/control-center">Trading Control Center →</Link>
      </div>
      <p className="muted" style={{ margin: 0 }}>
        Positions the strategy no longer manages on its own (residual phases, incomplete HARD CLOSE). Sorted by risk. History is never deleted.
      </p>
      <form
        className="filters"
        onSubmit={(e) => {
          e.preventDefault();
          setFilters(draft);
        }}
      >
        <label>
          Account
          <select value={draft.account_id ?? ""} onChange={set("account_id")} aria-label="Account filter">
            <option value="">All</option>
            {accounts.data?.map((a) => <option key={a.id} value={a.id}>{a.name}</option>)}
          </select>
        </label>
        <label>
          Strategy id
          <input value={draft.strategy_id ?? ""} onChange={set("strategy_id")} placeholder="uuid" />
        </label>
        <label>
          Market
          <input value={draft.market ?? ""} onChange={set("market")} placeholder="title or condition id" />
        </label>
        <label>
          Status
          <select value={draft.status ?? "active"} onChange={set("status")} aria-label="Status filter">
            <option value="active">Active (not resolved)</option>
            <option value="all">All</option>
            {RESIDUAL_STATUSES.map((s) => <option key={s} value={s}>{s.replace(/_/g, " ")}</option>)}
          </select>
        </label>
        <label>
          Min exposure $
          <input value={draft.min_exposure_usd ?? ""} onChange={set("min_exposure_usd")} inputMode="decimal" />
        </label>
        <label>
          Min age (h)
          <input value={draft.min_age_hours ?? ""} onChange={set("min_age_hours")} inputMode="numeric" />
        </label>
        <label>
          Max age (h)
          <input value={draft.max_age_hours ?? ""} onChange={set("max_age_hours")} inputMode="numeric" />
        </label>
        <label>
          Liquidity
          <select value={draft.liquidity ?? ""} onChange={set("liquidity")} aria-label="Liquidity filter">
            <option value="">Any</option>
            <option value="none">No bid</option>
            <option value="thin">Thin</option>
            <option value="ok">OK</option>
          </select>
        </label>
        <label>
          Sort
          <select value={draft.sort ?? "risk"} onChange={set("sort")} aria-label="Sort">
            <option value="risk">Risk</option>
            <option value="age">Age</option>
            <option value="pnl">P&L</option>
          </select>
        </label>
        <button type="submit">Apply</button>
      </form>
      {list.error && <p className="error">{list.error}</p>}
      {list.loading && !list.data && <p className="muted">Loading…</p>}
      {list.data && (
        <>
          <p style={{ margin: 0 }}>
            {list.data.count} residuals · invested {usd(list.data.total_invested_usd)}
          </p>
          {list.data.count === 0 ? (
            <p className="muted">No residuals match these filters.</p>
          ) : (
            <table className="data-table">
              <thead>
                <tr>
                  <th>Status</th><th>Market</th><th>Strategy · account</th><th>YES / NO</th><th>Invested</th>
                  <th>Mark</th><th>Executable</th><th>Unrealized</th><th>Liquidity</th><th>Age</th><th>Orders</th><th>Reason</th>
                </tr>
              </thead>
              <tbody>
                {list.data.residuals.map((r) => (
                  <tr key={r.id} data-testid="residual-row">
                    <td><span className={r.status === "needs_attention" ? "error" : r.status === "resolved" ? "ok" : ""}>{r.status.replace(/_/g, " ")}</span></td>
                    <td><Link href={`/residuals/${r.id}`}>{r.market_title ?? r.condition_id}</Link></td>
                    <td>{r.strategy_name} · {r.account_name}</td>
                    <td>{num(r.yes_shares)} / {num(r.no_shares)}</td>
                    <td>{usd(r.invested_usd)}</td>
                    <td>{usd(r.estimated_value_usd)}</td>
                    <td>{usd(r.executable_value_usd)}</td>
                    <td className={signClass(r.unrealized_pnl_usd)}>{usd(r.unrealized_pnl_usd)}</td>
                    <td className={r.liquidity === "none" ? "error" : r.liquidity === "thin" ? "warn" : "ok"}>{r.liquidity}</td>
                    <td>{ageLabel(Date.now() - r.age_secs * 1000, Date.now())}</td>
                    <td>{r.live_orders}</td>
                    <td className="muted" style={{ fontSize: 12 }}>{r.reason}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </>
      )}
    </section>
  );
}
