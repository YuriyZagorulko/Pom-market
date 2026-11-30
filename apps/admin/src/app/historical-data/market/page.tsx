"use client";

import Link from "next/link";
import { Suspense } from "react";
import { useSearchParams } from "next/navigation";
import { Desk, useResource } from "@/components/desk";

type Outcome = { name: string; token_id: string };

function MarketDetailInner() {
  const params = useSearchParams();
  const condition = params.get("condition") || "";
  const detail = useResource<{ market: Record<string, unknown>; segments: unknown[]; gaps: unknown[] }>(
    condition ? `/api/v1/historical-data/markets/${encodeURIComponent(condition)}` : "",
    { enabled: condition.length > 0 },
  );
  const market = detail.data?.market;
  const outcomes = (market?.outcomes as Outcome[] | undefined) || [];
  const parentId = market?.gamma_event_id as string | undefined;
  const parentTitle = market?.gamma_event_title as string | undefined;
  return (
    <>
      <h1>{String(market?.question || "Market")}</h1>
      <p>
        <Link href="/historical-data">← Historical Market Data</Link>
      </p>
      {parentId ? (
        <p>
          Parent event: <strong>{parentTitle || parentId}</strong> ({parentId})
        </p>
      ) : null}
      {detail.error ? <p className="warn">{detail.error}</p> : null}
      {market ? (
        <>
          <p>
            Condition {String(market.condition_id)}. Recording {String(market.recording_status)}. Connection{" "}
            {String(market.connection_status)}. Quality {String(market.data_quality)}.
          </p>
          <p>
            Events {String(market.events)}. Segments {String(market.segments)}. Gaps {String(market.gaps)}. Span{" "}
            {market.first_ms ? new Date(Number(market.first_ms)).toISOString().slice(0, 10) : "—"} –{" "}
            {market.last_ms ? new Date(Number(market.last_ms)).toISOString().slice(0, 10) : "—"}.
          </p>
          <h2>Outcomes (one market)</h2>
          <table>
            <thead>
              <tr>
                <th>Name</th>
                <th>Token ID</th>
                <th>L2</th>
              </tr>
            </thead>
            <tbody>
              {outcomes.length > 0
                ? outcomes.map((o) => (
                    <tr key={o.token_id}>
                      <td>{o.name}</td>
                      <td><code>{o.token_id}</code></td>
                      <td>
                        {o.name.toLowerCase() === "yes" && market.l2_yes ? "ready" : ""}
                        {o.name.toLowerCase() === "no" && market.l2_no ? "ready" : ""}
                        {o.name.toLowerCase() !== "yes" && o.name.toLowerCase() !== "no" ? "—" : ""}
                      </td>
                    </tr>
                  ))
                : (
                    <tr>
                      <td>Yes / No</td>
                      <td>
                        <code>{String(market.yes_token_id)}</code> / <code>{String(market.no_token_id || "—")}</code>
                      </td>
                      <td>
                        YES {market.l2_yes ? "ready" : "no"}, NO {market.l2_no ? "ready" : "no"}
                      </td>
                    </tr>
                  )}
            </tbody>
          </table>
          <p>
            Subscription active: {market.subscription_active ? "yes" : "no"}. Record enabled: {market.record_enabled ? "yes" : "no"}. Backtest{" "}
            {market.backtest_ready ? "ready" : "blocked"}: {(market.backtest_blockers as string[] | undefined)?.join("; ")}
          </p>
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