"use client";

import Link from "next/link";
import { FormEvent, useCallback, useEffect, useMemo, useState } from "react";
import { SimpleFieldLabel } from "@/components/simple-field-label";
import { useSession } from "@/lib/session";

type Dataset = {
  condition_id: string;
  events: number;
  segments: number;
  gaps: number;
  min_ts_ms?: number | null;
  max_ts_ms?: number | null;
  l2_ready: boolean;
  manifest_ok: boolean;
};

type RunRow = {
  id: string;
  status: string;
  progress: { total_steps?: number; completed_steps?: number; gaps?: number };
  report?: Record<string, unknown> | null;
  config: Record<string, unknown>;
  created_at: string;
};

type DecisionItem = {
  decision_id: string;
  action: string;
  step_index: number;
  historical_ts: number;
  payload: {
    decision_reason?: string;
    checks?: { name: string; passed: boolean; explanation: string; observed?: string; limit?: string }[];
    market?: { yes_mid?: string; no_mid?: string; liquidity_usd?: string };
    state_before?: { capital: { equity: string }; inventory: { yes_shares: string; no_shares: string } };
    state_after?: { capital: { equity: string }; inventory: { yes_shares: string; no_shares: string } };
    execution?: { order_id?: string; executed_shares?: string; fill_price?: string; merge_pnl?: string };
    rejected_alternatives?: string[];
    triggers?: { kind: string; token_id: string; ordinal: number }[];
  };
};

type JournalItem = {
  step_index: number;
  event_ts: number;
  payload: {
    yes_mid?: string;
    no_mid?: string;
    notes?: string[];
    placed?: string[];
    fills?: number;
    merges?: number;
    balance_after?: string;
  };
};

function fmtMs(ms?: number | null) {
  if (!ms) return "—";
  return new Date(ms).toLocaleString();
}

export default function HistoricalReplayPage() {
  const { client } = useSession();
  const [datasets, setDatasets] = useState<Dataset[]>([]);
  const [runs, setRuns] = useState<RunRow[]>([]);
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<string>("");
  const [capital, setCapital] = useState("10000");
  const [fromMs, setFromMs] = useState("");
  const [toMs, setToMs] = useState("");
  const [endTs, setEndTs] = useState("");
  const [activeId, setActiveId] = useState<string>("");
  const [journal, setJournal] = useState<JournalItem[]>([]);
  const [decisions, setDecisions] = useState<DecisionItem[]>([]);
  const [decisionFilter, setDecisionFilter] = useState("");
  const [actionFilter, setActionFilter] = useState("");
  const [openDecision, setOpenDecision] = useState<string>("");
  const [message, setMessage] = useState("");
  const [yesToken, setYesToken] = useState("");
  const [noToken, setNoToken] = useState("");

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return datasets.filter((row) => !needle || row.condition_id.toLowerCase().includes(needle));
  }, [datasets, query]);

  const loadData = useCallback(async () => {
    const catalog = await client.request<{ markets: Dataset[] }>("/api/v1/historical-replay/datasets?limit=300");
    setDatasets(catalog.markets ?? []);
    const list = await client.request<{ runs: RunRow[] }>("/api/v1/historical-replay");
    setRuns(list.runs ?? []);
  }, [client]);

  useEffect(() => {
    void loadData();
    const timer = setInterval(() => void loadData(), 4000);
    return () => clearInterval(timer);
  }, [loadData]);

  async function pickMarket(condition: string) {
    setSelected(condition);
    const row = await client.request<{
      yes_token_id: string;
      no_token_id?: string | null;
      first_ms?: number | null;
      last_ms?: number | null;
      end_ts_sec?: number | null;
    }>(`/api/v1/historical-data/markets/${encodeURIComponent(condition)}`);
    setYesToken(row.yes_token_id || "");
    setNoToken(row.no_token_id || "");
    if (row.first_ms) setFromMs(String(row.first_ms));
    if (row.last_ms) setToMs(String(row.last_ms));
    if (row.end_ts_sec) setEndTs(String(row.end_ts_sec));
  }

  async function createRun(event: FormEvent) {
    event.preventDefault();
    setMessage("");
    if (!selected || !yesToken || !noToken || !endTs) {
      setMessage("Pick a dataset with YES/NO tokens and end time.");
      return;
    }
    const body = {
      capital,
      markets: [
        {
          condition_id: selected,
          yes_token: yesToken,
          no_token: noToken,
          end_ts: Number(endTs),
        },
      ],
      from_ms: fromMs ? Number(fromMs) : undefined,
      to_ms: toMs ? Number(toMs) : undefined,
      playback_speed: "max",
    };
    const created = await client.request<{ id: string }>("/api/v1/historical-replay", {
      method: "POST",
      body: JSON.stringify(body),
    });
    await client.request(`/api/v1/historical-replay/${created.id}/ready`, { method: "POST", body: "{}" });
    await client.request(`/api/v1/historical-replay/${created.id}/run`, { method: "POST", body: "{}" });
    setActiveId(created.id);
    setMessage(`Replay ${created.id} queued. Worker will pick it up.`);
    await loadData();
  }

  async function control(id: string, action: "pause" | "resume" | "stop") {
    await client.request(`/api/v1/historical-replay/${id}/${action}`, { method: "POST", body: "{}" });
    await loadData();
  }

  async function loadJournal(id: string) {
    setActiveId(id);
    const page = await client.request<{ items: JournalItem[] }>(`/api/v1/historical-replay/${id}/journal?limit=300`);
    setJournal(page.items ?? []);
    const audit = await client.request<{ items: DecisionItem[] }>(
      `/api/v1/historical-replay/${id}/decisions?limit=500${actionFilter ? `&action=${encodeURIComponent(actionFilter)}` : ""}`,
    );
    setDecisions(audit.items ?? []);
    const detail = await client.request<RunRow>(`/api/v1/historical-replay/${id}`);
    setRuns((prev) => {
      const rest = prev.filter((row) => row.id !== id);
      return [detail, ...rest];
    });
  }

  const active = runs.find((row) => row.id === activeId);

  return (
    <section className="panel">
      <h1>GDSM Historical Replay</h1>
      <p className="subtitle" style={{ maxWidth: 720 }}>
        Replay recorded market events through the GDSM engine using virtual capital. Uses captured Parquet and the same{" "}
        <code>gdsm::step</code> path as paper — no live CLOB orders.
      </p>
      {message && <p className="notice">{message}</p>}

      <div className="grid two">
        <div>
          <h2>Datasets</h2>
          <input
            placeholder="Filter condition id…"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            aria-label="Filter markets"
          />
          <ul className="list compact">
            {visible.slice(0, 40).map((market) => (
              <li key={market.condition_id}>
                <button type="button" className="linkish" onClick={() => void pickMarket(market.condition_id)}>
                  {market.condition_id.slice(0, 12)}…
                </button>
                <span className="muted">
                  {market.events} events · {market.l2_ready ? "L2 ready" : "not ready"}
                  {market.gaps > 0 ? ` · ${market.gaps} gaps` : ""}
                </span>
              </li>
            ))}
          </ul>
          <p className="muted">
            Browse capture details on <Link href="/historical-data">Historical Data</Link>.
          </p>
        </div>

        <form onSubmit={createRun}>
          <h2>Configure replay</h2>
          <div>
            <SimpleFieldLabel htmlFor="hr-condition">Condition</SimpleFieldLabel>
            <input id="hr-condition" value={selected} onChange={(event) => setSelected(event.target.value)} required />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="hr-yes">YES token</SimpleFieldLabel>
            <input id="hr-yes" value={yesToken} onChange={(event) => setYesToken(event.target.value)} required />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="hr-no">NO token</SimpleFieldLabel>
            <input id="hr-no" value={noToken} onChange={(event) => setNoToken(event.target.value)} required />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="hr-capital">Virtual capital (USD)</SimpleFieldLabel>
            <input id="hr-capital" value={capital} onChange={(event) => setCapital(event.target.value)} required />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="hr-end">Market end (unix sec)</SimpleFieldLabel>
            <input id="hr-end" value={endTs} onChange={(event) => setEndTs(event.target.value)} required />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="hr-from">From (ms)</SimpleFieldLabel>
            <input id="hr-from" value={fromMs} onChange={(event) => setFromMs(event.target.value)} />
            <span className="muted">{fmtMs(fromMs ? Number(fromMs) : null)}</span>
          </div>
          <div>
            <SimpleFieldLabel htmlFor="hr-to">To (ms)</SimpleFieldLabel>
            <input id="hr-to" value={toMs} onChange={(event) => setToMs(event.target.value)} />
            <span className="muted">{fmtMs(toMs ? Number(toMs) : null)}</span>
          </div>
          <button type="submit">Create &amp; run replay</button>
        </form>
      </div>

      <h2>Runs</h2>
      <table className="data">
        <thead>
          <tr>
            <th>Status</th>
            <th>Progress</th>
            <th>Created</th>
            <th>Actions</th>
          </tr>
        </thead>
        <tbody>
          {runs.map((row) => (
            <tr key={row.id}>
              <td>
                <button type="button" className="linkish" onClick={() => void loadJournal(row.id)}>
                  {row.status}
                </button>
                {row.status === "completed" && (
                  <>
                    {" · "}
                    <Link href={`/historical-replay/${row.id}`}>Analytics report</Link>
                  </>
                )}
              </td>
              <td>
                {row.progress?.completed_steps ?? 0} / {row.progress?.total_steps ?? "?"}
              </td>
              <td>{new Date(row.created_at).toLocaleString()}</td>
              <td className="row-actions">
                {row.status === "running" && (
                  <button type="button" onClick={() => void control(row.id, "pause")}>
                    Pause
                  </button>
                )}
                {row.status === "paused" && (
                  <button type="button" onClick={() => void control(row.id, "resume")}>
                    Resume
                  </button>
                )}
                {["running", "paused", "ready"].includes(row.status) && (
                  <button type="button" onClick={() => void control(row.id, "stop")}>
                    Stop
                  </button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>

      {active?.report && (
        <div className="panel inset">
          <h3>Results — {active.status}</h3>
          <p>
            Initial: {String((active.report as { initial_capital?: string }).initial_capital ?? "—")} → Final:{" "}
            {String((active.report as { final_capital?: string }).final_capital ?? "—")} · PnL:{" "}
            {String((active.report as { net_pnl?: string }).net_pnl ?? "—")} · ROI:{" "}
            {String((active.report as { roi?: string }).roi ?? "—")}
          </p>
          <p className="muted">
            Orders {(active.report as { orders?: number }).orders ?? 0} · Fills {(active.report as { fills?: number }).fills ?? 0} ·
            Merges {(active.report as { merges?: number }).merges ?? 0}
          </p>
        </div>
      )}

      {activeId && (
        <div className="panel inset">
          <h3>Decision audit</h3>
          <div className="row-actions">
            <input
              placeholder="Search decision id / reason…"
              value={decisionFilter}
              onChange={(event) => setDecisionFilter(event.target.value)}
              aria-label="Search decisions"
            />
            <select value={actionFilter} onChange={(event) => setActionFilter(event.target.value)} aria-label="Action filter">
              <option value="">All actions</option>
              <option value="REJECT">REJECT</option>
              <option value="HOLD">HOLD</option>
              <option value="PLACE_BID_YES">PLACE_BID_YES</option>
              <option value="PLACE_BID_NO">PLACE_BID_NO</option>
              <option value="FILL_YES">FILL_YES</option>
              <option value="FILL_NO">FILL_NO</option>
              <option value="MERGE">MERGE</option>
              <option value="MERGE_REJECT">MERGE_REJECT</option>
            </select>
            <button type="button" onClick={() => void loadJournal(activeId)}>
              Refresh audit
            </button>
            <button
              type="button"
              onClick={() =>
                void client
                  .request<{ body?: string; items?: unknown }>(
                    `/api/v1/historical-replay/${activeId}/decisions/export?format=csv`,
                  )
                  .then((body) => {
                    if (body.body) navigator.clipboard?.writeText(body.body);
                  })
              }
            >
              Copy CSV export
            </button>
          </div>
          <table className="data">
            <thead>
              <tr>
                <th>ID</th>
                <th>Action</th>
                <th>Time (s)</th>
                <th>Reason</th>
                <th>Equity Δ</th>
              </tr>
            </thead>
            <tbody>
              {decisions
                .filter((row) => {
                  const needle = decisionFilter.trim().toLowerCase();
                  if (!needle) return true;
                  return (
                    row.decision_id.toLowerCase().includes(needle) ||
                    (row.payload.decision_reason ?? "").toLowerCase().includes(needle)
                  );
                })
                .slice(0, 200)
                .map((row) => {
                  const before = row.payload.state_before?.capital.equity ?? "—";
                  const after = row.payload.state_after?.capital.equity ?? "—";
                  return (
                    <tr key={row.decision_id}>
                      <td>
                        <button type="button" className="linkish" onClick={() => setOpenDecision(row.decision_id)}>
                          {row.decision_id}
                        </button>
                      </td>
                      <td>{row.action}</td>
                      <td>{row.historical_ts}</td>
                      <td>{row.payload.decision_reason ?? "—"}</td>
                      <td>
                        {before} → {after}
                      </td>
                    </tr>
                  );
                })}
            </tbody>
          </table>
          {openDecision && (
            <details open>
              <summary>Decision {openDecision}</summary>
              <pre className="mono small">
                {JSON.stringify(decisions.find((row) => row.decision_id === openDecision)?.payload ?? {}, null, 2)}
              </pre>
            </details>
          )}
        </div>
      )}

      {journal.length > 0 && (
        <>
          <h3>Step journal ({journal.length})</h3>
          <table className="data">
            <thead>
              <tr>
                <th>Second</th>
                <th>YES mid</th>
                <th>NO mid</th>
                <th>Fills</th>
                <th>Merges</th>
                <th>Balance</th>
                <th>Notes</th>
              </tr>
            </thead>
            <tbody>
              {journal.map((row) => (
                <tr key={row.step_index}>
                  <td>{row.event_ts}</td>
                  <td>{row.payload.yes_mid ?? "—"}</td>
                  <td>{row.payload.no_mid ?? "—"}</td>
                  <td>{row.payload.fills ?? 0}</td>
                  <td>{row.payload.merges ?? 0}</td>
                  <td>{row.payload.balance_after ?? "—"}</td>
                  <td>{(row.payload.notes ?? []).join("; ") || (row.payload.placed ?? []).join(", ")}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
    </section>
  );
}