"use client";

import { Suspense } from "react";
import { useSearchParams } from "next/navigation";
import { Desk } from "@/components/desk";
import { CopyStrategyBacktestPanel } from "@/components/backtesting/copy-strategy-backtest-panel";
import { GdsmHistoricalBacktestPanel } from "@/components/backtesting/gdsm-historical-backtest-panel";
import { SectionTabs } from "@/components/section-tabs";

const TABS = [
  { id: "copy", label: "Copy Strategy" },
  { id: "gdsm", label: "GDSM Historical" },
];

function BacktestingInner() {
  const searchParams = useSearchParams();
  const raw = searchParams.get("tab");
  const tab = raw === "gdsm" ? "gdsm" : "copy";

  return (
    <section>
      <h1>Backtesting</h1>
      <p className="muted" style={{ maxWidth: 720 }}>
        Copy Strategy Backtest uses a synthetic sample ledger. GDSM Historical replays captured archive markets. Neither
        changes Paper or Live balances.
      </p>
      <SectionTabs basePath="/backtesting" tabs={TABS} active={tab} />
      {tab === "copy" ? <CopyStrategyBacktestPanel showTitle /> : <GdsmHistoricalBacktestPanel showTitle />}
    </section>
  );
}

export default function BacktestingPage() {
  return (
    <Desk>
      <Suspense fallback={<p>Loading…</p>}>
        <BacktestingInner />
      </Suspense>
    </Desk>
  );
}