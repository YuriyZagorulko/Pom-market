"use client";

import Link from "next/link";
import { useParams, useRouter, useSearchParams } from "next/navigation";
import { useCallback, useEffect, useMemo, useState } from "react";
import { EquityChart, type EquityPoint } from "@/components/strategy-analytics/equity-chart";
import { useSession } from "@/lib/session";

type Tab =
  | "overview"
  | "timeline"
  | "decisions"
  | "execution"
  | "risk"
  | "data-quality"
  | "pnl"
  | "audit";

type DecisionItem = {
  decision_id: string;
  action: string;
  step_index: number;
  historical_ts: number;
  payload: Record<string, unknown>;
};

type Analytics = {
  version?: string;
  overview?: Record<string, unknown>;
  decision_stats?: Record<string, number>;
  by_action?: Record<string, number>;
  series?: {
    equity_curve?: { ts: number; value: string }[];
    cumulative_pnl?: { ts: number; value: string }[];
    capital_from_audit?: {
      step_index: number;
      historical_ts: number;
      equity?: string;
      available?: string;
      reserved?: string;
    }[];
    inventory_from_audit?: { step_index: number; yes_shares?: string; no_shares?: string }[];
  };
  data_quality?: Record<string, unknown>;
  pnl_attribution?: Record<string, unknown>;
  reconciliation?: Record<string, unknown>;
  risk_events?: {
    decision_id: string;
    step_index: number;
    action: string;
    reason?: string;
  }[];
  execution?: { orders?: { order_id: string; events: Record<string, unknown>[] }[] };
  unavailable_metrics?: string[];
  efficiency?: Record<string, unknown>;
};

const TABS: { id: Tab; label: string }[] = [
  { id: "overview", label: "Overview" },
  { id: "timeline", label: "Timeline" },
  { id: "decisions", label: "Decisions" },
  { id: "execution", label: "Execution" },
  { id: "risk", label: "Risk" },
  { id: "data-quality", label: "Data Quality" },
  { id: "pnl", label: "PnL Attribution" },
  { id: "audit", label: "Audit" },
];

function fmtTs(sec?: number) {
  if (sec == null) return "—";
  return new Date(sec * 1000).toLocaleString();
}

function Metric({ label, value, note }: { label: string; value: string; note?: string }) {
  return (
    <div className="metric-card">
      <span className="muted">{label}</span>
      <strong>{value}</strong>
      {note && <span className="muted small">{note}</span>}
    </div>
  );
}

function tabFromParam(raw: string | null): Tab {
  const allowed: Tab[] = TABS.map((row) => row.id);
  return allowed.includes(raw as Tab) ? (raw as Tab) : "overview";
}

export default function ReplayReport() {
  const params = useParams();
  const searchParams = useSearchParams();
  const router = useRouter();
  const id = String(params.id ?? "");
  const { client } = useSession();
  const [tab, setTab] = useState<Tab>(() => tabFromParam(searchParams.get("tab")));
  const [analytics, setAnalytics] = useState<Analytics | null>(null);
  const [status, setStatus] = useState<string>("");
  const [error, setError] = useState("");
  const [timelineFilter, setTimelineFilter] = useState("all");
  const [timeline, setTimeline] = useState<Record<string, unknown>[]>([]);
  const [decisions, setDecisions] = useState<DecisionItem[]>([]);
  const [decisionTotal, setDecisionTotal] = useState(0);
  const [search, setSearch] = useState("");
  const [actionPrefix, setActionPrefix] = useState("");
  const [openId, setOpenId] = useState(() => searchParams.get("decision") ?? "");
  const [afterStep, setAfterStep] = useState(-1);

  const pushQuery = useCallback(
    (nextTab: Tab, decisionId?: string, orderId?: string) => {
      const query = new URLSearchParams();
      if (nextTab !== "overview") query.set("tab", nextTab);
      if (decisionId) query.set("decision", decisionId);
      if (orderId) query.set("order", orderId);
      const text = query.toString();
      router.replace(text ? `/historical-replay/${id}?${text}` : `/historical-replay/${id}`, { scroll: false });
    },
    [id, router],
  );

  const openDecision = useCallback(
    (decisionId: string, nextTab: Tab = "audit") => {
      setOpenId(decisionId);
      setTab(nextTab);
      pushQuery(nextTab, decisionId);
    },
    [pushQuery],
  );

  const loadAnalytics = useCallback(async () => {
    setError("");
    try {
      const run = await client.request<{ status: string; analytics_report?: Analytics }>(
        `/api/v1/historical-replay/${id}`,
      );
      setStatus(run.status);
      const snap = await client.request<Analytics>(`/api/v1/historical-replay/${id}/analytics`);
      setAnalytics(snap);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load analytics");
    }
  }, [client, id]);

  const loadDecisions = useCallback(async () => {
    const q = search.trim() || undefined;
    const prefix = actionPrefix || undefined;
    const page = await client.request<{ items: DecisionItem[]; total: number }>(
      `/api/v1/historical-replay/${id}/decisions?limit=200&after=${afterStep}${prefix ? `&action_prefix=${encodeURIComponent(prefix)}` : ""}${q ? `&q=${encodeURIComponent(q)}` : ""}`,
    );
    setDecisions(page.items ?? []);
    setDecisionTotal(page.total ?? 0);
  }, [actionPrefix, afterStep, client, id, search]);

  const loadTimeline = useCallback(async () => {
    const page = await client.request<{ items: Record<string, unknown>[] }>(
      `/api/v1/historical-replay/${id}/analytics/timeline?limit=200&action_prefix=${encodeURIComponent(timelineFilter)}`,
    );
    setTimeline(page.items ?? []);
  }, [client, id, timelineFilter]);

  useEffect(() => {
    void loadAnalytics();
  }, [loadAnalytics]);

  useEffect(() => {
    const fromUrl = searchParams.get("decision");
    if (fromUrl) setOpenId(fromUrl);
    setTab(tabFromParam(searchParams.get("tab")));
  }, [searchParams]);

  useEffect(() => {
    const orderQ = searchParams.get("order");
    if (orderQ) {
      setSearch(orderQ);
      setTab("decisions");
    }
  }, [searchParams]);

  useEffect(() => {
    if (!analytics) return;
    if (tab === "timeline") void loadTimeline();
    if (tab === "decisions" || tab === "audit") void loadDecisions();
  }, [analytics, tab, loadTimeline, loadDecisions]);

  const equityPoints: EquityPoint[] = useMemo(() => {
    const curve = analytics?.series?.equity_curve ?? [];
    return curve.map((point) => ({
      at: new Date(point.ts * 1000).toISOString(),
      equity_metric_usd: String(point.value),
    }));
  }, [analytics]);

  const capitalPoints: EquityPoint[] = useMemo(() => {
    const rows = analytics?.series?.capital_from_audit ?? [];
    return rows.map((row) => ({
      at: new Date(row.historical_ts * 1000).toISOString(),
      equity_metric_usd: row.equity ?? "0",
      available_capital_usd: row.available,
      reserved_capital_usd: row.reserved,
    }));
  }, [analytics]);

  const overview = analytics?.overview ?? {};
  const stats = analytics?.decision_stats ?? {};

  function DecisionDetail({ item }: { item: DecisionItem }) {
    return (
      <pre className="code-block">{JSON.stringify(item.payload, null, 2)}</pre>
    );
  }

  return (
    <section className="panel">
      <p>
        <Link href="/historical-replay">← Historical Replay</Link>
      </p>
      <h1>Replay Analytics Report</h1>
      <p className="subtitle">
        Run <code>{id}</code> · status {status || "…"} · schema {analytics?.version ?? "—"}
      </p>
      {error && <p className="notice error">{error}</p>}

      <div className="row-actions" role="tablist" aria-label="Report sections">
        {TABS.map((row) => (
          <button
            key={row.id}
            type="button"
            role="tab"
            aria-selected={tab === row.id}
            className={tab === row.id ? "active-tab" : ""}
            onClick={() => {
              setTab(row.id);
              pushQuery(row.id, openId || undefined);
            }}
          >
            {row.label}
          </button>
        ))}
      </div>

      {tab === "overview" && analytics && (
        <div className="grid two">
          <div>
            <h2>Financial</h2>
            <div className="metrics-grid">
              <Metric label="Starting capital" value={String(overview.starting_capital ?? "—")} />
              <Metric label="Ending capital" value={String(overview.ending_capital ?? "—")} />
              <Metric label="Total PnL" value={String(overview.total_pnl ?? "—")} />
              <Metric label="Realized PnL" value={String(overview.realized_pnl ?? "—")} />
              <Metric label="Unrealized PnL" value={String(overview.unrealized_pnl ?? "—")} />
              <Metric label="ROI" value={String(overview.roi ?? "—")} />
              <Metric label="Fees" value={String(overview.fees ?? "—")} />
              <Metric
                label="Volume traded"
                value={String(overview.total_volume_traded ?? "unavailable")}
                note={overview.total_volume_traded ? undefined : "Sum from FILL audit rows when snapshot exists"}
              />
              <Metric label="Final YES" value={String(overview.final_yes_inventory ?? "—")} />
              <Metric label="Final NO" value={String(overview.final_no_inventory ?? "—")} />
              <Metric label="Paired" value={String(overview.paired_inventory ?? "—")} />
            </div>
          </div>
          <div>
            <h2>Decisions</h2>
            <div className="metrics-grid">
              <Metric label="Total decisions" value={String(stats.total_decisions ?? decisionTotal)} />
              <Metric label="BIDs placed" value={String(stats.place_bids ?? "—")} />
              <Metric label="Fills" value={String(stats.fills_ok ?? overview.fills ?? "—")} />
              <Metric label="Rejected fills" value={String(stats.fills_rejected ?? "—")} />
              <Metric label="Cancels" value={String(stats.cancels ?? "—")} />
              <Metric label="Merges" value={String(stats.merges_ok ?? overview.merge_proceeds_count ?? "—")} />
              <Metric label="Merge rejects" value={String(stats.merges_rejected ?? "—")} />
              <Metric label="Merge skips" value={String(stats.merges_skipped ?? "—")} />
              <Metric label="HOLD" value={String(stats.holds ?? "—")} />
              <Metric label="REJECT" value={String(stats.rejects ?? "—")} />
            </div>
            <EquityChart points={equityPoints} emptyNote="Equity curve appears when the replay report is saved." />
          </div>
          {Array.isArray(overview.per_market_inventory) && overview.per_market_inventory.length > 1 ? (
            <p className="muted small">
              Markets in session: {String(overview.market_count ?? overview.per_market_inventory.length)}. Session PnL is
              shared across markets; per-market isolated PnL is not available in one run.
            </p>
          ) : null}
          {Array.isArray(overview.per_market_inventory) && overview.per_market_inventory.length > 0 ? (
            <>
              <h2>Markets — end inventory</h2>
              <table className="data">
                <thead>
                  <tr>
                    <th>Condition</th>
                    <th>YES</th>
                    <th>NO</th>
                    <th>Paired</th>
                    <th>Residual YES</th>
                    <th>Residual NO</th>
                  </tr>
                </thead>
                <tbody>
                  {(overview.per_market_inventory as Record<string, string>[]).map((row) => (
                    <tr key={row.condition_id}>
                      <td>{row.condition_id}</td>
                      <td>{row.yes_shares}</td>
                      <td>{row.no_shares}</td>
                      <td>{row.paired}</td>
                      <td>{row.residual_yes}</td>
                      <td>{row.residual_no}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </>
          ) : null}
        </div>
      )}

      {tab === "timeline" && (
        <div>
          <div className="row-actions">
            <select value={timelineFilter} onChange={(e) => setTimelineFilter(e.target.value)} aria-label="Timeline filter">
              <option value="all">All</option>
              <option value="bid">BID</option>
              <option value="fill">FILL</option>
              <option value="merge">MERGE</option>
              <option value="cancel">CANCEL</option>
              <option value="hold">HOLD</option>
              <option value="reject">REJECT</option>
              <option value="risk">Risk</option>
              <option value="data">Data quality</option>
            </select>
            <button type="button" onClick={() => void loadTimeline()}>
              Refresh
            </button>
          </div>
          <table className="data">
            <thead>
              <tr>
                <th>Step</th>
                <th>Time</th>
                <th>Action</th>
                <th>Reason</th>
                <th>PnL Δ</th>
              </tr>
            </thead>
            <tbody>
              {timeline.map((row) => (
                <tr key={String(row.decision_id)}>
                  <td>{String(row.step_index)}</td>
                  <td>{fmtTs(Number(row.historical_ts))}</td>
                  <td>
                    <button
                      type="button"
                      className="linkish"
                      onClick={() => openDecision(String(row.decision_id), "audit")}
                    >
                      {String(row.action)}
                    </button>
                  </td>
                  <td>{String(row.reason ?? "")}</td>
                  <td>{JSON.stringify(row.pnl_delta ?? {})}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {(tab === "decisions" || tab === "audit") && (
        <div>
          <div className="row-actions">
            <input
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="Search reason, market, order…"
              aria-label="Search decisions"
            />
            <select value={actionPrefix} onChange={(e) => setActionPrefix(e.target.value)} aria-label="Action prefix">
              <option value="">All actions</option>
              <option value="PLACE_BID">PLACE_BID</option>
              <option value="FILL">FILL</option>
              <option value="REJECT_FILL">REJECT_FILL</option>
              <option value="CANCEL">CANCEL</option>
              <option value="MERGE">MERGE</option>
              <option value="HOLD">HOLD</option>
              <option value="REJECT">REJECT</option>
            </select>
            <button type="button" onClick={() => void loadDecisions()}>
              Search
            </button>
            <button
              type="button"
              onClick={() =>
                void client
                  .request<{ body: string }>(`/api/v1/historical-replay/${id}/decisions/export?format=csv`)
                  .then((csv) => navigator.clipboard?.writeText(csv.body))
              }
            >
              Copy CSV
            </button>
          </div>
          <p className="muted">
            Showing {decisions.length} of {decisionTotal} (server page; increase after step for more).
          </p>
          <table className="data">
            <thead>
              <tr>
                <th>ID</th>
                <th>Action</th>
                <th>Step</th>
                <th>Time</th>
                <th>Reason</th>
              </tr>
            </thead>
            <tbody>
              {decisions.map((row) => (
                <tr key={row.decision_id}>
                  <td>
                    <button type="button" className="linkish" onClick={() => openDecision(row.decision_id, "audit")}>
                      {row.decision_id.slice(0, 24)}…
                    </button>
                  </td>
                  <td>{row.action}</td>
                  <td>{row.step_index}</td>
                  <td>{fmtTs(row.historical_ts)}</td>
                  <td>{String((row.payload as { decision_reason?: string }).decision_reason ?? "")}</td>
                </tr>
              ))}
            </tbody>
          </table>
          {openId && (
            <div className="panel inset">
              <h3>Decision {openId}</h3>
              {decisions.find((d) => d.decision_id === openId) && (
                <DecisionDetail item={decisions.find((d) => d.decision_id === openId)!} />
              )}
            </div>
          )}
        </div>
      )}

      {tab === "execution" && analytics && (
        <div>
          <h2>Order lifecycle</h2>
          {(analytics.execution?.orders ?? []).map((order) => (
            <details key={order.order_id} className="panel inset">
              <summary>
                {order.order_id}{" "}
                <button
                  type="button"
                  className="linkish"
                  onClick={(event) => {
                    event.preventDefault();
                    setSearch(order.order_id);
                    setTab("decisions");
                    pushQuery("decisions", undefined, order.order_id);
                    void loadDecisions();
                  }}
                >
                  (all audits)
                </button>
              </summary>
              <ul className="list">
                {order.events.map((ev) => (
                  <li key={String(ev.decision_id)}>
                    {String(ev.action)} — {String(ev.reason ?? "")}
                  </li>
                ))}
              </ul>
            </details>
          ))}
          {(analytics.execution?.orders?.length ?? 0) === 0 && (
            <p className="muted">No order-linked audits in snapshot. Re-run replay after worker analytics build.</p>
          )}
        </div>
      )}

      {tab === "risk" && analytics && (
        <div>
          <EquityChart points={capitalPoints} equityLabel="Capital from audit states" />
          <table className="data">
            <thead>
              <tr>
                <th>Action</th>
                <th>Step</th>
                <th>Reason</th>
              </tr>
            </thead>
            <tbody>
              {(analytics.risk_events ?? []).map((row) => (
                <tr key={row.decision_id}>
                  <td>
                    <button type="button" className="linkish" onClick={() => openDecision(row.decision_id, "risk")}>
                      {row.action}
                    </button>
                  </td>
                  <td>{row.step_index}</td>
                  <td>{row.reason ?? ""}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {tab === "data-quality" && analytics && (
        <div>
          <pre className="code-block">{JSON.stringify(analytics.data_quality, null, 2)}</pre>
          <p className="muted">Unavailable checks are listed explicitly; worker does not rescan Parquet on open.</p>
        </div>
      )}

      {tab === "pnl" && analytics && (
        <div>
          <h2>Attribution</h2>
          <pre className="code-block">{JSON.stringify(analytics.pnl_attribution, null, 2)}</pre>
          <h2>Reconciliation</h2>
          <pre className="code-block">{JSON.stringify(analytics.reconciliation, null, 2)}</pre>
          <EquityChart
            points={(analytics.series?.cumulative_pnl ?? []).map((p) => ({
              at: new Date(p.ts * 1000).toISOString(),
              equity_metric_usd: String(p.value),
              total_pnl_usd: String(p.value),
            }))}
            equityLabel="Cumulative PnL (report)"
          />
        </div>
      )}

      {analytics?.unavailable_metrics && analytics.unavailable_metrics.length > 0 && tab === "overview" && (
        <p className="muted">Unavailable metrics: {analytics.unavailable_metrics.join(", ")}</p>
      )}
    </section>
  );
}