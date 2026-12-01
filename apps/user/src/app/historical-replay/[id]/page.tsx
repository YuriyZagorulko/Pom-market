import { Suspense } from "react";
import ReplayReport from "./replay-report";

export default function HistoricalReplayReportRoute() {
  return (
    <Suspense
      fallback={
        <section className="panel">
          <p className="muted">Loading analytics report…</p>
        </section>
      }
    >
      <ReplayReport />
    </Suspense>
  );
}
