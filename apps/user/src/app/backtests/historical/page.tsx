"use client";

import Link from "next/link";
import { Desk } from "@/components/desk";
import { GdsmHistoricalBacktestPanel } from "@/components/backtesting/gdsm-historical-backtest-panel";

export default function Page() {
  return (
    <Desk>
      <p className="muted" style={{ margin: "0 0 12px" }}>
        <Link href="/backtesting?tab=gdsm">Open Backtesting hub</Link>
      </p>
      <h1 style={{ marginTop: 0 }}>GDSM Historical Backtest</h1>
      <GdsmHistoricalBacktestPanel showTitle={false} />
    </Desk>
  );
}