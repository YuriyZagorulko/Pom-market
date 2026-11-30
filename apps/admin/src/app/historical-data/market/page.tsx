"use client";

import Link from "next/link";
import { useSearchParams } from "next/navigation";
import { Desk, useResource } from "@/components/desk";

export default function Page() {
  const params = useSearchParams();
  const condition = params.get("condition") || "";
  const detail = useResource<{ market: Record<string, unknown>; segments: unknown[]; gaps: unknown[] }>(
    condition ? `/api/v1/historical-data/markets/${encodeURIComponent(condition)}` : "",
    { enabled: condition.length > 0 },
  );
  const market = detail.data?.market;
  return (
    <Desk>
      <h1>{String(market?.question || "Market")}</h1>
      <p>
        <Link href="/historical-data">← Historical Market Data</Link>
      </p>
      {detail.error ? <p>{detail.error}</p> : null}
      {market ? (
        <>
          <p>
            Condition {String(market.condition_id)}. Recording {String(market.recording_status)}. Quality {String(market.data_quality)}.
            Events {String(market.events)}. Segments {String(market.segments)}. Gaps {String(market.gaps)}.
          </p>
          <p>
            YES {String(market.yes_token_id)}. NO {String(market.no_token_id || "—")}. Expiration {String(market.end_ts_sec || "—")}.
          </p>
          <p>Backtest {market.backtest_ready ? "ready" : "blocked"}: {(market.backtest_blockers as string[] | undefined)?.join("; ")}</p>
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
    </Desk>
  );
}