"use client";

import { useState } from "react";
import { Desk, useResource } from "@/components/desk";
import { MarketDataNav } from "@/components/market-data-nav";

type Metric = { quality: string; value?: string | number | null; method?: string; limit?: string; source?: string };
type Rollup = { token_id: string; metric: string; quality: string; value?: string | null; bucket_ms: number; bucket_start_ms: number };

export default function Page() {
  return (
    <Desk>
      <Analytics />
    </Desk>
  );
}

function Analytics() {
  const [condition, setCondition] = useState("");
  const path = condition ? `/api/v1/market-data/analytics?condition=${encodeURIComponent(condition)}` : "";
  const view = useResource<{ metrics?: Record<string, Metric>; rollups?: Rollup[]; note?: string; quality?: string }>(path, { enabled: condition.length > 0 });
  const metrics = view.data?.metrics;
  const rollups = [...(view.data?.rollups || [])].sort((left, right) => left.bucket_start_ms - right.bucket_start_ms || left.bucket_ms - right.bucket_ms || left.token_id.localeCompare(right.token_id) || left.metric.localeCompare(right.metric));
  return (
    <>
      <h1>Analytics</h1>
      <MarketDataNav />
      <p>Figures stay marked insufficient when the captured rows do not support them. This page does not scan Parquet.</p>
      <form className="filters" onSubmit={(event) => event.preventDefault()}>
        <input placeholder="Condition ID" value={condition} onChange={(event) => setCondition(event.target.value)} />
      </form>
      {view.error ? <p>{view.error}</p> : null}
      {view.data?.note ? <p>{view.data.note}</p> : null}
      {metrics ? (
        <ul>
          {Object.entries(metrics).map(([name, metric]) => (
            <li key={name}>
              {name}: {typeof metric === "object" && metric ? `${metric.quality}${metric.value != null ? ` ${metric.value}` : ""}` : String(metric)}
              {typeof metric === "object" && metric?.method ? ` — ${metric.method}` : ""}
            </li>
          ))}
        </ul>
      ) : null}
      {rollups.length > 0 ? (
        <table>
          <thead>
            <tr><th>Bucket</th><th>Window</th><th>Token</th><th>Metric</th><th>Quality</th><th>Value</th></tr>
          </thead>
          <tbody>
            {rollups.map((point) => (
              <tr key={`${point.token_id}-${point.metric}-${point.bucket_ms}-${point.bucket_start_ms}`}>
                <td>{new Date(point.bucket_start_ms).toISOString()}</td>
                <td>{point.bucket_ms}</td>
                <td>{point.token_id}</td>
                <td>{point.metric}</td>
                <td>{point.quality}</td>
                <td>{point.value == null || point.value === "" ? "—" : point.value}</td>
              </tr>
            ))}
          </tbody>
        </table>
      ) : null}
    </>
  );
}
