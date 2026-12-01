"use client";

import Link from "next/link";
import { Suspense, useCallback, useState } from "react";
import { useSearchParams } from "next/navigation";
import { Desk, useResource } from "@/components/desk";

type Outcome = { name: string; token_id: string };

type Detail = {
  market: Record<string, unknown>;
  overview?: Record<string, unknown>;
  storage?: { used_bytes?: number; max_bytes?: number | null; fill_pct?: number; by_token?: unknown[] };
  events_by_kind?: Record<string, { rows?: number; note?: string }>;
  capture_progress?: Record<string, unknown>;
  quality_detail?: Record<string, unknown>;
  retention?: {
    max_storage_bytes?: number | null;
    retention_days?: number | null;
    retention_enabled?: boolean;
    history?: unknown[];
  };
  segments?: unknown[];
  gaps?: unknown[];
  stats_updated_at?: string;
};

function formatBytes(n: number) {
  if (n >= 1_073_741_824) return `${(n / 1_073_741_824).toFixed(2)} GB`;
  if (n >= 1_048_576) return `${(n / 1_048_576).toFixed(1)} MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${n} B`;
}

function parseGbInput(gb: string): number | null {
  const v = parseFloat(gb);
  if (Number.isNaN(v) || v <= 0) return null;
  return Math.round(v * 1_073_741_824);
}

function MarketDetailInner() {
  const params = useSearchParams();
  const condition = params.get("condition") || "";
  const detail = useResource<Detail>(condition ? `/api/v1/historical-data/markets/${encodeURIComponent(condition)}?refresh=true` : "", {
    enabled: condition.length > 0,
  });
  const market = detail.data?.market;
  const watchId = market?.id as string | undefined;
  const [maxGb, setMaxGb] = useState("");
  const [retentionDays, setRetentionDays] = useState("");
  const [retentionEnabled, setRetentionEnabled] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveMsg, setSaveMsg] = useState<string | null>(null);

  const syncForm = useCallback(() => {
    const r = detail.data?.retention;
    if (!r) return;
    setRetentionEnabled(Boolean(r.retention_enabled));
    setRetentionDays(r.retention_days != null ? String(r.retention_days) : "");
    setMaxGb(r.max_storage_bytes ? String((r.max_storage_bytes as number) / 1_073_741_824) : "");
  }, [detail.data?.retention]);

  if (detail.data?.retention && maxGb === "" && retentionDays === "" && !retentionEnabled) {
    syncForm();
  }

  async function saveRetention() {
    if (!watchId || !condition) return;
    setSaving(true);
    setSaveMsg(null);
    try {
      const body: Record<string, unknown> = {
        id: watchId,
        condition_id: condition,
        yes_token_id: market?.yes_token_id ?? "",
      };
      body.max_storage_bytes = maxGb.trim() ? parseGbInput(maxGb.trim()) : null;
      body.retention_days = retentionDays.trim() ? parseInt(retentionDays, 10) : null;
      body.retention_enabled = retentionEnabled;
      const res = await fetch(`/api/v1/historical-data/markets/${encodeURIComponent(condition)}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        credentials: "include",
        body: JSON.stringify(body),
      });
      if (!res.ok) throw new Error(await res.text());
      setSaveMsg("Saved. Retention applies on the next worker cycle (not on live soak data until APPLY=1).");
      await detail.reload();
    } catch (e) {
      setSaveMsg(e instanceof Error ? e.message : "Save failed");
    } finally {
      setSaving(false);
    }
  }

  const outcomes = (market?.outcomes as Outcome[] | undefined) || [];
  const storage = detail.data?.storage;
  const fill = storage?.fill_pct;

  return (
    <>
      <h1>{String(market?.question || "Market")}</h1>
      <p>
        <Link href="/historical-data">← Historical Market Data</Link>
      </p>
      {detail.error ? <p className="warn">{detail.error}</p> : null}
      {detail.data ? (
        <>
          <section className="panel">
            <h2>Overview</h2>
            <ul>
              <li>Condition: <code>{condition}</code></li>
              <li>Recording: {String(market?.recording_status)}</li>
              <li>Used: {formatBytes(Number(storage?.used_bytes ?? market?.bytes ?? 0))}</li>
              <li>Events / segments: {String(market?.events)} / {String(market?.segments)}</li>
              <li>
                History span:{" "}
                {market?.first_ms ? new Date(Number(market.first_ms)).toISOString() : "—"} –{" "}
                {market?.last_ms ? new Date(Number(market.last_ms)).toISOString() : "—"}
              </li>
              <li>Stats updated: {detail.data.stats_updated_at ? new Date(detail.data.stats_updated_at).toLocaleString() : "—"}</li>
            </ul>
          </section>

          <section className="panel">
            <h2>Storage & retention</h2>
            {fill != null && fill >= 80 ? (
              <p className="warn">Storage is at {fill.toFixed(1)}% of the configured limit.</p>
            ) : null}
            <p>
              Current: {formatBytes(Number(storage?.used_bytes ?? 0))}
              {storage?.max_bytes ? ` / limit ${formatBytes(storage.max_bytes)}` : " (no size limit)"}
            </p>
            <label>
              Max storage (GB, empty = unlimited){" "}
              <input type="text" value={maxGb} onChange={(e) => setMaxGb(e.target.value)} placeholder="e.g. 2" />
            </label>
            <label>
              Max age (days, empty = unlimited){" "}
              <input type="text" value={retentionDays} onChange={(e) => setRetentionDays(e.target.value)} placeholder="e.g. 90" />
            </label>
            <label>
              <input type="checkbox" checked={retentionEnabled} onChange={(e) => setRetentionEnabled(e.target.checked)} /> Automatic
              cleanup enabled
            </label>
            <p className="muted">
              Cleanup runs in the worker only when HISTORICAL_WATCHLIST_RETENTION_ENABLED=1 and
              HISTORICAL_WATCHLIST_RETENTION_APPLY=1. It does not run on API requests. Soak data is not purged by default.
            </p>
            <button type="button" disabled={saving} onClick={() => void saveRetention()}>
              Save retention settings
            </button>
            {saveMsg ? <p>{saveMsg}</p> : null}
          </section>

          <section className="panel">
            <h2>Events by kind (Parquet manifests)</h2>
            <table>
              <thead>
                <tr>
                  <th>Kind</th>
                  <th>Rows</th>
                </tr>
              </thead>
              <tbody>
                {detail.data.events_by_kind
                  ? Object.entries(detail.data.events_by_kind)
                      .filter(([k]) => !["total_rows", "note"].includes(k))
                      .map(([kind, row]) => (
                        <tr key={kind}>
                          <td>{kind}</td>
                          <td>{row?.rows ?? "—"}</td>
                        </tr>
                      ))
                  : null}
              </tbody>
            </table>
          </section>

          <section className="panel">
            <h2>Per-token storage</h2>
            <table>
              <thead>
                <tr>
                  <th>Outcome token</th>
                  <th>Segments</th>
                  <th>Rows</th>
                  <th>Bytes</th>
                </tr>
              </thead>
              <tbody>
                {(storage?.by_token || []).map((row) => {
                  const r = row as { token_id: string; segment_count: number; rows: number; bytes: number };
                  const name = outcomes.find((o) => o.token_id === r.token_id)?.name ?? "—";
                  return (
                    <tr key={r.token_id}>
                      <td>
                        {name} <code>{r.token_id.slice(0, 12)}…</code>
                      </td>
                      <td>{r.segment_count}</td>
                      <td>{r.rows}</td>
                      <td>{formatBytes(r.bytes)}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </section>

          <section className="panel">
            <h2>Outcomes</h2>
            <table>
              <thead>
                <tr>
                  <th>Name</th>
                  <th>Token</th>
                </tr>
              </thead>
              <tbody>
                {outcomes.map((o) => (
                  <tr key={o.token_id}>
                    <td>{o.name}</td>
                    <td>
                      <code>{o.token_id}</code>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </section>
        </>
      ) : null}
    </>
  );
}

export default function Page() {
  return (
    <Desk>
      <Suspense fallback={<p>Loading…</p>}>
        <MarketDetailInner />
      </Suspense>
    </Desk>
  );
}