"use client";

import { Suspense } from "react";
import Link from "next/link";
import { FilterField, PagedListBody } from "@/components/paged-list-page";
import { formatPricePerShare, formatShares } from "@/lib/source-trade-format";

const FIELDS: FilterField[] = [
  { type: "account", name: "account_id" },
  { type: "text", name: "q", placeholder: "Market or order id" },
  {
    type: "select",
    name: "side",
    options: [
      { value: "", label: "Any side" },
      { value: "buy", label: "Buy" },
      { value: "sell", label: "Sell" },
    ],
  },
  {
    type: "select",
    name: "status",
    options: [
      { value: "", label: "Any status" },
      { value: "filled", label: "Filled" },
      { value: "pending", label: "Pending" },
      { value: "failed", label: "Failed" },
    ],
  },
  { type: "date", name: "from" },
  { type: "date", name: "to" },
];

export function TradingOrdersPanel({ titleAs = "h2" as const }: { titleAs?: "h1" | "h2" | false }) {
  return (
    <Suspense fallback={<p>Loading…</p>}>
      <PagedListBody
        title="Orders"
        subtitle="Copy Trading orders on your accounts"
        titleAs={titleAs}
        apiPath="/api/v1/orders"
        fields={FIELDS}
        render={({ items }) => (
          <ul className="record-cards">
            {items.map((row) => (
              <li key={String(row.id)} className="panel record-card">
                <div className="row">
                  <strong>{String(row.market_title ?? row.token_id)}</strong>
                  <span className={`side-pill ${String(row.side)}`}>{String(row.side).toUpperCase()}</span>
                </div>
                <p className="muted" style={{ margin: "4px 0" }}>
                  {row.outcome ? String(row.outcome) : "—"} · {String(row.operating_mode).replace(/_/g, " ")} · exchange{" "}
                  {String(row.status)} · books {String(row.accounting_state ?? "not_confirmed")} · {String(row.order_type)}
                  {row.operating_mode === "live_trading" &&
                  row.status === "filled" &&
                  row.accounting_state !== "fully_confirmed"
                    ? " · exchange filled, not fully confirmed"
                    : ""}
                  {row.accounting_state === "unknown"
                    ? " · result unknown, not booked, not resent"
                    : ""}
                </p>
                <p className="muted" style={{ margin: "4px 0", fontSize: 13 }}>
                  Account {String(row.trading_account_id).slice(0, 8)}…
                  {row.decision_id ? (
                    <>
                      {" "}
                      · Decision {String(row.decision_id).slice(0, 8)}…
                    </>
                  ) : null}
                </p>
                <p style={{ margin: 0 }}>
                  {formatShares(row.size_shares as string)} @ {formatPricePerShare(row.limit_price as string)} ·{" "}
                  {String(row.created_at)}
                </p>
                {row.status === "filled" || row.status === "partially_filled" ? (
                  <p style={{ margin: "8px 0 0" }}>
                    <Link className="ghost button" href={`/trading?tab=fills&q=${encodeURIComponent(String(row.id))}`}>
                      View fills
                    </Link>
                  </p>
                ) : null}
              </li>
            ))}
          </ul>
        )}
      />
    </Suspense>
  );
}