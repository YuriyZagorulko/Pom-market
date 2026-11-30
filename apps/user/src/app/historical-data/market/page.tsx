"use client";

import Link from "next/link";
import { useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { Desk, useResource } from "@/components/desk";
import { useSession } from "@/lib/session";

function MarketDetailInner() {
  const params = useSearchParams();
  const condition = params.get("condition") || "";
  const { user, client } = useSession();
  const [purgeMsg, setPurgeMsg] = useState("");
  const detail = useResource<{ market: Record<string, unknown>; segments: unknown[]; gaps: unknown[] }>(
    condition ? `/api/v1/historical-data/markets/${encodeURIComponent(condition)}` : "",
    { enabled: condition.length > 0 },
  );
  const market = detail.data?.market;
  return (
    <>
      <h1>{String(market?.question || "Market")}</h1>
      <p>
        <Link href="/historical-data">← Historical Market Data</Link>
      </p>
      {detail.error ? <p className="warn">{detail.error}</p> : null}
      {market?.gamma_event_id ? (
        <p>
          Parent event: <strong>{String(market.gamma_event_title || market.gamma_event_id)}</strong>
        </p>
      ) : null}
      {market ? (
        <>
          <p>
            Condition {String(market.condition_id)}. Recording {String(market.recording_status)}. Connection{" "}
            {String(market.connection_status)}. Quality {String(market.data_quality)}.
            Events {String(market.events)}. Segments {String(market.segments)}. Gaps {String(market.gaps)}.
          </p>
          <h2>Outcomes</h2>
          <ul>
            {((market.outcomes as { name: string; token_id: string }[] | undefined) || []).map((o) => (
              <li key={o.token_id}>
                {o.name}: <code>{o.token_id}</code>
              </li>
            ))}
          </ul>
          <p>
            YES {String(market.yes_token_id)}. NO {String(market.no_token_id || "—")}. Expiration {String(market.end_ts_sec || "—")}.
          </p>
          <p>Backtest {market.backtest_ready ? "ready" : "blocked"}: {(market.backtest_blockers as string[] | undefined)?.join("; ")}</p>
          <p>
            <Link href={`/backtesting?tab=gdsm&condition=${encodeURIComponent(condition)}`}>Open GDSM backtest with this market</Link>
          </p>
          {user?.role === "admin" ? (
            <div className="panel">
              <h2>Archive purge (admin)</h2>
              <button
                type="button"
                onClick={async () => {
                  setPurgeMsg("");
                  try {
                    const body = await client.request<Record<string, unknown>>("/api/v1/historical-data/archive/purge", {
                      method: "POST",
                      body: JSON.stringify({ condition_id: condition }),
                    });
                    setPurgeMsg(JSON.stringify(body));
                  } catch (err) {
                    setPurgeMsg(err instanceof Error ? err.message : String(err));
                  }
                }}
              >
                Preview purge
              </button>
              <button
                type="button"
                className="ghost"
                onClick={async () => {
                  if (!window.confirm("Delete matching parquet files for this market?")) return;
                  setPurgeMsg("");
                  try {
                    const body = await client.request<Record<string, unknown>>("/api/v1/historical-data/archive/purge", {
                      method: "POST",
                      body: JSON.stringify({ condition_id: condition, confirm: "DELETE" }),
                    });
                    setPurgeMsg(JSON.stringify(body));
                    detail.reload();
                  } catch (err) {
                    setPurgeMsg(err instanceof Error ? err.message : String(err));
                  }
                }}
              >
                Confirm DELETE
              </button>
              {purgeMsg ? <pre>{purgeMsg}</pre> : null}
            </div>
          ) : null}
          <h2>Segments</h2>
          <ul>
            {(detail.data?.segments || []).map((row) => {
              const segment = row as { id: string; start_ms?: number; end_ms?: number; status?: string; events?: number };
              return (
                <li key={segment.id}>
                  {segment.id.slice(0, 8)} {segment.status} {segment.events} events{" "}
                  {segment.start_ms ? new Date(segment.start_ms).toISOString() : "—"} –{" "}
                  {segment.end_ms ? new Date(segment.end_ms).toISOString() : "—"}
                </li>
              );
            })}
          </ul>
          <h2>Gaps</h2>
          <ul>
            {(detail.data?.gaps || []).map((row) => {
              const gap = row as { id: string; reason?: string; started_at?: string };
              return (
                <li key={gap.id}>
                  {gap.started_at} {gap.reason}
                </li>
              );
            })}
          </ul>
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