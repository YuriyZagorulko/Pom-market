"use client";

import { Desk, useResource } from "@/components/desk";
import Link from "next/link";

type Row = { condition_id: string; question?: string; sources?: string[]; gaps: number; l2_ready: boolean; backtest_ready: boolean };

export default function Page() {
  const view = useResource<{ items: Row[]; reconnects?: string }>("/api/v1/historical-data/quality?refresh=true");
  return (
    <Desk>
      <h1>Data Quality</h1>
      <p><Link href="/historical-data">← Historical Market Data</Link></p>
      <p>{view.data?.reconnects}</p>
      <table>
        <thead><tr><th>Market</th><th>Sources</th><th>Gaps</th><th>L2</th><th>Backtest</th></tr></thead>
        <tbody>
          {(view.data?.items || []).map((row) => (
            <tr key={row.condition_id}>
              <td><Link href={`/historical-data/market?condition=${encodeURIComponent(row.condition_id)}`}>{row.question || row.condition_id}</Link></td>
              <td>{(row.sources || []).join(", ")}</td>
              <td>{row.gaps}</td>
              <td>{row.l2_ready ? "ready" : "no"}</td>
              <td>{row.backtest_ready ? "yes" : "no"}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </Desk>
  );
}