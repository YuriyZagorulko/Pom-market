"use client";

import Link from "next/link";
import { Desk } from "@/components/desk";
import { CopyStrategyBacktestPanel } from "@/components/backtesting/copy-strategy-backtest-panel";

export default function Page() {
  return (
    <Desk>
      <p className="muted" style={{ margin: "0 0 12px" }}>
        <Link href="/backtesting">Open Backtesting hub</Link>
      </p>
      <h1 style={{ marginTop: 0 }}>Copy Strategy Backtest</h1>
      <CopyStrategyBacktestPanel showTitle={false} />
    </Desk>
  );
}