"use client";

import { Suspense } from "react";
import Link from "next/link";
import { FilterField, PagedListBody } from "@/components/paged-list-page";
import { formatPricePerShare, formatShares, formatUsdc } from "@/lib/source-trade-format";

const FIELDS: FilterField[] = [
  { type: "account", name: "account_id" },
  { type: "text", name: "q", placeholder: "Market, outcome, token" },
];

export function TradingPositionsPanel({ titleAs = "h2" as const }: { titleAs?: "h1" | "h2" | false }) {
  return (
    <Suspense fallback={<p>Loading…</p>}>
      <PagedListBody
        title="Positions"
        subtitle="Open Copy Trading positions per account"
        titleAs={titleAs}
        apiPath="/api/v1/positions"
        fields={FIELDS}
        render={({ items }) => (
          <ul className="record-cards">
            {items.map((row) => (
              <li key={String(row.id)} className="panel record-card">
                <strong>{String(row.market_title ?? row.token_id)}</strong>
                <p className="muted" style={{ margin: "4px 0" }}>
                  {row.outcome ? String(row.outcome) : "—"} · {String(row.operating_mode).replace(/_/g, " ")}
                </p>
                {row.source_wallet ? (
                  <p className="muted" style={{ margin: "4px 0", fontSize: 13 }}>
                    Leader {String(row.source_wallet).slice(0, 10)}…
                  </p>
                ) : null}
                <p style={{ margin: 0 }}>
                  {formatShares(row.open_shares as string)} @ avg {formatPricePerShare(row.avg_price as string)}
                </p>
                <p className="muted" style={{ margin: "4px 0 0" }}>
                  Cost {formatUsdc(row.cost_basis_usd as string)} · Realized PnL {formatUsdc(row.realized_pnl_usd as string)}
                </p>
                <p style={{ margin: "8px 0 0" }}>
                  <Link className="ghost button" href="/strategies">
                    View in strategies
                  </Link>
                </p>
              </li>
            ))}
          </ul>
        )}
      />
    </Suspense>
  );
}