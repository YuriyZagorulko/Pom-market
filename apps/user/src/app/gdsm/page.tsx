"use client";

import Link from "next/link";
import { FormEvent, useState } from "react";
import { Desk, useResource } from "@/components/desk";
import { SimpleFieldLabel } from "@/components/simple-field-label";
import { useSession } from "@/lib/session";
import { creationDefaultRows } from "@/lib/gdsm-settings";

type Row = {
  id: string;
  name: string;
  status: string;
  quote_mode: string;
  sim_mode: string;
  bankroll_usd: string;
  realized_pnl_usd: string;
  available_cash_usd: string;
};

type ArchivedRow = {
  id: string;
  name: string;
  status: string;
  bankroll_usd: string;
  invested_capital_usd: string;
  realized_pnl_usd: string;
  deleted_at: string;
};

type Account = { id: string; name: string; account_type?: string };

export default function Page() {
  return (
    <Desk>
      <List />
    </Desk>
  );
}

function List() {
  const { data, error, reload } = useResource<Row[]>("/api/v1/gdsm");
  const archived = useResource<ArchivedRow[]>("/api/v1/gdsm/archived");
  const accounts = useResource<Account[]>("/api/v1/accounts");
  // What a strategy created here starts with (paper_strategy_defaults on the server).
  const profile = useResource<Record<string, unknown>>("/api/v1/gdsm/profile");
  const { client } = useSession();
  const [name, setName] = useState("Geopolitical Dual-Sided + Merge");
  const [accountId, setAccountId] = useState("");
  const [quoteMode, setQuoteMode] = useState("hybrid");
  const [simMode, setSimMode] = useState("conservative");
  const [bankroll, setBankroll] = useState("10000");
  const [message, setMessage] = useState("");

  async function create(event: FormEvent) {
    event.preventDefault();
    setMessage("");
    try {
      const created = await client.request<{ id: string }>("/api/v1/gdsm", {
        method: "POST",
        body: JSON.stringify({
          trading_account_id: accountId,
          name,
          quote_mode: quoteMode,
          sim_mode: simMode,
          bankroll_usd: bankroll,
        }),
      });
      setMessage(`Created ${created.id}`);
      reload();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : "create failed");
    }
  }

  const paperAccounts = (accounts.data ?? []).filter((a) => a.account_type === "paper");
  return (
    <section>
      <h1>Dual-Sided + Merge</h1>
      <p className="muted">
        Independent of Copy Trading. Paper profile starts at $10,000. The scanner can stay on
        geopolitics or accept any binary market. Live orders are not sent.
      </p>
      {error && <p className="error">{error}</p>}
      <div className="grid">
        {(data ?? []).map((row) => (
          <Link key={row.id} href={`/gdsm/${row.id}`} className="card">
            <b>{row.name}</b>
            <div>{row.status} · {row.quote_mode} · {row.sim_mode}</div>
            <div className="muted">Bankroll {row.bankroll_usd} · realized {row.realized_pnl_usd}</div>
          </Link>
        ))}
      </div>
      <h2>Archived strategies</h2>
      <p className="muted">
        Archived strategies no longer trade or scan markets. Inventory, invested capital, and history are kept for review (read-only).
      </p>
      {archived.error && <p className="error">{archived.error}</p>}
      {!archived.data?.length && <p className="muted">No archived strategies.</p>}
      <div className="grid">
        {(archived.data ?? []).map((row) => (
          <Link key={row.id} href={`/gdsm/${row.id}?archived=1`} className="card">
            <b>{row.name}</b>
            <div>archived · was {row.status}</div>
            <div className="muted">
              Invested {row.invested_capital_usd} · realized {row.realized_pnl_usd} · archived{" "}
              {new Date(row.deleted_at).toLocaleString()}
            </div>
          </Link>
        ))}
      </div>
      <h2>New strategy</h2>
      <form onSubmit={create} className="panel form-grid" style={{ maxWidth: 960 }}>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="gdsm-name">Name</SimpleFieldLabel>
          <input id="gdsm-name" value={name} onChange={(e) => setName(e.target.value)} />
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="gdsm-account">Paper account</SimpleFieldLabel>
          <select id="gdsm-account" value={accountId} onChange={(e) => setAccountId(e.target.value)} required>
            <option value="">Select</option>
            {paperAccounts.map((a) => (
              <option key={a.id} value={a.id}>
                {a.name}
              </option>
            ))}
          </select>
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="gdsm-mode">Mode</SimpleFieldLabel>
          <select id="gdsm-mode" value={quoteMode} onChange={(e) => setQuoteMode(e.target.value)}>
            <option value="simultaneous">Simultaneous</option>
            <option value="sequential">Sequential</option>
            <option value="asymmetric">Asymmetric</option>
            <option value="hybrid">Hybrid</option>
          </select>
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="gdsm-fill-model">Fill model</SimpleFieldLabel>
          <select id="gdsm-fill-model" value={simMode} onChange={(e) => setSimMode(e.target.value)}>
            <option value="conservative">Conservative</option>
            <option value="optimistic">Optimistic</option>
          </select>
        </div>
        <div className="form-field">
          <SimpleFieldLabel htmlFor="gdsm-bankroll">Virtual bankroll</SimpleFieldLabel>
          <input id="gdsm-bankroll" value={bankroll} onChange={(e) => setBankroll(e.target.value)} inputMode="decimal" />
        </div>
        {profile.data && (
          <div className="form-field" style={{ gridColumn: "1 / -1" }}>
            <p className="muted">
              Starts with these settings (paper only). Market selection, scan pause and limits can be changed on the
              strategy page before it is started.
            </p>
            <ul className="gdsm-list">
              {creationDefaultRows(profile.data).map((row) => (
                <li key={row.label} className="gdsm-list-row">
                  <span>
                    <b>{row.label}:</b> {row.value}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        )}
        <div className="form-grid-actions">
          <button type="submit">Create GDSM</button>
        </div>
      </form>
      {message && <p>{message}</p>}
    </section>
  );
}
