"use client";

import { FormEvent, useState } from "react";
import { useSearchParams } from "next/navigation";
import { Desk, useResource } from "@/components/desk";
import { MarketDataNav } from "@/components/market-data-nav";
import { useSession } from "@/lib/session";

type Segment = { id: string; start_ms?: number | null; end_ms?: number | null; events: number; bytes: number; status: string; lifecycle: string };
type Detail = {
  market: { condition_id: string; question?: string | null; capture_enabled: boolean; kinds: string[]; retention_days?: number | null; auto_delete: boolean; events: number; bytes: number; snapshots: number; deltas: number; trades: number; gaps: number; segments: number; first_ms?: number | null; last_ms?: number | null };
  segments: Segment[];
  cleanup: { delete_bytes: number; repack_segments: number; note: string; items: Array<{ id: string; fate: string; bytes: number }> };
  metrics: { note: string };
  rollups?: Array<{ token_id: string; metric: string; quality: string; value?: string | null; bucket_ms: number; bucket_start_ms: number }>;
};

export default function Page() {
  return (
    <Desk>
      <Market />
    </Desk>
  );
}

function Market() {
  const params = useSearchParams();
  const condition = params.get("condition") || "";
  const { client } = useSession();
  const detail = useResource<Detail>(condition ? `/api/v1/market-data/markets/${encodeURIComponent(condition)}` : "", { enabled: condition.length > 0 });
  const history = useResource<Array<{ id: string; status: string; dry_run: boolean; planned_bytes: number; freed_bytes: number; created_at: string; actor?: string }>>("/api/v1/market-data/cleanup/history");
  const [message, setMessage] = useState("");
  const market = detail.data?.market;

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!market) return;
    const form = new FormData(event.currentTarget);
    const kinds = form.getAll("kinds").map(String);
    setMessage("");
    try {
      await client.request("/api/v1/market-data/markets", {
        method: "POST",
        body: JSON.stringify({
          condition_id: market.condition_id,
          question: market.question,
          capture_enabled: form.get("capture_enabled") === "on",
          kinds,
          retention_days: String(form.get("custom_days") || "").trim()
            ? Number(form.get("custom_days"))
            : form.get("retention") === "forever"
              ? null
              : Number(form.get("retention")),
          auto_delete: form.get("auto_delete") === "on",
        }),
      });
      setMessage("Settings saved. Recording still waits for the capture process.");
      detail.reload();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  async function dryRun() {
    setMessage("");
    try {
      const body = await client.request<{ note?: string; delete_bytes?: number }>( "/api/v1/market-data/cleanup", {
        method: "POST",
        body: JSON.stringify({ condition_id: condition, dry_run: true }),
      });
      setMessage(`${body.note || "Dry run"} Bytes that could be freed: ${body.delete_bytes ?? 0}.`);
      history.reload();
      detail.reload();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    }
  }

  return (
    <>
      <h1>{market?.question || "Market"}</h1>
      <MarketDataNav />
      {detail.error ? <p>{detail.error}</p> : null}
      {market ? (
        <>
          <p>Condition {market.condition_id}. Events {market.events}. Snapshots {market.snapshots}. Level updates {market.deltas}. Trades {market.trades}. Gaps {market.gaps}. Segments {market.segments}. Bytes {market.bytes}.</p>
          <p>{detail.data?.metrics.note}</p>
          <form onSubmit={save}>
            <label><input type="checkbox" name="capture_enabled" defaultChecked={market.capture_enabled} /> Request recording</label>
            {["book", "price_change", "last_trade_price", "best_bid_ask", "tick_size_change", "new_market", "market_resolved"].map((kind) => (
              <label key={kind}><input type="checkbox" name="kinds" value={kind} defaultChecked={market.kinds.includes(kind)} /> {kind}</label>
            ))}
            <label>
              Retention
              <select name="retention" defaultValue={market.retention_days == null ? "forever" : String(market.retention_days)}>
                <option value="forever">Keep</option>
                <option value="7">7 days</option>
                <option value="30">30 days</option>
                <option value="60">60 days</option>
                <option value="90">90 days</option>
                <option value="180">180 days</option>
              </select>
            </label>
            <label>Custom days <input name="custom_days" inputMode="numeric" placeholder="1–3650" /></label>
            <label><input type="checkbox" name="auto_delete" defaultChecked={market.auto_delete} /> Automatic deletion</label>
            <button type="submit">Save settings</button>
          </form>
          <p>{detail.data?.cleanup.note} Ready to free {detail.data?.cleanup.delete_bytes ?? 0} bytes. Segments that need repacking: {detail.data?.cleanup.repack_segments ?? 0}.</p>
          <button type="button" onClick={dryRun}>Dry run cleanup</button>
          <table>
            <thead><tr><th>Segment</th><th>Start</th><th>End</th><th>Events</th><th>Bytes</th><th>Status</th><th>Plan</th></tr></thead>
            <tbody>
              {(detail.data?.segments || []).map((segment) => {
                const fate = detail.data?.cleanup.items.find((item) => item.id === segment.id)?.fate || segment.lifecycle;
                return (
                  <tr key={segment.id}>
                    <td>{segment.id}</td>
                    <td>{segment.start_ms ? new Date(segment.start_ms).toISOString() : "—"}</td>
                    <td>{segment.end_ms ? new Date(segment.end_ms).toISOString() : "—"}</td>
                    <td>{segment.events}</td>
                    <td>{segment.bytes}</td>
                    <td>{segment.status}</td>
                    <td>{fate}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
          <h2>Stored rollups</h2>
          <ul>
            {(detail.data?.rollups || []).map((point) => (
              <li key={`${point.token_id}-${point.metric}-${point.bucket_ms}-${point.bucket_start_ms}`}>{new Date(point.bucket_start_ms).toISOString()} {point.token_id} {point.metric} {point.bucket_ms}ms: {point.quality} {point.value == null ? "—" : point.value}</li>
            ))}
          </ul>
          <h2>Cleanup history</h2>
          <ul>
            {(history.data || []).map((run) => (
              <li key={run.id}>{run.created_at}: {run.actor === "system" ? "System retention" : "Your request"}, {run.status}, dry run {String(run.dry_run)}, planned {run.planned_bytes} bytes, freed {run.freed_bytes} bytes</li>
            ))}
          </ul>
        </>
      ) : null}
      {message ? <p>{message}</p> : null}
    </>
  );
}
