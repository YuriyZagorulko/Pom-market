"use client";

import Link from "next/link";
import { FormEvent, useCallback, useEffect, useMemo, useState } from "react";

export type HistoricalClient = {
  request<T>(path: string, init?: { method?: string; body?: string }): Promise<T>;
};

type AuditRow = {
  id: string;
  action: string;
  condition_id?: string | null;
  created_at: string;
  detail?: Record<string, unknown>;
};

type Market = {
  id?: string | null;
  condition_id: string;
  question?: string | null;
  market_slug?: string | null;
  yes_token_id: string;
  no_token_id?: string | null;
  recording_status: string;
  connection_status: string;
  first_ms?: number | null;
  last_ms?: number | null;
  duration_ms?: number | null;
  events: number;
  bytes: number;
  segments: number;
  gaps: number;
  l2_ready: boolean;
  backtest_ready: boolean;
  backtest_blockers?: string[];
  data_quality: string;
  record_enabled: boolean;
  end_ts_sec?: number | null;
  sources?: string[];
  subscription_active?: boolean;
  historical_recording_requested?: boolean;
  flags?: Record<string, boolean>;
};

type Status = {
  capture_enabled: boolean;
  connection_status: string;
  capture_service_warning?: boolean;
  capture_service_warning_note?: string;
  subscribed_tokens?: number;
  parquet_bytes?: number;
};

type Storage = {
  capture_dir?: string;
  archive_bytes?: number;
  segment_count?: number;
  mount?: { mounted?: boolean; hdd_marker_present?: boolean; available?: boolean };
  warn_bytes?: number;
  limit_bytes?: number;
};

export function HistoricalDataApp({ mode, client }: { mode: "admin" | "user"; client: HistoricalClient }) {
  const isAdmin = mode === "admin";
  const [tab, setTab] = useState<"markets" | "storage" | "quality" | "audit">("markets");
  const [audit, setAudit] = useState<AuditRow[]>([]);
  const [status, setStatus] = useState<Status | null>(null);
  const [storage, setStorage] = useState<Storage | null>(null);
  const [markets, setMarkets] = useState<Market[]>([]);
  const [total, setTotal] = useState(0);
  const [q, setQ] = useState("");
  const [recordingFilter, setRecordingFilter] = useState("");
  const [backtestReady, setBacktestReady] = useState(false);
  const [offset, setOffset] = useState(0);
  const [message, setMessage] = useState("");
  const [importRef, setImportRef] = useState("");
  const [form, setForm] = useState({ condition_id: "", yes_token_id: "", no_token_id: "", question: "" });

  const load = useCallback(async () => {
    setMessage("");
    try {
      const params = new URLSearchParams();
      if (q.trim()) params.set("q", q.trim());
      if (recordingFilter) params.set("recording", recordingFilter);
      if (backtestReady) params.set("backtest_ready", "true");
      params.set("limit", "50");
      params.set("offset", String(offset));
      const [st, list] = await Promise.all([
        client.request<Status>("/api/v1/historical-data/status"),
        client.request<{ items: Market[]; total: number }>(`/api/v1/historical-data/markets?${params}`),
      ]);
      setStatus(st);
      setMarkets(list.items || []);
      setTotal(list.total || 0);
      if (isAdmin && tab === "storage") {
        setStorage(await client.request<Storage>("/api/v1/historical-data/storage"));
      }
      if (tab === "quality") {
        await client.request("/api/v1/historical-data/quality?refresh=true");
      }
      if (isAdmin && tab === "audit") {
        const rows = await client.request<{ items: AuditRow[] }>("/api/v1/historical-data/audit?limit=100");
        setAudit(rows.items || []);
      }
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }, [backtestReady, client, isAdmin, offset, q, recordingFilter, tab]);

  useEffect(() => {
    void load();
  }, [load]);

  async function toggleCapture() {
    if (!status) return;
    await client.request("/api/v1/historical-data/capture", {
      method: "POST",
      body: JSON.stringify({ enabled: !status.capture_enabled }),
    });
    await load();
  }

  async function addMarket(event: FormEvent) {
    event.preventDefault();
    await client.request("/api/v1/historical-data/markets", {
      method: "POST",
      body: JSON.stringify({ ...form, no_token_id: form.no_token_id || null }),
    });
    setForm({ condition_id: "", yes_token_id: "", no_token_id: "", question: "" });
    await load();
  }

  async function importMarket() {
    await client.request("/api/v1/historical-data/import", {
      method: "POST",
      body: JSON.stringify({ reference: importRef }),
    });
    setImportRef("");
    await load();
  }

  async function setMarketRecording(row: Market, enabled: boolean) {
    await client.request(`/api/v1/historical-data/markets/${encodeURIComponent(row.condition_id)}/recording`, {
      method: "POST",
      body: JSON.stringify({ id: row.id, record_enabled: enabled }),
    });
    await load();
  }

  async function removeMarket(row: Market) {
    if (!row.id) {
      setMessage("Only watchlist markets can be removed from the catalog. Strategy subscriptions stay active.");
      return;
    }
    await client.request(`/api/v1/historical-data/markets/${encodeURIComponent(row.condition_id)}`, {
      method: "DELETE",
      body: JSON.stringify({ id: row.id, condition_id: row.condition_id, yes_token_id: row.yes_token_id }),
    });
    await load();
  }

  const pageLabel = useMemo(() => {
    const end = Math.min(offset + 50, total);
    return `${offset + 1}–${end} of ${total}`;
  }, [offset, total]);

  return (
    <section>
      <h1>Historical Market Data</h1>
      <nav className="filters" aria-label="Historical data sections">
        <button type="button" className={tab === "markets" ? "active" : "ghost"} onClick={() => setTab("markets")}>
          Markets
        </button>
        <button type="button" className={tab === "storage" ? "active" : "ghost"} onClick={() => setTab("storage")}>
          Storage
        </button>
        <button type="button" className={tab === "quality" ? "active" : "ghost"} onClick={() => setTab("quality")}>
          Quality
        </button>
        {isAdmin ? (
          <button type="button" className={tab === "audit" ? "active" : "ghost"} onClick={() => setTab("audit")}>
            Audit
          </button>
        ) : null}
      </nav>
      {status ? (
        <article className="panel">
          <p>
            Global capture {status.capture_enabled ? "on" : "off"}. Connection {status.connection_status}. Active tokens{" "}
            {status.subscribed_tokens ?? 0}. Parquet {status.parquet_bytes ?? 0} bytes.
          </p>
          {status.capture_service_warning ? <p className="warn">{status.capture_service_warning_note}</p> : null}
          {isAdmin ? (
            <button type="button" onClick={() => void toggleCapture()}>
              {status.capture_enabled ? "Disable capture" : "Enable capture"}
            </button>
          ) : (
            <p className="muted">Recording is managed by administrators.</p>
          )}
        </article>
      ) : null}
      {tab === "quality" ? (
        <p>
          Open the full <Link href="/historical-data/quality">Data Quality</Link> table.
        </p>
      ) : null}
      {tab === "storage" && storage ? (
        <article className="panel">
          <p>Path {storage.capture_dir}. Archive {storage.archive_bytes ?? 0} bytes across {storage.segment_count ?? 0} indexed segments.</p>
          <p>
            HDD mounted {storage.mount?.mounted ? "yes" : "no"}. Marker {storage.mount?.hdd_marker_present ? "present" : "missing"}. Limits warn{" "}
            {storage.warn_bytes} / stop {storage.limit_bytes}.
          </p>
        </article>
      ) : null}
      {tab === "markets" ? (
        <>
          {isAdmin ? (
            <article className="panel form-grid">
              <h2>Add market</h2>
              <form onSubmit={addMarket} className="form-grid">
                <input placeholder="Condition ID" value={form.condition_id} onChange={(e) => setForm({ ...form, condition_id: e.target.value })} required />
                <input placeholder="YES token" value={form.yes_token_id} onChange={(e) => setForm({ ...form, yes_token_id: e.target.value })} required />
                <input placeholder="NO token" value={form.no_token_id} onChange={(e) => setForm({ ...form, no_token_id: e.target.value })} />
                <input placeholder="Name" value={form.question} onChange={(e) => setForm({ ...form, question: e.target.value })} />
                <button type="submit">Add market</button>
              </form>
              <div className="form-grid">
                <input placeholder="Polymarket URL or slug" value={importRef} onChange={(e) => setImportRef(e.target.value)} />
                <button type="button" onClick={() => void importMarket()}>
                  Import
                </button>
              </div>
            </article>
          ) : null}
          <div className="filter-toolbar">
            <input placeholder="Search name, slug, condition" value={q} onChange={(e) => { setQ(e.target.value); setOffset(0); }} />
            <select value={recordingFilter} onChange={(e) => { setRecordingFilter(e.target.value); setOffset(0); }}>
              <option value="">Any recording</option>
              <option value="recording">Recording</option>
              <option value="enabled">Enabled</option>
              <option value="disabled">Disabled</option>
            </select>
            <label>
              <input type="checkbox" checked={backtestReady} onChange={(e) => { setBacktestReady(e.target.checked); setOffset(0); }} /> Ready for backtest
            </label>
            <button type="button" className="ghost" onClick={() => void load()}>
              Refresh
            </button>
          </div>
          {message ? <p className="warn">{message}</p> : null}
          <table>
            <thead>
              <tr>
                <th>Market</th>
                <th>Condition</th>
                <th>Sources</th>
                <th>Recording</th>
                <th>Subscribed</th>
                <th>Span</th>
                <th>Events</th>
                <th>Segments</th>
                <th>Gaps</th>
                <th>L2</th>
                <th>Backtest</th>
                {isAdmin ? <th /> : null}
              </tr>
            </thead>
            <tbody>
              {markets.map((row) => (
                <tr key={row.id}>
                  <td>
                    <Link href={`/historical-data/market?condition=${encodeURIComponent(row.condition_id)}`}>
                      {row.question || row.market_slug || "Untitled"}
                    </Link>
                  </td>
                  <td title={row.condition_id}>{row.condition_id.slice(0, 10)}…</td>
                  <td>{(row.sources || []).join(", ") || "—"}</td>
                  <td>{row.recording_status}</td>
                  <td>{row.subscription_active ? "yes" : "no"}</td>
                  <td>
                    {row.first_ms ? new Date(row.first_ms).toISOString().slice(0, 10) : "—"} –{" "}
                    {row.last_ms ? new Date(row.last_ms).toISOString().slice(0, 10) : "—"}
                  </td>
                  <td>{row.events}</td>
                  <td>{row.segments}</td>
                  <td>{row.gaps}</td>
                  <td>{row.l2_ready ? "ready" : "no"}</td>
                  <td title={(row.backtest_blockers || []).join("; ")}>{row.backtest_ready ? "yes" : "no"}</td>
                  {isAdmin ? (
                    <td className="filters">
                      <button type="button" className="ghost" disabled={!row.id} onClick={() => void setMarketRecording(row, !row.record_enabled)}>
                        {row.record_enabled ? "Pause" : "Enable"}
                      </button>
                      <button type="button" className="ghost" onClick={() => void removeMarket(row)}>
                        Remove
                      </button>
                    </td>
                  ) : null}
                </tr>
              ))}
            </tbody>
          </table>
          <div className="filters">
            <button type="button" className="ghost" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - 50))}>
              Previous
            </button>
            <span>{pageLabel}</span>
            <button type="button" className="ghost" disabled={offset + 50 >= total} onClick={() => setOffset(offset + 50)}>
              Next
            </button>
          </div>
        </>
      ) : null}
      {tab === "audit" && isAdmin ? (
        <table>
          <thead>
            <tr>
              <th>When</th>
              <th>Action</th>
              <th>Condition</th>
              <th>Detail</th>
            </tr>
          </thead>
          <tbody>
            {audit.map((row) => (
              <tr key={row.id}>
                <td>{row.created_at}</td>
                <td>{row.action}</td>
                <td>{row.condition_id || "—"}</td>
                <td><code>{JSON.stringify(row.detail || {})}</code></td>
              </tr>
            ))}
          </tbody>
        </table>
      ) : null}
    </section>
  );
}