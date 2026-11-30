"use client";

import Link from "next/link";
import { Suspense } from "react";
import { useSearchParams } from "next/navigation";
import { Desk } from "@/components/desk";
import { SectionTabs } from "@/components/section-tabs";
import { TradingFillsPanel } from "@/components/trading/trading-fills-panel";
import { TradingOrdersPanel } from "@/components/trading/trading-orders-panel";
import { TradingPositionsPanel } from "@/components/trading/trading-positions-panel";

const TABS = [
  { id: "orders", label: "Orders" },
  { id: "fills", label: "Fills" },
  { id: "positions", label: "Positions" },
];

function TradingInner() {
  const searchParams = useSearchParams();
  const raw = searchParams.get("tab");
  const tab = raw === "fills" || raw === "positions" ? raw : "orders";

  return (
    <section>
      <h1>Trading</h1>
      <p className="muted" style={{ maxWidth: 640 }}>
        Copy Trading orders, fills, and open positions on your accounts. GDSM uses its own engine and is managed under{" "}
        <Link href="/gdsm">GDSM</Link>.
      </p>
      <SectionTabs basePath="/trading" tabs={TABS} active={tab} />
      {tab === "orders" ? <TradingOrdersPanel titleAs={false} /> : null}
      {tab === "fills" ? <TradingFillsPanel titleAs={false} /> : null}
      {tab === "positions" ? <TradingPositionsPanel titleAs={false} /> : null}
    </section>
  );
}

export default function TradingPage() {
  return (
    <Desk>
      <Suspense fallback={<p>Loading…</p>}>
        <TradingInner />
      </Suspense>
    </Desk>
  );
}