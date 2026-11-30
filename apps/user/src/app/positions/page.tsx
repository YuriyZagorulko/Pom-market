"use client";

import Link from "next/link";
import { Desk } from "@/components/desk";
import { TradingPositionsPanel } from "@/components/trading/trading-positions-panel";

export default function Page() {
  return (
    <Desk>
      <p className="muted" style={{ margin: "0 0 12px" }}>
        <Link href="/trading?tab=positions">Open Trading hub</Link>
      </p>
      <TradingPositionsPanel titleAs="h1" />
    </Desk>
  );
}