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
};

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
  useEffect(() => {
    client
      .request<Row[]>("/api/v1/admin/gdsm")
      .then(setRows)
      .catch((err) => setError(err instanceof Error ? err.message : "failed"));
  }, [client]);
  return (
    <section>
      <h1>GDSM</h1>
      <p className="muted">Read-only. These rows are not copy strategies. Stopping a user strategy stays on the user desk.</p>
      {error && <p className="error">{error}</p>}
      {!error && rows.length === 0 && <p>No GDSM strategies.</p>}
      {rows.map((row) => (
        <div key={row.id} className="card">
          <b>{row.name}</b>
          <div>{row.status} · {row.quote_mode} · {row.sim_mode}</div>
          <div className="muted">User {row.user_id}</div>
          <div>Bankroll {row.bankroll_usd} · available {row.available_cash_usd} · reserved {row.reserved_cash_usd} · invested {row.invested_capital_usd} · realized {row.realized_pnl_usd}</div>
        </div>
      ))}
    </section>
  );
}
