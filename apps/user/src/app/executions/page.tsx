"use client";

import Link from "next/link";
import { Desk } from "@/components/desk";
import { TradingFillsPanel } from "@/components/trading/trading-fills-panel";

export default function Page() {
  return (
    <Desk>
      <p className="muted" style={{ margin: "0 0 12px" }}>
        <Link href="/trading?tab=fills">Open Trading hub</Link>
      </p>
      <TradingFillsPanel titleAs="h1" />
    </Desk>
  );
}