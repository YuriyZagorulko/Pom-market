"use client";

import Link from "next/link";
import { Desk } from "@/components/desk";
import { TradingOrdersPanel } from "@/components/trading/trading-orders-panel";

export default function Page() {
  return (
    <Desk>
      <p className="muted" style={{ margin: "0 0 12px" }}>
        <Link href="/trading">Open Trading hub</Link>
      </p>
      <TradingOrdersPanel titleAs="h1" />
    </Desk>
  );
}