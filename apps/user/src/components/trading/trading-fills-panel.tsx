"use client";

import { Suspense } from "react";
import Link from "next/link";
import { FilterField, PagedListBody } from "@/components/paged-list-page";
import { formatPricePerShare, formatShares, formatUsdc, polygonscanUrl } from "@/lib/source-trade-format";

const FIELDS: FilterField[] = [
  { type: "account", name: "account_id" },
  { type: "text", name: "q", placeholder: "Market, tx, order id" },
  {
    type: "select",
    name: "side",
    options: [
      { value: "", label: "Any side" },
      { value: "buy", label: "Buy" },
      { value: "sell", label: "Sell" },
    ],
  },
  { type: "date", name: "from" },
  { type: "date", name: "to" },
];

function fillKind(row: Record<string, unknown>): { label: string; className: string } {
  if (typeof row.tx_hash === "string" && row.tx_hash) {
    return { label: "Live", className: "pill" };
  }
  if (row.paper_execution_mode) {
    return { label: "Paper", className: "pill" };
  }
  return { label: "Fill", className: "pill" };
}

export function TradingFillsPanel({ titleAs = "h2" as const }: { titleAs?: "h1" | "h2" | false }) {
  return (
    <Suspense fallback={<p>Loading…</p>}>
      <PagedListBody
        title="Fills"
        subtitle="Executed volume on Copy Trading accounts (not leader-wallet trades)"
        titleAs={titleAs}
        apiPath="/api/v1/fills"
        fields={FIELDS}
        render={({ items }) => (
          <ul className="record-cards">
            {items.map((row) => {
              const tx = polygonscanUrl(row.tx_hash as string);
              const kind = fillKind(row);
              const fee =
                row.fee_usd != null && row.fee_usd !== "" ? formatUsdc(row.fee_usd as string) : null;
              return (
                <li key={String(row.id)} className="panel record-card">
                  <div className="activity-card-head">
                    {typeof row.market_icon === "string" && row.market_icon ? (
                      // eslint-disable-next-line @next/next/no-img-element
                      <img className="activity-thumb" src={row.market_icon} alt="" />
                    ) : null}
                    <div>
                      <div className="row" style={{ justifyContent: "flex-start", gap: 8 }}>
                        <strong>{String(row.market_title ?? "Fill")}</strong>
                        <span className={kind.className}>{kind.label}</span>
                      </div>
                      <p className="muted" style={{ margin: "4px 0 0" }}>
                        {row.outcome ? String(row.outcome) : "—"} · {String(row.order_side ?? "—").toUpperCase()} ·{" "}
                        {String(row.filled_at)}
                      </p>
                      <p style={{ margin: 0 }}>
                        {formatShares(row.shares as string)} @ {formatPricePerShare(row.price as string)} ·{" "}
                        {formatUsdc(row.notional_usd as string)}
                        {fee ? ` · Fee ${fee}` : ""}
                      </p>
                      <p className="muted" style={{ margin: "4px 0 0", fontSize: 13 }}>
                        Account {String(row.trading_account_id).slice(0, 8)}… · Order{" "}
                        <Link href={`/trading?tab=orders&q=${encodeURIComponent(String(row.order_id))}`}>
                          {String(row.order_id).slice(0, 8)}…
                        </Link>
                      </p>
                      {row.paper_execution_mode ? (
                        <p className="muted" style={{ margin: "4px 0 0", fontSize: 13 }}>
                          Paper execution: {String(row.paper_execution_mode).replace(/_/g, " ")}
                        </p>
                      ) : null}
                      {tx ? (
                        <a href={tx} target="_blank" rel="noopener noreferrer">
                          Transaction
                        </a>
                      ) : null}
                    </div>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      />
    </Suspense>
  );
}