"use client";

import Link from "next/link";
import { FormEvent, Fragment, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { HistoricalReplayMarketPicker } from "@/components/historical-replay/market-picker";
import { SimpleFieldLabel } from "@/components/simple-field-label";
import {
  aggregateBatchReports,
  buildMarketBodies,
  canReplayMarket,
  parseRunMarkets,
  deriveSelectionAfterCatalogLoad,
  describeReplaySubmissionBlock,
  filterCatalogBySource,
  formatPeriodSummary,
  mergeReplayCatalogFromSources,
  partitionMarketsForReplay,
  resolveTimeRange,
  submissionBlockHints,
  submissionBlockMessage,
  watchlistReplayReadyMarkets,
  type CatalogSourceFilter,
  type CapitalMode,
  type ReplayCatalogMarket,
  type ReplayDatasetMarket,
  type TimeRangeMode,
} from "@/lib/historical-replay-catalog";
import {
  formatBytes,
  formatChunksLine,
  formatDuration,
  formatEta,
  formatEventsLine,
  formatHeartbeat,
  formatIntegrityScope,
  formatRate,
  isRunStalled,
  progressPercent,
  runStatusLabel,
  stageLabel,
  type ReplayProgress,
} from "@/lib/historical-replay-progress";
import { REPLAY_LAUNCH_TIMEOUT_MS, submitReplayLaunch } from "@/lib/historical-replay-submit";
import {
  REPLAY_RUN_LIST_POLL_MS,
  ReplayRunsListPoller,
} from "@/lib/historical-replay-runs-poll";
import { useSession } from "@/lib/session";

type RunRow = {
  id: string;
  status: string;
  progress: ReplayProgress;
  report?: Record<string, unknown> | null;
  config: Record<string, unknown>;
  created_at: string;
  error?: string | null;
  locked_at?: string | null;
  started_at?: string | null;
  finished_at?: string | null;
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

type BatchRow = {
  id: string;
  condition_id: string;
  title?: string;
  status: string;
  report?: Record<string, unknown> | null;
};

const DEFAULT_CAPITAL = "1000";

export default function HistoricalReplayPage() {
  const { client } = useSession();
  const [catalog, setCatalog] = useState<ReplayCatalogMarket[]>([]);
  const [catalogLoading, setCatalogLoading] = useState(false);
  const [catalogError, setCatalogError] = useState("");
  const [runs, setRuns] = useState<RunRow[]>([]);
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<Record<string, boolean>>({});
  const [selectionMode, setSelectionMode] = useState<"all" | "pick">("pick");
  const [catalogSource, setCatalogSource] = useState<CatalogSourceFilter>("active");
  const [capital, setCapital] = useState(DEFAULT_CAPITAL);
  const [capitalMode, setCapitalMode] = useState<CapitalMode>("shared");
  const [timeMode, setTimeMode] = useState<TimeRangeMode>("full");
  const [customFromMs, setCustomFromMs] = useState("");
  const [customToMs, setCustomToMs] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [activeId, setActiveId] = useState("");
  const [journal, setJournal] = useState<JournalItem[]>([]);
  const [decisions, setDecisions] = useState<DecisionItem[]>([]);
  const [decisionFilter, setDecisionFilter] = useState("");
  const [actionFilter, setActionFilter] = useState("");
  const [openDecision, setOpenDecision] = useState("");
  const [message, setMessage] = useState("");
  const [batchRuns, setBatchRuns] = useState<BatchRow[]>([]);
  const [expandedRunId, setExpandedRunId] = useState("");
  const [runStalled, setRunStalled] = useState<Record<string, boolean>>({});
  const selectionRef = useRef({ selectionMode, selected });
  selectionRef.current = { selectionMode, selected };
  const runsPollerRef = useRef<ReplayRunsListPoller | null>(null);
  const runsSectionRef = useRef<HTMLHeadingElement | null>(null);
  const submitLockRef = useRef(false);

  const loadCatalog = useCallback(async () => {
    setCatalogLoading(true);
    setCatalogError("");
    try {
      const [datasetsBody, metaBody] = await Promise.all([
        client.request<{
          markets?: ReplayDatasetMarket[];
          indexed?: boolean;
          error?: string;
          refresh_scheduled?: boolean;
        }>("/api/v1/historical-replay/datasets?limit=500"),
        client
          .request<{ items?: (ReplayCatalogMarket & { catalog_scope?: string })[]; error?: string }>(
            "/api/v1/historical-data/markets?limit=400&scope=all",
          )
          .catch(() => ({ items: [] as ReplayCatalogMarket[], error: undefined as string | undefined })),
      ]);
      const merged = mergeReplayCatalogFromSources(datasetsBody.markets ?? [], metaBody.items ?? []);
      const derived = deriveSelectionAfterCatalogLoad(merged, selectionRef.current);
      setCatalog(merged);
      setSelectionMode(derived.selectionMode);
      setSelected(derived.selected);
      const notes: string[] = [];
      if (datasetsBody.error) notes.push(datasetsBody.error);
      if (metaBody.error) notes.push(metaBody.error);
      if (datasetsBody.indexed === false) {
        notes.push(
          datasetsBody.refresh_scheduled
            ? "Capture catalog is indexing — refresh again shortly."
            : "Capture catalog is not indexed — refresh catalog on Historical Data.",
        );
      }
      if (merged.length > 0 && merged.filter(canReplayMarket).length === 0) {
        notes.push("Markets are listed but none are replay-ready (L2, gaps, or token metadata).");
      }
      setCatalogError(notes.join(" "));
    } catch (err) {
      setCatalogError(err instanceof Error ? err.message : String(err));
    } finally {
      setCatalogLoading(false);
    }
  }, [client]);

  const fetchAndApplyRunsList = useCallback(async (): Promise<RunRow[]> => {
    const list = await client.request<{ runs: RunRow[] }>("/api/v1/historical-replay");
    const rows = list.runs ?? [];
    setRuns(rows);
    const active = rows.filter((row) => row.status === "running");
    if (active.length > 0) {
      const stalled: Record<string, boolean> = {};
      await Promise.all(
        active.map(async (row) => {
          try {
            const snap = await client.request<{ stalled?: boolean; worker_active?: boolean; locked_at?: string }>(
              `/api/v1/historical-replay/${row.id}/status`,
            );
            stalled[row.id] = isRunStalled(row.status, snap.locked_at ?? row.locked_at, snap.stalled);
          } catch {
            stalled[row.id] = isRunStalled(row.status, row.locked_at);
          }
        }),
      );
      setRunStalled((prev) => ({ ...prev, ...stalled }));
    }
    return rows;
  }, [client]);

  const refreshRunsList = useCallback(() => {
    void runsPollerRef.current?.tick();
  }, []);

  useEffect(() => {
    void loadCatalog();
  }, [loadCatalog]);

  useEffect(() => {
    const poller = new ReplayRunsListPoller({
      intervalMs: REPLAY_RUN_LIST_POLL_MS,
      fetchRuns: fetchAndApplyRunsList,
      isDocumentHidden: () => typeof document !== "undefined" && document.hidden,
      addVisibilityListener: (handler) => {
        if (typeof document !== "undefined") {
          document.addEventListener("visibilitychange", handler);
        }
      },
      removeVisibilityListener: (handler) => {
        if (typeof document !== "undefined") {
          document.removeEventListener("visibilitychange", handler);
        }
      },
    });
    runsPollerRef.current = poller;
    poller.start();
    return () => {
      poller.stop();
      runsPollerRef.current = null;
    };
  }, [fetchAndApplyRunsList]);

  const visibleCatalog = useMemo(
    () => filterCatalogBySource(catalog, catalogSource),
    [catalog, catalogSource],
  );

  const watchlistReady = useMemo(() => watchlistReplayReadyMarkets(catalog), [catalog]);

  const chosenRows = useMemo(() => {
    if (selectionMode === "all") return watchlistReady;
    return visibleCatalog.filter((row) => selected[row.condition_id] && canReplayMarket(row));
  }, [visibleCatalog, selected, selectionMode, watchlistReady]);

  const timeRange = useMemo(
    () => resolveTimeRange(chosenRows, timeMode, customFromMs, customToMs, capitalMode),
    [capitalMode, chosenRows, timeMode, customFromMs, customToMs],
  );

  const eligibility = useMemo(
    () => partitionMarketsForReplay(chosenRows, timeRange.from_ms, timeRange.to_ms),
    [chosenRows, timeRange.from_ms, timeRange.to_ms],
  );

  const submissionBlock = useMemo(
    () =>
      describeReplaySubmissionBlock({
        selectionMode,
        catalog,
        selected,
        chosenRows,
        timeRange,
        capitalMode,
        submitting,
      }),
    [capitalMode, catalog, chosenRows, selected, selectionMode, submitting, timeRange],
  );

  const submissionHints = useMemo(
    () => submissionBlockHints(submissionBlock, capitalMode),
    [capitalMode, submissionBlock],
  );

  const submitBlockedMessage = useMemo(() => submissionBlockMessage(submissionBlock), [submissionBlock]);

  const readyCount = useMemo(() => catalog.filter(canReplayMarket).length, [catalog]);

  const periodSummary = useMemo(
    () => formatPeriodSummary(timeRange, readyCount, chosenRows.length),
    [chosenRows.length, readyCount, timeRange],
  );

  const summary = useMemo(() => {
    const invalid = chosenRows.length === 0;
    const canSubmit = submissionBlock.kind === "ok";
    return {
      markets: chosenRows.length,
      eligible:
        capitalMode === "shared" ? chosenRows.length : eligibility.eligible.length,
      skipped: capitalMode === "per_market" ? eligibility.skipped.length : 0,
      capital,
      capitalMode,
      timeLabel: periodSummary.text,
      rangeOk: periodSummary.ok,
      canSubmit,
      invalid,
    };
  }, [capital, capitalMode, chosenRows.length, eligibility, periodSummary, submissionBlock.kind]);

  async function launchReplay(markets: ReturnType<typeof buildMarketBodies>, label: string) {
    const body = {
      capital,
      markets,
      from_ms: timeRange.from_ms,
      to_ms: timeRange.to_ms,
      playback_speed: "max",
    };
    try {
      const result = await submitReplayLaunch({
        client,
        body,
        timeoutMs: REPLAY_LAUNCH_TIMEOUT_MS,
      });
      if (!result.id) {
        throw new Error(`${label}: launch did not return a run id`);
      }
      return result;
    } catch (err) {
      const detail = err instanceof Error ? err.message : String(err);
      throw new Error(`${label}: ${detail}`);
    }
  }

  async function createRun(event: FormEvent) {
    event.preventDefault();
    if (submitLockRef.current) return;
    setMessage("");
    setBatchRuns([]);
    if (!summary.canSubmit) {
      setMessage(submitBlockedMessage ?? "Cannot start replay with the current settings.");
      return;
    }
    submitLockRef.current = true;
    setSubmitting(true);
    setMessage("Submitting historical replay…");
    try {
      if (capitalMode === "shared") {
        const markets = buildMarketBodies(chosenRows);
        const launched = await launchReplay(markets, "Replay");
        setActiveId(launched.id);
        setExpandedRunId(launched.id);
        const headline =
          launched.message ??
          (launched.existing ? `Replay already exists (${launched.status})` : "Replay submitted successfully");
        setMessage(
          `${headline} · Run ${launched.id}${
            launched.existing ? "" : ` (${markets.length} markets, shared $${capital})`
          }`,
        );
      } else {
        const batch: BatchRow[] = [];
        for (const row of eligibility.eligible) {
          const markets = buildMarketBodies([row]);
          try {
            const launched = await launchReplay(markets, row.condition_id);
            const id = launched.id;
            batch.push({ id, condition_id: row.condition_id, title: row.question ?? undefined, status: "running" });
          } catch (err) {
            batch.push({
              id: "",
              condition_id: row.condition_id,
              title: row.question ?? undefined,
              status: "failed",
            });
            setMessage(err instanceof Error ? err.message : String(err));
          }
        }
        setBatchRuns(batch);
        const first = batch.find((row) => row.id);
        if (first) setActiveId(first.id);
        setMessage(
          `Per-market capital: queued ${batch.filter((b) => b.id).length} isolated replay(s). Each run uses $${capital} virtual capital.`,
        );
      }
      await fetchAndApplyRunsList();
      refreshRunsList();
      runsSectionRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
    } catch (err) {
      setMessage(err instanceof Error ? err.message : `Submission failed: ${String(err)}`);
    } finally {
      setSubmitting(false);
      submitLockRef.current = false;
    }
  }

  useEffect(() => {
    if (capitalMode !== "per_market" || batchRuns.every((row) => !row.id)) return;
    let cancelled = false;
    const sync = async () => {
      const next: BatchRow[] = [];
      for (const row of batchRuns) {
        if (!row.id) {
          next.push(row);
          continue;
        }
        const detail = await client.request<RunRow>(`/api/v1/historical-replay/${row.id}`);
        if (cancelled) return;
        next.push({
          id: row.id,
          condition_id: row.condition_id,
          title: row.title,
          status: detail.status,
          report: detail.report ?? null,
        });
      }
      if (!cancelled) {
        setBatchRuns((prev) => {
          const same =
            prev.length === next.length &&
            prev.every((row, idx) => {
              const other = next[idx];
              return (
                row.id === other.id &&
                row.status === other.status &&
                JSON.stringify(row.report) === JSON.stringify(other.report)
              );
            });
          return same ? prev : next;
        });
      }
    };
    void sync();
    const timer = setInterval(() => void sync(), 4000);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [batchRuns, capitalMode, client]);

  async function control(id: string, action: "pause" | "resume" | "stop") {
    await client.request(`/api/v1/historical-replay/${id}/${action}`, { method: "POST", body: "{}" });
    refreshRunsList();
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
  const activeMarkets = active ? parseRunMarkets(active.config) : [];
  const batchAgg = batchRuns.length ? aggregateBatchReports(batchRuns) : null;

  const openInventory = useMemo(() => {
    const inv = active?.report?.open_inventory;
    return Array.isArray(inv) ? (inv as Record<string, unknown>[]) : [];
  }, [active?.report]);

  return (
    <section className="panel historical-replay-page">
      <h1>GDSM Historical Replay</h1>
      <p className="subtitle historical-replay-lead">
        Pick recorded markets from the capture catalog, choose a time window and virtual capital, then replay through the same{" "}
        <code>gdsm::step</code> path as paper — no live CLOB orders.
      </p>
      {message ? <p className="notice">{message}</p> : null}

      <div className="historical-replay-layout">
        <HistoricalReplayMarketPicker
          catalog={visibleCatalog}
          totalCatalogCount={catalog.length}
          watchlistReplayReadyCount={watchlistReady.length}
          catalogSource={catalogSource}
          onCatalogSource={setCatalogSource}
          loading={catalogLoading}
          error={catalogError}
          query={query}
          onQuery={setQuery}
          selected={selected}
          onSelected={setSelected}
          selectionMode={selectionMode}
          onSelectionMode={setSelectionMode}
          onRefresh={() => void loadCatalog()}
        />

        <form onSubmit={createRun} className="panel inset historical-replay-settings">
          <h2 className="historical-replay-settings-title">Replay settings</h2>

          <div className="historical-replay-field">
            <SimpleFieldLabel htmlFor="hr-capital">Virtual capital (USD)</SimpleFieldLabel>
            <input
              id="hr-capital"
              className="historical-replay-input"
              value={capital}
              onChange={(event) => setCapital(event.target.value)}
              inputMode="decimal"
              required
              title="Starting cash for the GDSM engine during replay. Does not touch live or paper ledgers."
            />
            <p className="muted small">Default ${DEFAULT_CAPITAL}. One balance per replay session unless per-market mode is selected.</p>
          </div>

          <fieldset className="historical-replay-fieldset">
            <legend>Capital model</legend>
            <div className="historical-replay-radio-group">
              <label className="historical-replay-radio">
                <input
                  type="radio"
                  name="capital-mode"
                  checked={capitalMode === "shared"}
                  onChange={() => setCapitalMode("shared")}
                />
                <span>
                  <strong>Shared capital</strong> — one engine, one wallet across all selected markets (native GDSM replay).
                </span>
              </label>
              <label className="historical-replay-radio">
                <input
                  type="radio"
                  name="capital-mode"
                  checked={capitalMode === "per_market"}
                  onChange={() => setCapitalMode("per_market")}
                />
                <span>
                  <strong>Per-market capital</strong> — separate replay run per market, each with full virtual capital (honest isolation).
                </span>
              </label>
            </div>
          </fieldset>

          <fieldset className="historical-replay-fieldset">
            <legend>Time range</legend>
            <div className="historical-replay-segment">
              <button type="button" className={timeMode === "full" ? "" : "ghost"} onClick={() => setTimeMode("full")}>
                Full catalog span
              </button>
              <button type="button" className={timeMode === "last24h" ? "" : "ghost"} onClick={() => setTimeMode("last24h")}>
                Last 24 hours
              </button>
              <button type="button" className={timeMode === "custom" ? "" : "ghost"} onClick={() => setTimeMode("custom")}>
                Custom
              </button>
            </div>
            {timeMode === "custom" ? (
              <div style={{ display: "grid", gap: 8, marginTop: 8 }}>
                <TimeMsInput label="From (ms)" value={customFromMs} onChange={setCustomFromMs} />
                <TimeMsInput label="To (ms)" value={customToMs} onChange={setCustomToMs} />
              </div>
            ) : null}
            <p className="muted small historical-replay-range-label">{timeRange.label}</p>
            <p className="muted small" style={{ margin: 0 }}>
              {capitalMode === "shared"
                ? "Shared capital runs one GDSM engine and wallet. The replay window spans all selected catalog ranges; each market must have some L2 data in that window (markets may be active at different times)."
                : "Per-market capital validates each market independently and queues separate replay runs."}
            </p>
          </fieldset>

          <div className="historical-replay-summary panel inset">
            <h3>Summary</h3>
            <ul className="list compact">
              <li>
                Selected: <strong>{summary.markets}</strong> · Eligible: <strong>{summary.eligible}</strong>
                {summary.skipped > 0 ? (
                  <>
                    {" "}
                    · Skipped: <strong className="warn">{summary.skipped}</strong>
                  </>
                ) : null}
              </li>
              <li>
                Capital: <strong>${capital}</strong> ({capitalMode === "shared" ? "shared pool" : "per market"})
              </li>
              <li>
                Period: {summary.rangeOk ? (
                  summary.timeLabel
                ) : (
                  <span className="warn">{summary.timeLabel}</span>
                )}
              </li>
            </ul>
          </div>

          {(submissionBlock.kind === "shared_coverage" ||
            (capitalMode === "per_market" && eligibility.skipped.length > 0)) ? (
            <div className="historical-replay-skipped" role="status">
              <p className="muted small" style={{ margin: "0 0 8px" }}>
                <strong>
                  {submissionBlock.kind === "shared_coverage"
                    ? "Markets blocking shared replay"
                    : "Skipped for per-market replay"}
                </strong>
              </p>
              <ul className="list compact historical-replay-skipped-list">
                {(submissionBlock.kind === "shared_coverage"
                  ? submissionBlock.failing
                  : eligibility.skipped
                )
                  .slice(0, 8)
                  .map((row) => (
                    <li key={row.condition_id}>
                      <span className="historical-replay-skipped-title">{row.title}</span>
                      <span className="muted small"> — {row.reason}</span>
                    </li>
                  ))}
              </ul>
            </div>
          ) : null}

          {submitBlockedMessage && !submitting ? (
            <div className="historical-replay-status-wrap" role="status">
              <p className="warn historical-replay-status">{submitBlockedMessage}</p>
              {submissionHints.map((hint) => (
                <p key={hint} className="muted small historical-replay-hint">
                  {hint}
                </p>
              ))}
            </div>
          ) : null}
          <button
            type="submit"
            disabled={!summary.canSubmit || submitting}
            title={submitBlockedMessage ?? undefined}
          >
            {submitting ? "Submitting historical replay…" : "Validate & run replay"}
          </button>
          <p className="muted small">
            Token IDs, condition metadata, and market end come from the dataset catalog.{" "}
            <Link href="/historical-data">Historical Data</Link> for capture health.
          </p>
        </form>
      </div>

      {batchAgg ? (
        <BatchResultsPanel agg={batchAgg} batchRuns={batchRuns} onOpen={(id) => void loadJournal(id)} />
      ) : null}

      <h2 ref={runsSectionRef}>Runs</h2>
      <div className="historical-replay-runs-scroll">
      <table className="data historical-replay-runs-table">
        <thead>
          <tr>
            <th>Status</th>
            <th>Markets</th>
            <th>Progress / stage</th>
            <th>Created</th>
            <th>Actions</th>
          </tr>
        </thead>
        <tbody>
          {runs.map((row) => {
            const markets = parseRunMarkets(row.config);
            const pct = progressPercent(row.progress);
            const stalled = runStalled[row.id];
            const statusLabel = runStatusLabel(row.status, !!stalled);
            return (
              <Fragment key={row.id}>
              <tr>
                <td>
                  <div className="historical-replay-run-status-cell">
                    <button type="button" className="linkish" onClick={() => void loadJournal(row.id)}>
                      {statusLabel}
                    </button>
                    <button
                      type="button"
                      className="linkish small"
                      onClick={() => setExpandedRunId((id) => (id === row.id ? "" : row.id))}
                    >
                      {expandedRunId === row.id ? "Hide" : "Details"}
                    </button>
                    {row.status === "completed" && (
                      <Link href={`/historical-replay/${row.id}`}>Analytics report</Link>
                    )}
                  </div>
                </td>
                <td>{markets.length || "—"}</td>
                <td>
                  <div className="replay-progress-cell">
                    {pct != null ? (
                      <div
                        className="replay-progress-bar"
                        role="progressbar"
                        aria-valuenow={pct}
                        aria-valuemin={0}
                        aria-valuemax={100}
                      >
                        <div style={{ width: `${pct}%` }} />
                      </div>
                    ) : (
                      <span className="muted small">—</span>
                    )}
                    <span className="small">{formatEventsLine(row.progress)}</span>
                    <span className="muted small">{formatChunksLine(row.progress)}</span>
                    <span className="muted small">{stageLabel(row.progress?.current_stage)}</span>
                    {row.progress?.current_operation ? (
                      <span className="muted small">{row.progress.current_operation}</span>
                    ) : null}
                  </div>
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
              {expandedRunId === row.id ? (
                <tr key={`${row.id}-details`}>
                  <td colSpan={5}>
                    <ReplayRunDetails row={row} stalled={!!stalled} />
                  </td>
                </tr>
              ) : null}
              </Fragment>
            );
          })}
        </tbody>
      </table>
      </div>

      {active?.report && (
        <div className="panel inset">
          <h3>Results — {active.status}</h3>
          <div className="grid" style={{ gridTemplateColumns: "repeat(auto-fit,minmax(140px,1fr))", gap: 8 }}>
            <Metric label="Net PnL" value={String((active.report as { net_pnl?: string }).net_pnl ?? "—")} />
            <Metric label="ROI" value={String((active.report as { roi?: string }).roi ?? "—")} />
            <Metric label="Markets" value={String(activeMarkets.length || 1)} />
            <Metric label="Orders" value={String((active.report as { orders?: number }).orders ?? 0)} />
            <Metric label="Fills" value={String((active.report as { fills?: number }).fills ?? 0)} />
            <Metric label="Merges" value={String((active.report as { merges?: number }).merges ?? 0)} />
          </div>
          {openInventory.length > 1 ? (
            <>
              <h4>Per-market inventory (end state)</h4>
              <table className="data">
                <thead>
                  <tr>
                    <th>Market</th>
                    <th>YES</th>
                    <th>NO</th>
                    <th>Paired</th>
                  </tr>
                </thead>
                <tbody>
                  {openInventory.map((row) => (
                    <tr key={String(row.condition_id)}>
                      <td>{String(row.condition_id)}</td>
                      <td>{String(row.yes_shares ?? "—")}</td>
                      <td>{String(row.no_shares ?? "—")}</td>
                      <td>{String(row.paired ?? "—")}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
              <p className="muted small">
                Shared-capital runs attribute PnL at session level; per-market economic PnL is not double-counted across markets.
              </p>
            </>
          ) : null}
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

function ReplayRunDetails({ row, stalled }: { row: RunRow; stalled: boolean }) {
  const p = row.progress ?? {};
  const pct = progressPercent(p);
  const elapsed =
    p.elapsed_seconds ??
    (row.started_at
      ? Math.max(0, Math.floor((Date.now() - new Date(row.started_at).getTime()) / 1000))
      : null);
  return (
    <div className="panel inset replay-run-details">
      <div className="grid" style={{ gridTemplateColumns: "repeat(auto-fit,minmax(160px,1fr))", gap: 8 }}>
        <Metric label="Stage" value={stageLabel(p.current_stage)} />
        <Metric label="Progress" value={pct != null ? `${pct.toFixed(1)}%` : "—"} />
        <Metric label="Events" value={formatEventsLine(p)} />
        <Metric label="Files / chunks" value={formatChunksLine(p)} />
        <Metric
          label="GDSM"
          value={`${p.decisions_evaluated ?? 0} decisions · ${p.orders_filled ?? 0} fills · ${p.merges_performed ?? 0} merges`}
        />
        <Metric label="Capital available" value={p.capital_available ?? "—"} />
        <Metric label="Elapsed" value={formatDuration(elapsed)} />
        <Metric label="ETA" value={formatEta(p.estimated_remaining_seconds)} />
        <Metric label="Speed" value={formatRate(p.events_per_second)} />
        <Metric
          label="Worker RAM"
          value={`${formatBytes(p.memory_used_bytes)} / ${formatBytes(p.memory_limit_bytes)}`}
        />
        <Metric label="Disk" value={formatBytes(p.disk_used_bytes)} />
        <Metric
          label="Last checkpoint"
          value={p.last_checkpoint_at ? new Date(p.last_checkpoint_at).toLocaleString() : "—"}
        />
        {row.status === "running" ? (
          <Metric
            label="Heartbeat"
            value={stalled ? "Stalled" : formatHeartbeat(p)}
          />
        ) : null}
        {p.current_operation ? (
          <Metric label="Now" value={p.current_operation} />
        ) : null}
        <Metric label="Integrity scope" value={formatIntegrityScope(p)} />
      </div>
      {(row.error || p.error) && (
        <p className="warn" role="status">
          {row.error ?? p.error}
        </p>
      )}
      {row.status === "completed" && row.finished_at && row.started_at ? (
        <p className="muted small">
          Total execution time:{" "}
          {formatDuration(
            Math.max(
              0,
              Math.floor(
                (new Date(row.finished_at).getTime() - new Date(row.started_at).getTime()) / 1000,
              ),
            ),
          )}
        </p>
      ) : null}
    </div>
  );
}

function Metric({ label, value }: { label: string; value: string }) {
  return (
    <div className="metric-card">
      <span className="muted">{label}</span>
      <strong>{value}</strong>
    </div>
  );
}

function TimeMsInput({ label, value, onChange }: { label: string; value: string; onChange: (v: string) => void }) {
  return (
    <label>
      {label}
      <input value={value} onChange={(event) => onChange(event.target.value)} inputMode="numeric" placeholder="optional — clamped to overlap" />
    </label>
  );
}

function BatchResultsPanel({
  agg,
  batchRuns,
  onOpen,
}: {
  agg: ReturnType<typeof aggregateBatchReports>;
  batchRuns: BatchRow[];
  onOpen: (id: string) => void;
}) {
  return (
    <div className="panel inset">
      <h3>Per-market batch — aggregated</h3>
      <div className="grid" style={{ gridTemplateColumns: "repeat(auto-fit,minmax(140px,1fr))", gap: 8 }}>
        <Metric label="Total net PnL (sum)" value={agg.net_pnl} />
        <Metric label="Portfolio ROI (sum of runs)" value={agg.roi} />
        <Metric label="Markets" value={String(agg.market_count)} />
        <Metric label="Completed" value={String(agg.completed)} />
        <Metric label="Failed / stopped" value={String(agg.failed)} />
        <Metric label="Fills (sum)" value={String(agg.fills)} />
      </div>
      <table className="data">
        <thead>
          <tr>
            <th>Market</th>
            <th>Status</th>
            <th>Net PnL</th>
            <th>ROI</th>
            <th>Detail</th>
          </tr>
        </thead>
        <tbody>
          {batchRuns.map((row) => (
            <tr key={row.condition_id + row.id}>
              <td>{row.title || row.condition_id}</td>
              <td>{row.status}</td>
              <td>{row.report?.net_pnl != null ? String(row.report.net_pnl) : "—"}</td>
              <td>{row.report?.roi != null ? String(row.report.roi) : "—"}</td>
              <td>
                {row.id ? (
                  <>
                    <button type="button" className="linkish" onClick={() => onOpen(row.id)}>
                      Audit
                    </button>
                    {" · "}
                    <Link href={`/historical-replay/${row.id}`}>Report</Link>
                  </>
                ) : (
                  "—"
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}