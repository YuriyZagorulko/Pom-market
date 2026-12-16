"use client";

import Link from "next/link";
import { useParams, useRouter, useSearchParams } from "next/navigation";
import { FormEvent, useState } from "react";
import { Desk, useResource } from "@/components/desk";
import {
  AUTOMATIC_EMPTY_UNIVERSE_HINT,
  canStartPaper,
  canStopPaper,
  EMPTY_UNIVERSE_START_HINT,
  isPaperRunning,
  parseSelectionMode,
  startPaperLabel,
  stopPaperLabel,
  type GdsmPaperBusy,
} from "@/lib/gdsm-paper-controls";
import { useSession } from "@/lib/session";
import {
  exposureLimitRows,
  exposureLimitsHeadline,
  isDynamicLimitKey,
  type ExposureLimitsView,
} from "@/lib/gdsm-exposure-limits";
import {
  SCAN_INTERVAL_HELP,
  inactiveReason,
  inputBounds,
  replacementRows,
  settingsError,
} from "@/lib/gdsm-settings";

type CompareResult = {
  frames: number;
  modes: Array<{ mode: string; realized_pnl: string; equity: string; max_drawdown: string; merges: number; fills: number; unpaired: string }>;
  note: string;
};

type MarketDiag = {
  condition_id?: string;
  title?: string;
  event_group?: string;
  phase?: string;
  lifecycle?: string;
  unpaired_cost?: string;
  residual_age_secs?: number | null;
  quote_block?: { action?: string; reason?: string } | null;
  last_residual?: { action?: string; decision?: string; rejection_reason?: string; policy?: string; sim_mode?: string; estimated_pair_cost?: string; expected_pair_profit?: string; estimated_unwind_pnl?: string; sell_roi?: string; rejected?: string[]; next_review_secs?: number } | null;
  mark?: {
    mid_value?: string | null;
    executable_bid_value?: string | null;
    unwind_proceeds_after_fees?: string | null;
    unavailable?: boolean;
  } | null;
};

type Detail = {
  archived?: boolean;
  deleted_at?: string;
  diagnostics?: {
    performance?: Record<string, unknown>;
    markets?: MarketDiag[];
    residual_policy?: string;
    exposure_limits?: ExposureLimitsView;
  };
  strategy: {
    id: string;
    name: string;
    status: string;
    quote_mode: string;
    sim_mode: string;
    bankroll_usd: string;
    available_cash_usd: string;
    reserved_cash_usd: string;
    invested_capital_usd: string;
    realized_pnl_usd: string;
    peak_equity_usd: string;
    max_drawdown_usd: string;
    config: Record<string, unknown>;
    engine_state: {
      engine: {
        capital: { available: string; reserved: string; invested: string; realized: string; bankroll: string };
        markets: Record<string, {
          title: string;
          event_group?: string;
          yes_shares: string;
          no_shares: string;
          yes_cost: string;
          no_cost: string;
          merged_shares: string;
          realized: string;
          unpaired_since: number | null;
          phase?: string;
          last_residual?: { action?: string; decision?: string; rejection_reason?: string; policy?: string; sim_mode?: string; estimated_pair_cost?: string; expected_pair_profit?: string; estimated_unwind_pnl?: string; sell_roi?: string; rejected?: string[]; next_review_secs?: number } | null;
        }>;
        quote_blocks?: Record<string, { action?: string; reason?: string }>;
        marks?: Record<string, {
          mid_value?: string | null;
          executable_bid_value?: string | null;
          unwind_proceeds_after_fees?: string | null;
          unavailable?: boolean;
        }>;
        orders: Array<{ id: string; condition_id: string; leg: string; side?: string; limit: string; original_shares: string; filled_shares: string; status: string }>;
        cancel_meta?: Record<string, { class?: string; reason?: string }>;
        merges: Array<{ id: string; condition_id: string; shares: string; pnl: string; collateral: string }>;
        fills: Array<{ id: string; leg: string; price: string; shares: string; quality: string }>;
        regime: string;
        stats?: {
          refusals?: Record<string, number>;
          cancelled?: number;
          second_leg_secs?: number[];
          max_unpaired_usd?: string;
          markets_paired?: number;
          markets_one_sided?: number;
          merge_shares?: string;
          merge_cost?: string;
          merge_pnl?: string;
        };
      };
      universe: Array<{ condition_id: string; title: string; event_group: string; yes_token: string; no_token: string; end_ts: number; tags: string[] }>;
    };
  };
  journal: Array<{ kind: string; payload: Record<string, unknown>; at: string }>;
};

type AutoAdmissionPolicy = {
  minimum_tier: string;
  requires_tape_quality: string;
  requires_pair_economics: boolean;
  excludes_hard_reject: boolean;
  note?: string;
};

type SelectionStatus = {
  selection_mode: string;
  surface_label: string;
  auto_admission?: AutoAdmissionPolicy;
  active_markets: number;
  max_active_markets: number;
  scan_interval_secs: number;
  last_scan_at: string | null;
  next_scan_at: string | null;
  consecutive_scan_failures: number;
  lifecycle: { scan_in_progress?: boolean };
  counts: { admitted: number; rejected_or_skipped: number; decision_rows: number; window_hours?: number };
  last_run?: { status: string; error?: string | null; stats?: Record<string, unknown> } | null;
  recent_decisions: Array<{
    condition_id: string;
    action: string;
    tier?: string | null;
    score?: string | number | null;
    detail?: Record<string, unknown>;
    at: string;
  }>;
};

export default function Page() {
  return (
    <Desk>
      <Detail />
    </Desk>
  );
}

function Detail() {
  const params = useParams<{ id: string }>();
  const router = useRouter();
  const searchParams = useSearchParams();
  const archivedView = searchParams.get("archived") === "1";
  const id = params.id;
  const detailPath = archivedView
    ? `/api/v1/gdsm/archived/${id}`
    : `/api/v1/gdsm/${id}?live=true`;
  const { data, error, reload } = useResource<Detail>(detailPath, { refreshMs: archivedView ? 0 : 8000 });
  const selectionMode = parseSelectionMode(data?.strategy.config);
  const { data: selectionStatus, reload: reloadSelection } = useResource<SelectionStatus>(
    `/api/v1/gdsm/${id}/selection`,
    {
      refreshMs: 10000,
      enabled:
        !archivedView
        && (selectionMode === "automatic" || isPaperRunning(data?.strategy.status ?? "")),
    },
  );
  const { client } = useSession();
  const [message, setMessage] = useState("");
  const [paperBusy, setPaperBusy] = useState<GdsmPaperBusy>(null);
  const [deleteBusy, setDeleteBusy] = useState(false);
  const [scan, setScan] = useState<Array<Record<string, unknown>>>([]);
  const [frames, setFrames] = useState("");
  const [comparison, setComparison] = useState<CompareResult | null>(null);

  async function act(path: string, body?: unknown, method: "POST" | "PATCH" = "POST") {
    setMessage("");
    try {
      await client.request(path, {
        method,
        body: body !== undefined ? JSON.stringify(body) : method === "POST" ? "{}" : undefined,
      });
      reload();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : "request failed");
    }
  }

  async function startPaper() {
    const status = data?.strategy.status ?? "draft";
    const universeLen = data?.strategy.engine_state.universe.length ?? 0;
    const mode = parseSelectionMode(data?.strategy.config);
    if (!canStartPaper(status, universeLen, paperBusy, mode)) return;
    setMessage("");
    setPaperBusy("start");
    try {
      await client.request(`/api/v1/gdsm/${id}/start`, { method: "POST", body: "{}" });
      await reload();
      reloadSelection();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : "request failed");
    } finally {
      setPaperBusy(null);
    }
  }

  async function deleteStrategy() {
    if (deleteBusy || archivedView) return;
    const s = data?.strategy;
    const invested = Number(s?.invested_capital_usd ?? 0);
    const engineMarkets = s?.engine_state.engine.markets ?? {};
    const hasInventory = Object.values(engineMarkets).some(
      (m) => Number(m.yes_shares) > 0 || Number(m.no_shares) > 0,
    );
    const reserved = Number(s?.reserved_cash_usd ?? 0);
    let confirmText =
      "Archive this GDSM paper strategy? It will disappear from the active list and cannot trade again. Resting paper orders on this strategy are cancelled and reserved cash is released back to available. Inventory, invested capital, fills, merges, and journal history stay in the archived record (nothing is liquidated).";
    if (invested > 0 || hasInventory || reserved > 0) {
      confirmText +=
        "\n\nThis strategy still has invested capital and/or inventory. Archiving does not merge or sell positions — review them later under Archived strategies (read-only).";
    }
    if (!window.confirm(confirmText)) {
      return;
    }
    setMessage("");
    setDeleteBusy(true);
    try {
      await client.request(`/api/v1/gdsm/${id}`, { method: "DELETE" });
      router.push("/gdsm");
      router.refresh();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : "delete failed");
    } finally {
      setDeleteBusy(false);
    }
  }

  async function stopPaper() {
    const status = data?.strategy.status ?? "draft";
    if (!canStopPaper(status, paperBusy)) return;
    if (!window.confirm("Stop Paper cancels every resting order on this strategy, on every market, not only the one on screen.")) {
      return;
    }
    setMessage("");
    setPaperBusy("stop");
    try {
      await client.request(`/api/v1/gdsm/${id}/stop`, { method: "POST", body: "{}" });
      await reload();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : "request failed");
    } finally {
      setPaperBusy(null);
    }
  }

  async function addMarket(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    const tags = String(form.get("tags") || "geopolitics").split(",").map((t) => t.trim()).filter(Boolean);
    await act(`/api/v1/gdsm/${id}/markets`, {
      condition_id: String(form.get("condition_id") || ""),
      event_group: String(form.get("event_group") || "manual"),
      title: String(form.get("title") || ""),
      yes_token: String(form.get("yes_token") || ""),
      no_token: String(form.get("no_token") || ""),
      end_ts: Number(form.get("end_ts") || 0),
      tags,
      neg_risk: false,
      closed: false,
    });
  }

  if (error) return <p className="error">{error}</p>;
  if (!data) return <p>Loading…</p>;
  const s = data.strategy;
  const dynamicLimits = Boolean(s.config.exposure_limits_pct);
  // Shown under a field the engine does not read under the strategy's current policy.
  const inactiveNote = (key: string) => {
    const reason = inactiveReason(s.config, key);
    return reason ? <p className="muted">{reason}</p> : null;
  };
  const smartReplacement = replacementRows(s.config);
  const engine = s.engine_state.engine;
  const markets = Object.entries(engine.markets ?? {});
  const unpaired = markets.filter(([, m]) => Number(m.yes_shares) !== Number(m.no_shares) && (Number(m.yes_shares) > 0 || Number(m.no_shares) > 0));
  const equity = Number(s.available_cash_usd) + Number(s.reserved_cash_usd) + Number(s.invested_capital_usd);
  const roi = Number(s.bankroll_usd) ? (Number(s.realized_pnl_usd) / Number(s.bankroll_usd)) * 100 : 0;
  const universeLen = s.engine_state.universe.length;
  const selectionModeLive = parseSelectionMode(s.config);
  const startEnabled = canStartPaper(s.status, universeLen, paperBusy, selectionModeLive);
  const stopEnabled = canStopPaper(s.status, paperBusy);
  const showManualEmptyHint = !isPaperRunning(s.status) && universeLen === 0 && selectionModeLive !== "automatic";
  const showAutomaticEmptyHint = !isPaperRunning(s.status) && universeLen === 0 && selectionModeLive === "automatic";
  const tradingStatusLabel = archivedView
    ? "Archived (read-only)"
    : (selectionStatus?.surface_label ?? s.status);

  return (
    <section className="gdsm-detail">
      <p><Link href="/gdsm">← GDSM</Link></p>
      <h1>{s.name}</h1>
      {archivedView && (
        <p className="error" role="status">
          Archived
          {data.deleted_at ? ` · ${new Date(data.deleted_at).toLocaleString()}` : ""}
          {" — "}
          Read-only. Trading, scans, and edits are disabled; financial history and inventory are preserved.
        </p>
      )}
      <p className="gdsm-hero-meta">
        {tradingStatusLabel} · {selectionModeLive} selection · {s.quote_mode} · {s.sim_mode} · regime {engine.regime}
      </p>
      {!archivedView && (
        <div className="gdsm-actions">
          <button type="button" disabled={!startEnabled} onClick={() => void startPaper()}>
            {startPaperLabel(s.status, paperBusy)}
          </button>
          <button type="button" className="danger" disabled={!stopEnabled} onClick={() => void stopPaper()}>
            {stopPaperLabel(s.status, paperBusy)}
          </button>
          <button type="button" className="danger" disabled={deleteBusy} onClick={() => void deleteStrategy()}>
            {deleteBusy ? "Archiving…" : "Delete strategy"}
          </button>
        </div>
      )}
      {!archivedView && showManualEmptyHint && <p className="muted">{EMPTY_UNIVERSE_START_HINT}</p>}
      {!archivedView && showAutomaticEmptyHint && <p className="muted">{AUTOMATIC_EMPTY_UNIVERSE_HINT}</p>}
      {!archivedView && (
        <p className="muted">
          Delete strategy archives the row (optional residual inventory stays). Stop Paper and Remove cancel resting orders on this strategy only — not other strategies.
        </p>
      )}
      {message && <p>{message}</p>}

      {!archivedView && (
      <>
      <h2>Market selection mode</h2>
      <div className="panel gdsm-section">
        <p className="muted">
          Manual: only markets you add are traded. Automatic: the worker admits markets with tier Good or Excellent, dual_confirmed tape, and passing pair economics — tier alone is not enough.
        </p>
        <form
          className="form-grid"
          onSubmit={async (event) => {
            event.preventDefault();
            const form = new FormData(event.currentTarget);
            const mode = String(form.get("selection_mode") || "manual");
            const config: Record<string, unknown> = { ...s.config, selection_mode: mode };
            // An empty field keeps the stored value; the server refuses anything outside the bounds.
            config.selection_scan_interval_secs = Number(
              form.get("selection_scan_interval_secs") || s.config.selection_scan_interval_secs,
            );
            config.selection_auto_max_adds_per_scan = Number(
              form.get("selection_auto_max_adds_per_scan") ?? s.config.selection_auto_max_adds_per_scan,
            );
            const invalid = settingsError(config);
            if (invalid) {
              setMessage(invalid);
              return;
            }
            await act(`/api/v1/gdsm/${id}`, { config }, "PATCH");
            reloadSelection();
          }}
        >
          <label className="gdsm-check">
            <input
              type="radio"
              name="selection_mode"
              value="manual"
              defaultChecked={selectionModeLive === "manual"}
              disabled={isPaperRunning(s.status)}
            />
            <span>
              <strong>Manual Selection</strong> — Select markets manually. Only selected markets will be traded.
            </span>
          </label>
          <label className="gdsm-check">
            <input
              type="radio"
              name="selection_mode"
              value="automatic"
              defaultChecked={selectionModeLive === "automatic"}
              disabled={isPaperRunning(s.status)}
            />
            <span>
              <strong>Automatic Selection</strong> — GDSM automatically discovers, evaluates and adds eligible markets while the strategy is running.
            </span>
          </label>
          <div className="form-field">
            <label className="simple-field-label" htmlFor="gdsm-scan-interval">Scan interval (seconds)</label>
            <input
              id="gdsm-scan-interval"
              name="selection_scan_interval_secs"
              type="number"
              {...inputBounds("selection_scan_interval_secs")}
              defaultValue={String(s.config.selection_scan_interval_secs ?? 900)}
              disabled={isPaperRunning(s.status)}
              aria-describedby="gdsm-scan-interval-help"
            />
            <p id="gdsm-scan-interval-help" className="muted">{SCAN_INTERVAL_HELP}</p>
          </div>
          <div className="form-field">
            <label className="simple-field-label" htmlFor="gdsm-max-adds">Max markets added per scan</label>
            <input
              id="gdsm-max-adds"
              name="selection_auto_max_adds_per_scan"
              type="number"
              {...inputBounds("selection_auto_max_adds_per_scan")}
              defaultValue={String(s.config.selection_auto_max_adds_per_scan ?? 3)}
              disabled={isPaperRunning(s.status)}
            />
          </div>
          <button type="submit" disabled={isPaperRunning(s.status)}>
            Save selection settings
          </button>
        </form>
      </div>

      {selectionStatus && (
        <>
          <h2>Market selection activity</h2>
          {selectionStatus.auto_admission && (
            <p className="muted">
              Auto-admission: tier {selectionStatus.auto_admission.minimum_tier} or better, tape{" "}
              {selectionStatus.auto_admission.requires_tape_quality}, pair economics required.{" "}
              {selectionStatus.auto_admission.note}
            </p>
          )}
          <div className="grid">
            <div className="card"><b>Selection status</b><div>{selectionStatus.surface_label}</div></div>
            {selectionStatus.auto_admission && (
              <div className="card">
                <b>Auto tier + tape</b>
                <div>
                  {selectionStatus.auto_admission.minimum_tier}+ · {selectionStatus.auto_admission.requires_tape_quality}
                </div>
              </div>
            )}
            <div className="card"><b>Active markets</b><div>{selectionStatus.active_markets} / {selectionStatus.max_active_markets || "∞"}</div></div>
            <div className="card"><b>Admitted (all time)</b><div>{selectionStatus.counts.admitted}</div></div>
            <div className="card"><b>Skipped / rejected rows (last {selectionStatus.counts.window_hours ?? 24} h)</b><div>{selectionStatus.counts.rejected_or_skipped}</div></div>
            <div className="card"><b>Scan pause (worker)</b><div>{selectionStatus.scan_interval_secs} s</div></div>
            <div className="card"><b>Last scan</b><div>{selectionStatus.last_scan_at ? new Date(selectionStatus.last_scan_at).toLocaleString() : "—"}</div></div>
            <div className="card"><b>Next scan (est.)</b><div>{selectionStatus.next_scan_at ? new Date(selectionStatus.next_scan_at).toLocaleString() : selectionStatus.lifecycle.scan_in_progress ? "In progress" : "—"}</div></div>
            <div className="card"><b>Scan failures</b><div>{selectionStatus.consecutive_scan_failures}</div></div>
          </div>
          {selectionStatus.last_run?.error && (
            <p className="error">Last scan error: {selectionStatus.last_run.error}</p>
          )}
          <h3>Recent selection decisions</h3>
          {!selectionStatus.recent_decisions.length && <p className="muted">No selection decisions yet.</p>}
          <ul className="gdsm-list">
            {selectionStatus.recent_decisions.slice(0, 15).map((d) => (
              <li key={`${d.condition_id}-${d.at}-${d.action}`} className="gdsm-list-row">
                <span>
                  {d.action} · {d.tier ?? "—"} · score {d.score ?? "—"} · <code>{d.condition_id.slice(0, 12)}…</code> · {new Date(d.at).toLocaleString()}
                </span>
              </li>
            ))}
          </ul>
        </>
      )}
      </>
      )}

      <h2>Portfolio</h2>
      <div className="grid">
        <div className="card"><b>Bankroll</b><div>{s.bankroll_usd}</div></div>
        <div className="card"><b>Available</b><div>{s.available_cash_usd}</div></div>
        <div className="card"><b>Reserved</b><div>{s.reserved_cash_usd}</div></div>
        <div className="card"><b>Invested</b><div>{s.invested_capital_usd}</div></div>
        <div className="card"><b>Realized</b><div>{s.realized_pnl_usd}</div></div>
        <div className="card"><b>Capital in residual</b><div>{String(data.diagnostics?.performance?.capital_tied_residual ?? "—")}</div></div>
        <div className="card"><b>Equity</b><div>{equity.toFixed(2)}</div></div>
        <div className="card"><b>ROI on bankroll</b><div>{roi.toFixed(2)}%</div></div>
        <div className="card"><b>Max drawdown</b><div>{s.max_drawdown_usd}</div></div>
      </div>

      <h2>Inventory</h2>
      {!markets.length && <p>No fills yet.</p>}
      {markets.map(([cid, m]) => {
        const yes = Number(m.yes_shares);
        const no = Number(m.no_shares);
        const paired = Math.min(yes, no);
        const avgYes = yes ? Number(m.yes_cost) / yes : 0;
        const avgNo = no ? Number(m.no_cost) / no : 0;
        const diag = data.diagnostics?.markets?.find((row) => row.condition_id === cid);
        const phase = diag?.lifecycle ?? m.phase ?? "—";
        const block = diag?.quote_block ?? engine.quote_blocks?.[cid];
        const mark = diag?.mark ?? engine.marks?.[cid];
        const residual = diag?.last_residual ?? m.last_residual;
        const waiting = phase.includes("second_leg") || phase === "one_sided" || phase === "residual_waiting";
        const residualish = phase.includes("residual") || phase.includes("manual");
        return (
          <div key={cid} className="card">
            <b>{m.title || cid}</b>
            <div className="gdsm-phase-row">
              <span className={`gdsm-phase gdsm-phase-${waiting ? "wait" : residualish ? "residual" : "active"}`}>{phase}</span>
              {m.event_group ? <span className="muted">{m.event_group}</span> : null}
            </div>
            <div>YES {m.yes_shares} @ {avgYes.toFixed(4)} · NO {m.no_shares} @ {avgNo.toFixed(4)}</div>
            <div>Paired {paired.toFixed(4)} · unpaired YES {Math.max(yes - paired, 0).toFixed(4)} · unpaired NO {Math.max(no - paired, 0).toFixed(4)}</div>
            <div>Pair cost {(yes && no) ? (avgYes + avgNo).toFixed(4) : "—"} · merged {m.merged_shares} · realized {m.realized}</div>
            <div className="muted">Waiting since {m.unpaired_since ? new Date(m.unpaired_since * 1000).toISOString() : "flat"}</div>
            <details className="gdsm-diag">
              <summary>Diagnostics</summary>
              <div>Why not quoting: {block ? `${block.action ?? ""} — ${block.reason ?? ""}` : "no quote block this tick"}</div>
              <div>Residual: {residual ? `${residual.decision ?? residual.action ?? "—"} (${residual.sim_mode ?? s.sim_mode}) ${residual.rejection_reason ?? ""}` : "n/a"}</div>
              {residual?.estimated_pair_cost != null && <div>Pair cost {String(residual.estimated_pair_cost)} · merge profit {String(residual.expected_pair_profit ?? "—")}</div>}
              {residual?.estimated_unwind_pnl != null && <div>Sell pnl {String(residual.estimated_unwind_pnl)} · roi {String(residual.sell_roi ?? "—")}</div>}
              {residual?.rejected?.length ? <div className="muted">Rejected: {residual.rejected.join(" | ")}</div> : null}
              {residual?.next_review_secs ? <div className="muted">Next review hint {residual.next_review_secs}s. The paper tick still re-reads the book every cycle.</div> : null}
              <div>
                Marks:
                {" "}
                mid {mark?.mid_value ?? "unavailable"}
                {" · "}
                executable bid {mark?.executable_bid_value ?? "unavailable"}
                {" · "}
                unwind after fees {mark?.unwind_proceeds_after_fees ?? "unavailable"}
              </div>
            </details>
          </div>
        );
      })}

      <h2>Stuck one-sided markets</h2>
      {!unpaired.length && <p>None.</p>}
      {unpaired.map(([cid, m]) => <div key={cid}>{m.title}: YES {m.yes_shares} / NO {m.no_shares}</div>)}

      <h2>Orders</h2>
      {(engine.orders ?? []).slice(-30).reverse().map((o) => {
        const meta = engine.cancel_meta?.[o.id];
        return (
          <div key={o.id}>
            {o.status} {o.side ?? "buy"} {o.leg} {o.filled_shares}/{o.original_shares} @ {o.limit} · {o.condition_id.slice(0, 10)}
            {meta ? ` · cancel ${meta.class ?? ""} ${meta.reason ?? ""}` : ""}
          </div>
        );
      })}

      <h2>Fills</h2>
      {(engine.fills ?? []).slice(-20).reverse().map((f) => (
        <div key={f.id}>{f.quality} {f.leg} {f.shares} @ {f.price}</div>
      ))}

      <h2>Analytics</h2>
      <div className="grid">
        <div className="card"><b>Markets that paired</b><div>{engine.stats?.markets_paired ?? 0}</div></div>
        <div className="card"><b>One-sided now</b><div>{engine.stats?.markets_one_sided ?? unpaired.length}</div></div>
        <div className="card"><b>Max unpaired</b><div>{engine.stats?.max_unpaired_usd ?? "0"}</div></div>
        <div className="card"><b>Cancelled</b><div>{engine.stats?.cancelled ?? 0}</div></div>
        <div className="card"><b>Avg pair cost</b><div>{(() => {
          const shares = Number(engine.stats?.merge_shares ?? 0);
          const cost = Number(engine.stats?.merge_cost ?? 0);
          return shares > 0 ? (cost / shares).toFixed(4) : "—";
        })()}</div></div>
        <div className="card"><b>Net edge / share</b><div>{(() => {
          const shares = Number(engine.stats?.merge_shares ?? 0);
          const pnl = Number(engine.stats?.merge_pnl ?? 0);
          return shares > 0 ? (pnl / shares).toFixed(4) : "—";
        })()}</div></div>
        <div className="card"><b>Avg time to second leg</b><div>{(() => {
          const rows = engine.stats?.second_leg_secs ?? [];
          if (!rows.length) return "—";
          return `${Math.round(rows.reduce((a, b) => a + b, 0) / rows.length)}s`;
        })()}</div></div>
        <div className="card"><b>Executable liquidation</b><div>{String(data.diagnostics?.performance?.executable_liquidation ?? "unavailable")}</div></div>
        <div className="card"><b>Unwind proceeds</b><div>{String(data.diagnostics?.performance?.unwind_proceeds ?? "unavailable")}</div></div>
        <div className="card"><b>Capital utilization</b><div>{String(data.diagnostics?.performance?.capital_utilization ?? "—")}</div></div>
      </div>
      <div className="grid">
        <div className="card"><b>Recent fills</b><div>{(engine.fills ?? []).length}</div></div>
        <div className="card"><b>Recent confirmed</b><div>{(engine.fills ?? []).filter((f) => f.quality === "confirmed_through").length}</div></div>
        <div className="card"><b>Recent estimated</b><div>{(engine.fills ?? []).filter((f) => f.quality !== "confirmed_through").length}</div></div>
        <div className="card"><b>One-sided markets</b><div>{unpaired.length}</div></div>
        <div className="card"><b>Recent merges</b><div>{(engine.merges ?? []).length}</div></div>
        <div className="card"><b>Open orders</b><div>{(engine.orders ?? []).filter((o) => o.status === "open" || o.status === "partial" || o.status === "cancel_pending").length}</div></div>
      </div>

      <h2>Recent merges</h2>
      <div className="gdsm-stack">
        {(engine.merges ?? []).slice(-20).reverse().map((m) => (
          <div key={m.id}>{m.shares} shares · collateral {m.collateral} · pnl {m.pnl}</div>
        ))}
      </div>

      <h2>Selected markets</h2>
      <div className="panel gdsm-section">
        {!s.engine_state.universe.length && <p className="muted">No markets selected.</p>}
        <ul className="gdsm-list">
          {s.engine_state.universe.map((m) => (
            <li key={m.condition_id} className="gdsm-list-row">
              <span className="gdsm-row-main">
                {m.title} · {m.event_group} · <code>{m.condition_id.slice(0, 12)}…</code>
              </span>
              {!archivedView && (
                <button
                  type="button"
                  className="ghost danger"
                  onClick={() => {
                    if (!window.confirm("Remove cancels every resting order on this strategy, including markets you are keeping.")) return;
                    void client.request(`/api/v1/gdsm/${id}/markets/${m.condition_id}`, { method: "DELETE" }).then(() => reload());
                  }}
                >
                  Remove
                </button>
              )}
            </li>
          ))}
        </ul>
      </div>

      {!archivedView && (
      <>
      <h2>Add market</h2>
      <form onSubmit={addMarket} className="panel gdsm-section form-grid">
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-condition_id">Condition ID</label>
          <input id="gdsm-condition_id" name="condition_id" required />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-title">Title</label>
          <input id="gdsm-title" name="title" required />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-event_group">Event group</label>
          <input id="gdsm-event_group" name="event_group" defaultValue="manual" />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-yes_token">YES token</label>
          <input id="gdsm-yes_token" name="yes_token" required />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-no_token">NO token</label>
          <input id="gdsm-no_token" name="no_token" required />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-end_ts">End unix seconds</label>
          <input id="gdsm-end_ts" name="end_ts" required />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-tags">Tags</label>
          <input id="gdsm-tags" name="tags" defaultValue="geopolitics" />
        </div>
        <div className="form-grid-actions">
          <button type="submit">Add</button>
        </div>
      </form>

      <h2>Scanner</h2>
      <div className="panel gdsm-section">
        <p className="muted">A quote is not an arbitrage signal. Pair cost uses the bid we would rest and, for the second leg, the ask we would have to pay.</p>
        <div className="form-grid-actions">
          <button
            type="button"
            onClick={async () => {
              const config = { ...s.config, all_binary: true };
              const result = await client.request<{ markets: Array<Record<string, unknown>> }>("/api/v1/gdsm/scan", { method: "POST", body: JSON.stringify({ config }) });
              setScan(result.markets ?? []);
            }}
          >
            Scan binary markets
          </button>
          <button
            type="button"
            className="ghost"
            onClick={async () => {
              const result = await client.request<{ markets: Array<Record<string, unknown>> }>("/api/v1/gdsm/scan", { method: "POST", body: JSON.stringify({ config: s.config }) });
              setScan(result.markets ?? []);
            }}
          >
            Scan saved categories
          </button>
        </div>
        {!!scan.length && (
          <ul className="gdsm-list">
            {scan.slice(0, 20).map((m) => (
              <li key={String(m.condition_id)} className="gdsm-list-row">
                <span className="gdsm-row-main">{String(m.title)}</span>
                <button type="button" className="ghost" onClick={() => act(`/api/v1/gdsm/${id}/markets`, m)}>Use</button>
              </li>
            ))}
          </ul>
        )}
      </div>

      <h2>Limits</h2>
      {data.diagnostics?.exposure_limits && (
        <div className="panel gdsm-section">
          <h3>Unpaired exposure limits</h3>
          <p className="muted">{exposureLimitsHeadline(data.diagnostics.exposure_limits)}</p>
          <div className="cards">
            {exposureLimitRows(data.diagnostics.exposure_limits).map((row) => (
              <div key={row.label} className="card">
                <b>{row.label}</b>
                <div>{row.dollars}</div>
                <div className="muted">{row.share}</div>
              </div>
            ))}
          </div>
        </div>
      )}
      <form
        className="panel gdsm-section form-grid"
        onSubmit={(event) => {
          event.preventDefault();
          const form = new FormData(event.currentTarget);
          const config: Record<string, unknown> = { ...s.config };
          for (const key of [
            "reserve_ratio",
            "max_deployed_usd",
            "min_clip_usd",
            "max_clip_usd",
            "max_pair_cost",
            "min_net_edge",
            "max_unpaired_per_market_usd",
            "max_unpaired_total_usd",
            "max_event_group_unpaired_usd",
            "min_liquidity_usd",
            "min_depth_usd",
            "max_spread",
            "max_volatility",
            "event_jump",
            "trend_volatility",
            "merge_fee_per_share",
            "max_daily_loss_usd",
          ]) {
            // Dynamic limits: the server derives these from the bankroll; keep the stored value.
            if (isDynamicLimitKey(dynamicLimits, key)) continue;
            config[key] = String(form.get(key) || "");
          }
          config.horizon_min_days = Number(form.get("horizon_min_days"));
          config.horizon_max_days = Number(form.get("horizon_max_days"));
          config.fee_bps = Number(form.get("fee_bps"));
          config.capital_cost_bps = Number(form.get("capital_cost_bps"));
          config.second_leg_timeout_secs = Number(form.get("second_leg_timeout_secs"));
          config.residual_policy = String(form.get("residual_policy") || s.config.residual_policy || "manual_review");
          config.unwind_enabled = form.get("unwind_enabled") === "on";
          config.unwind_max_loss_usd = String(form.get("unwind_max_loss_usd") || s.config.unwind_max_loss_usd || "0");
          config.unwind_max_fraction = String(form.get("unwind_max_fraction") || s.config.unwind_max_fraction || "1");
          config.min_meaningful_improve_ticks = String(form.get("min_meaningful_improve_ticks") || s.config.min_meaningful_improve_ticks || "2");
          config.reprice_hysteresis_ticks = String(form.get("reprice_hysteresis_ticks") || s.config.reprice_hysteresis_ticks || "1");
          config.include_elections = form.get("include_elections") === "on";
          config.all_binary = form.get("all_binary") === "on";
          config.max_open_orders = Number(form.get("max_open_orders") || 0);
          config.max_concurrent_markets = Number(form.get("max_concurrent_markets") || 0);
          const invalid = settingsError(config);
          if (invalid) {
            setMessage(invalid);
            return;
          }
          void act(`/api/v1/gdsm/${id}`, { config }, "PATCH");
        }}
      >
        {(
          [
            ["reserve_ratio", "Reserve ratio"],
            ["max_deployed_usd", "Max deployed"],
            ["min_clip_usd", "Min clip"],
            ["max_clip_usd", "Max clip"],
            ["max_pair_cost", "Max pair cost"],
            ["min_net_edge", "Min net edge"],
            ["max_unpaired_per_market_usd", "Max unpaired / market"],
            ["max_unpaired_total_usd", "Max unpaired total"],
            ["max_event_group_unpaired_usd", "Max unpaired / event"],
            ["min_liquidity_usd", "Min liquidity"],
            ["min_depth_usd", "Min depth"],
            ["max_spread", "Max spread"],
            ["max_volatility", "Max volatility"],
            ["event_jump", "Event jump"],
            ["trend_volatility", "Trend volatility"],
            ["merge_fee_per_share", "Merge fee / share"],
            ["max_daily_loss_usd", "Max daily loss"],
          ] as const
        ).map(([key, label]) => (
          <div key={key} className="form-field">
            <label className="simple-field-label" htmlFor={`gdsm-limit-${key}`}>{label}</label>
            <input
              id={`gdsm-limit-${key}`}
              name={key}
              type="number"
              {...inputBounds(key)}
              defaultValue={String(s.config[key] ?? "")}
              readOnly={isDynamicLimitKey(dynamicLimits, key)}
              title={isDynamicLimitKey(dynamicLimits, key) ? "Derived from the bankroll (dynamic exposure limits)" : undefined}
            />
          </div>
        ))}
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-horizon_min_days">Horizon min days</label>
          <input id="gdsm-horizon_min_days" name="horizon_min_days" type="number" {...inputBounds("horizon_min_days")} defaultValue={String(s.config.horizon_min_days ?? "")} />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-horizon_max_days">Horizon max days</label>
          <input id="gdsm-horizon_max_days" name="horizon_max_days" type="number" {...inputBounds("horizon_max_days")} defaultValue={String(s.config.horizon_max_days ?? "")} />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-fee_bps">Fee bps</label>
          <input id="gdsm-fee_bps" name="fee_bps" type="number" {...inputBounds("fee_bps")} defaultValue={String(s.config.fee_bps ?? 0)} />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-capital_cost_bps">Capital cost bps</label>
          <input id="gdsm-capital_cost_bps" name="capital_cost_bps" type="number" {...inputBounds("capital_cost_bps")} defaultValue={String(s.config.capital_cost_bps ?? 0)} />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-second_leg_timeout_secs">Second-leg timeout seconds</label>
          <input id="gdsm-second_leg_timeout_secs" name="second_leg_timeout_secs" type="number" {...inputBounds("second_leg_timeout_secs")} defaultValue={String(s.config.second_leg_timeout_secs ?? "")} />
          {inactiveNote("second_leg_timeout_secs")}
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-residual_policy">Residual policy</label>
          <select id="gdsm-residual_policy" name="residual_policy" defaultValue={String(s.config.residual_policy ?? "manual_review")}>
            <option value="wait_for_second_leg">Wait for second leg</option>
            <option value="controlled_unwind">Controlled unwind (requires loss budget)</option>
            <option value="manual_review">Manual review</option>
          </select>
          {inactiveNote("residual_policy")}
        </div>
        <div className="form-field">
          <label className="gdsm-check">
            <input name="unwind_enabled" type="checkbox" defaultChecked={Boolean(s.config.unwind_enabled)} />
            <span>Enable paper unwind (never live)</span>
          </label>
          {inactiveNote("unwind_enabled")}
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-unwind_max_loss_usd">Unwind max loss USD</label>
          <input id="gdsm-unwind_max_loss_usd" name="unwind_max_loss_usd" type="number" {...inputBounds("unwind_max_loss_usd")} defaultValue={String(s.config.unwind_max_loss_usd ?? "0")} />
          {inactiveNote("unwind_max_loss_usd")}
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-unwind_max_fraction">Unwind max fraction</label>
          <input id="gdsm-unwind_max_fraction" name="unwind_max_fraction" type="number" {...inputBounds("unwind_max_fraction")} defaultValue={String(s.config.unwind_max_fraction ?? "1")} />
          {inactiveNote("unwind_max_fraction")}
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-min_meaningful_improve_ticks">Min reprice ticks</label>
          <input id="gdsm-min_meaningful_improve_ticks" name="min_meaningful_improve_ticks" type="number" {...inputBounds("min_meaningful_improve_ticks")} defaultValue={String(s.config.min_meaningful_improve_ticks ?? "2")} />
          {inactiveNote("min_meaningful_improve_ticks")}
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-reprice_hysteresis_ticks">Reprice hysteresis ticks</label>
          <input id="gdsm-reprice_hysteresis_ticks" name="reprice_hysteresis_ticks" type="number" {...inputBounds("reprice_hysteresis_ticks")} defaultValue={String(s.config.reprice_hysteresis_ticks ?? "1")} />
          {inactiveNote("reprice_hysteresis_ticks")}
        </div>
        <div className="form-field">
          <label className="gdsm-check">
            <input name="include_elections" type="checkbox" defaultChecked={Boolean(s.config.include_elections)} />
            <span>Include elections</span>
          </label>
        </div>
        <div className="form-field">
          <label className="gdsm-check">
            <input name="all_binary" type="checkbox" defaultChecked={Boolean(s.config.all_binary)} />
            <span>Any binary market</span>
          </label>
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-max_open_orders">Max open orders</label>
          <input id="gdsm-max_open_orders" name="max_open_orders" type="number" {...inputBounds("max_open_orders")} defaultValue={String(s.config.max_open_orders ?? 0)} />
        </div>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-max_concurrent_markets">Max concurrent markets</label>
          <input id="gdsm-max_concurrent_markets" name="max_concurrent_markets" type="number" {...inputBounds("max_concurrent_markets")} defaultValue={String(s.config.max_concurrent_markets ?? 0)} />
        </div>
        {smartReplacement.length > 0 && (
          <div className="form-field" style={{ gridColumn: "1 / -1" }}>
            <h3>Order replacement (smart, read-only)</h3>
            <p className="muted">
              These settings decide when a resting bid is kept, replaced or cancelled. Order books and resting
              orders are re-evaluated on every paper tick.
            </p>
            <div className="cards">
              {smartReplacement.map((row) => (
                <div key={row.label} className="card">
                  <b>{row.label}</b>
                  <div>{row.value}</div>
                </div>
              ))}
            </div>
          </div>
        )}
        <div className="form-grid-actions">
          <button type="submit">Save limits</button>
        </div>
      </form>

      <h2>Mode comparison</h2>
      <div className="panel gdsm-section">
        <p className="muted">
          Paste the same snapshot frames for all three modes. The server replays Simultaneous, Sequential, and Hybrid on that tape with the conservative fill model. An empty tape is rejected.
        </p>
        <div className="form-field">
          <label className="simple-field-label" htmlFor="gdsm-compare-frames">Snapshot frames (JSON)</label>
          <textarea
            id="gdsm-compare-frames"
            value={frames}
            onChange={(e) => setFrames(e.target.value)}
            rows={6}
            placeholder='[[{"condition_id":"..."}]]'
          />
        </div>
        <div className="form-grid-actions">
          <button
            type="button"
            onClick={async () => {
              setMessage("");
              try {
                const parsed = JSON.parse(frames) as unknown;
                const result = await client.request<CompareResult>("/api/v1/gdsm/compare", {
                  method: "POST",
                  body: JSON.stringify({ bankroll_usd: s.bankroll_usd, config: s.config, frames: parsed }),
                });
                setComparison(result);
              } catch (err) {
                setMessage(err instanceof Error ? err.message : "compare failed");
              }
            }}
          >
            Compare three modes
          </button>
        </div>
        {comparison && (
          <div className="gdsm-stack">
            <p className="muted">{comparison.note}</p>
            {comparison.modes.map((row) => (
              <div key={row.mode}>
                {row.mode}: realized {row.realized_pnl} · equity {row.equity} · merges {row.merges} · fills {row.fills} · unpaired {row.unpaired} · drawdown {row.max_drawdown}
              </div>
            ))}
          </div>
        )}
      </div>

      </>
      )}

      <h2>Journal</h2>
      {data.journal.slice(0, 30).map((row, i) => (
        <div key={i}>{row.kind} · {row.at}</div>
      ))}
      <p className="muted">
        Conservative mode fills only when a public trade prints strictly through the bid.
        A touch at the limit is not a fill. Optimistic mode can take the touch and marks that fill estimated.
        Historical compare needs a tape posted to /api/v1/gdsm/compare. This page does not invent one.
      </p>
    </section>
  );
}
