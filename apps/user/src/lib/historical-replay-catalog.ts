/** Unified capture catalog row used by Historical Replay market picker. */
export type ReplayCatalogMarket = {
  condition_id: string;
  question?: string | null;
  yes_token_id: string;
  no_token_id?: string | null;
  events: number;
  segments: number;
  gaps: number;
  first_ms?: number | null;
  last_ms?: number | null;
  catalog_min_ms?: number | null;
  catalog_max_ms?: number | null;
  l2_ready: boolean;
  l2_yes?: boolean;
  l2_no?: boolean;
  backtest_ready?: boolean;
  backtest_blockers?: string[];
  end_ts_sec?: number | null;
};

export type TimeRangeMode = "full" | "last24h" | "custom";
export type CapitalMode = "shared" | "per_market";

export type TimeRangeBlockReason =
  | "no_markets"
  | "no_market_period"
  | "no_overlap"
  | "custom_outside"
  | "invalid_custom";

export type ResolvedTimeRange = {
  from_ms?: number;
  to_ms?: number;
  label: string;
  blockReason?: TimeRangeBlockReason;
};

export type SubmissionBlock =
  | { kind: "ok" }
  | { kind: "submitting" }
  | { kind: "no_markets_selected" }
  | { kind: "no_replay_ready" }
  | { kind: "no_historical_period"; label: string }
  | { kind: "no_overlap"; label: string }
  | { kind: "custom_outside"; label: string };

/** Replay datasets API row (`GET /api/v1/historical-replay/datasets`). */
export type ReplayDatasetMarket = {
  condition_id: string;
  events?: number;
  segments?: number;
  gaps?: number;
  min_ts_ms?: number | null;
  max_ts_ms?: number | null;
  l2_ready?: boolean;
  manifest_ok?: boolean;
  tokens?: Record<string, { token_id?: string; books?: number }>;
};

export function marketLabel(row: ReplayCatalogMarket) {
  const text = row.question?.trim() || row.condition_id?.trim() || "";
  return (text || "Unknown market").slice(0, 120);
}

export function marketSearchHaystack(row: ReplayCatalogMarket) {
  const id = row.condition_id ?? "";
  return `${row.question ?? ""} ${id} ${id}`.toLowerCase();
}

export function conditionIdPreview(row: ReplayCatalogMarket, max = 18) {
  const id = row.condition_id?.trim() || "";
  if (!id) return "—";
  return id.length <= max ? id : `${id.slice(0, max)}…`;
}

export function metadataBlockers(row: ReplayCatalogMarket): string[] {
  const blockers: string[] = [];
  if (!row.condition_id?.trim()) blockers.push("Missing condition id");
  const no = row.no_token_id?.trim() ?? "";
  if (!row.yes_token_id?.trim()) blockers.push("Missing YES token");
  if (!no) blockers.push("Missing NO token");
  if (row.yes_token_id && no && row.yes_token_id === no) blockers.push("YES and NO token collide");
  if (!row.end_ts_sec || row.end_ts_sec <= 0) blockers.push("Missing market end time");
  if (row.backtest_blockers?.length) blockers.push(...row.backtest_blockers);
  if (row.backtest_ready === false && !row.backtest_blockers?.length) {
    if (!row.l2_ready) blockers.push("L2 books not ready");
    if (row.gaps > 0) blockers.push(`${row.gaps} data gap(s)`);
  }
  return blockers;
}

export function canReplayMarket(row: ReplayCatalogMarket) {
  return metadataBlockers(row).length === 0 && (row.backtest_ready ?? row.l2_ready);
}

/** Infer YES/NO token ids from capture catalog token entries (keys are token ids). */
export function tokenPairFromDataset(
  tokens?: Record<string, { token_id?: string; books?: number }>,
): { yes_token_id?: string; no_token_id?: string } {
  if (!tokens) return {};
  const ids = Object.entries(tokens)
    .map(([key, entry]) => ({
      key: key.trim(),
      id: (entry.token_id?.trim() || key).trim(),
      books: entry.books ?? 0,
    }))
    .filter((row) => row.id.length > 0);
  if (ids.length === 0) return {};
  const byHint = (needle: string) =>
    ids.find(
      (row) =>
        row.key.toLowerCase().includes(needle) || row.id.toLowerCase().includes(needle),
    )?.id;
  let yes_token_id = byHint("yes");
  let no_token_id = byHint("no");
  if (!yes_token_id || !no_token_id) {
    const ranked = [...ids].sort((a, b) => b.books - a.books || a.id.localeCompare(b.id));
    yes_token_id = yes_token_id ?? ranked[0]?.id;
    no_token_id = no_token_id ?? ranked.find((row) => row.id !== yes_token_id)?.id;
  }
  if (yes_token_id && no_token_id && yes_token_id === no_token_id) {
    return { yes_token_id };
  }
  return { yes_token_id, no_token_id };
}

export function endTsSecFromCoverage(
  catalog_max_ms?: number | null,
  watchlist_end_ts_sec?: number | null,
): number | undefined {
  if (watchlist_end_ts_sec != null && watchlist_end_ts_sec > 0) {
    return watchlist_end_ts_sec;
  }
  if (catalog_max_ms != null && Number.isFinite(catalog_max_ms) && catalog_max_ms > 0) {
    return Math.ceil(catalog_max_ms / 1000);
  }
  return undefined;
}

/** Watchlist/HD fields safe to overlay on capture datasets (never copy HD-only blockers). */
export function captureBackedMetaOverlay(
  meta?: Partial<ReplayCatalogMarket>,
): Partial<ReplayCatalogMarket> | undefined {
  if (!meta) return undefined;
  return {
    question: meta.question,
    end_ts_sec: meta.end_ts_sec,
  };
}

export function mapDatasetMarketToReplayRow(
  ds: ReplayDatasetMarket,
  meta?: Partial<ReplayCatalogMarket>,
): ReplayCatalogMarket {
  const { yes_token_id, no_token_id } = tokenPairFromDataset(ds.tokens);
  const catalog_min_ms = ds.min_ts_ms ?? undefined;
  const catalog_max_ms = ds.max_ts_ms ?? undefined;
  const l2_ready = ds.l2_ready ?? false;
  const gaps = ds.gaps ?? 0;
  const manifest_ok = ds.manifest_ok !== false;
  return {
    condition_id: ds.condition_id,
    question: meta?.question ?? null,
    yes_token_id: yes_token_id || meta?.yes_token_id || "",
    no_token_id: no_token_id ?? meta?.no_token_id ?? null,
    events: ds.events ?? 0,
    segments: ds.segments ?? 0,
    gaps,
    first_ms: catalog_min_ms ?? meta?.first_ms,
    last_ms: catalog_max_ms ?? meta?.last_ms,
    catalog_min_ms: catalog_min_ms ?? meta?.catalog_min_ms,
    catalog_max_ms: catalog_max_ms ?? meta?.catalog_max_ms,
    l2_ready,
    l2_yes: meta?.l2_yes,
    l2_no: meta?.l2_no,
    backtest_ready: manifest_ok && l2_ready && gaps === 0,
    end_ts_sec: endTsSecFromCoverage(catalog_max_ms ?? meta?.catalog_max_ms, meta?.end_ts_sec),
  };
}

/** Merge capture datasets with optional historical-data metadata (titles, watchlist end times). */
export function mergeReplayCatalogFromSources(
  datasets: ReplayDatasetMarket[],
  metaItems: ReplayCatalogMarket[] = [],
): ReplayCatalogMarket[] {
  const metaById = new Map(metaItems.map((row) => [row.condition_id, row]));
  const out: ReplayCatalogMarket[] = [];
  for (const ds of datasets) {
    const id = ds.condition_id?.trim();
    if (!id) continue;
    out.push(mapDatasetMarketToReplayRow(ds, captureBackedMetaOverlay(metaById.get(id))));
  }
  return out.sort((a, b) => (b.catalog_max_ms ?? 0) - (a.catalog_max_ms ?? 0));
}

/**
 * Preserve manual pick selections on catalog refresh; otherwise default to all replay-ready markets
 * so the time window initializes from real overlapping coverage.
 */
export function deriveSelectionAfterCatalogLoad(
  catalog: ReplayCatalogMarket[],
  prev: { selectionMode: "all" | "pick"; selected: Record<string, boolean> },
): { selectionMode: "all" | "pick"; selected: Record<string, boolean> } {
  const readyIds = new Set(catalog.filter(canReplayMarket).map((row) => row.condition_id));
  if (readyIds.size === 0) {
    return prev;
  }
  if (prev.selectionMode === "all") {
    return { selectionMode: "all", selected: {} };
  }
  const kept: Record<string, boolean> = {};
  for (const [id, on] of Object.entries(prev.selected)) {
    if (on && readyIds.has(id)) kept[id] = true;
  }
  if (Object.keys(kept).length > 0) {
    return { selectionMode: "pick", selected: kept };
  }
  return { selectionMode: "all", selected: {} };
}

/** Avoid showing "invalid range" when the user still needs to pick markets. */
export function formatPeriodSummary(
  timeRange: ResolvedTimeRange,
  readyCount: number,
  chosenCount: number,
): { ok: boolean; text: string } {
  if (timeRange.from_ms != null && timeRange.to_ms != null && timeRange.from_ms < timeRange.to_ms) {
    return { ok: true, text: timeRange.label };
  }
  if (timeRange.blockReason === "no_markets" && readyCount > 0 && chosenCount === 0) {
    return {
      ok: false,
      text: "Select replay-ready market(s) or choose “All replay-ready” to set the period from catalog coverage.",
    };
  }
  return { ok: false, text: timeRange.label };
}

function validPeriodBounds(
  first?: number | null,
  last?: number | null,
): { first_ms: number; last_ms: number } | null {
  if (
    first == null ||
    last == null ||
    !Number.isFinite(first) ||
    !Number.isFinite(last) ||
    last < first
  ) {
    return null;
  }
  return { first_ms: first, last_ms: last };
}

/**
 * Replayable span for period pickers — matches backend `market_blockers` in
 * `historical_backtest::execute` (Parquet catalog `min_ts_ms` / `max_ts_ms`).
 * Postgres `first_ms` / `last_ms` can span non-L2 or stale segment rows and must not
 * extend the UI period beyond catalog coverage.
 */
export function effectiveMarketPeriodMs(row: ReplayCatalogMarket): { first_ms?: number; last_ms?: number } {
  const catalog = validPeriodBounds(row.catalog_min_ms, row.catalog_max_ms);
  if (catalog) {
    return catalog;
  }
  const segment = validPeriodBounds(row.first_ms, row.last_ms);
  if (segment) {
    return segment;
  }
  return { first_ms: undefined, last_ms: undefined };
}

/** Mirrors backend preflight period checks (catalog-backed bounds only). */
export function preflightCoverageReasons(
  markets: ReplayCatalogMarket[],
  from_ms?: number,
  to_ms?: number,
): string[] {
  const reasons: string[] = [];
  for (const row of markets) {
    const period = effectiveMarketPeriodMs(row);
    if (from_ms != null) {
      if (period.first_ms == null || period.first_ms > from_ms) {
        reasons.push(`${row.condition_id} does not cover the start of the requested period`);
      }
    }
    if (to_ms != null) {
      if (period.last_ms == null || period.last_ms < to_ms) {
        reasons.push(`${row.condition_id} does not cover the end of the requested period`);
      }
    }
  }
  return reasons;
}

/** Markets that limit the common replay window when there is no overlap. */
export function overlapLimitingMarkets(rows: ReplayCatalogMarket[]): {
  latestStart?: string;
  earliestEnd?: string;
} {
  let latestStart: { id: string; first_ms: number } | undefined;
  let earliestEnd: { id: string; last_ms: number } | undefined;
  for (const row of rows) {
    const period = effectiveMarketPeriodMs(row);
    if (period.first_ms == null || period.last_ms == null) continue;
    if (!latestStart || period.first_ms > latestStart.first_ms) {
      latestStart = { id: row.condition_id, first_ms: period.first_ms };
    }
    if (!earliestEnd || period.last_ms < earliestEnd.last_ms) {
      earliestEnd = { id: row.condition_id, last_ms: period.last_ms };
    }
  }
  return {
    latestStart: latestStart?.id,
    earliestEnd: earliestEnd?.id,
  };
}

export function intersectPeriod(rows: ReplayCatalogMarket[]): { first_ms?: number; last_ms?: number } {
  let first: number | undefined;
  let last: number | undefined;
  for (const row of rows) {
    const period = effectiveMarketPeriodMs(row);
    if (period.first_ms == null || period.last_ms == null) {
      continue;
    }
    first = first == null ? period.first_ms : Math.max(first, period.first_ms);
    last = last == null ? period.last_ms : Math.min(last, period.last_ms);
  }
  if (first != null && last != null && last < first) {
    return { first_ms: undefined, last_ms: undefined };
  }
  return { first_ms: first, last_ms: last };
}

export function resolveTimeRange(
  rows: ReplayCatalogMarket[],
  mode: TimeRangeMode,
  customFromMs: string,
  customToMs: string,
): ResolvedTimeRange {
  if (rows.length === 0) {
    return { label: "Select at least one replay-ready market", blockReason: "no_markets" };
  }
  const anyPeriod = rows.some((row) => {
    const p = effectiveMarketPeriodMs(row);
    return p.first_ms != null && p.last_ms != null;
  });
  if (!anyPeriod) {
    return {
      label: "No recorded historical period for the selected market(s)",
      blockReason: "no_market_period",
    };
  }
  const { first_ms, last_ms } = intersectPeriod(rows);
  if (first_ms == null || last_ms == null) {
    const limits = overlapLimitingMarkets(rows);
    const detail =
      limits.latestStart && limits.earliestEnd
        ? ` (${limits.latestStart} starts latest; ${limits.earliestEnd} ends earliest)`
        : "";
    return {
      label: `Selected markets have no overlapping L2 catalog period${detail}`,
      blockReason: "no_overlap",
    };
  }
  const fmt = (ms: number) => new Date(ms).toLocaleString();
  if (mode === "full") {
    return { from_ms: first_ms, to_ms: last_ms, label: `${fmt(first_ms)} → ${fmt(last_ms)} (full overlap)` };
  }
  if (mode === "last24h") {
    const day = 24 * 60 * 60 * 1000;
    const to_ms = last_ms;
    const from_ms = Math.max(first_ms, to_ms - day);
    return { from_ms, to_ms, label: `${fmt(from_ms)} → ${fmt(to_ms)} (last 24h)` };
  }
  const hasCustomFrom = customFromMs.trim().length > 0;
  const hasCustomTo = customToMs.trim().length > 0;
  const rawFrom = hasCustomFrom ? Number(customFromMs) : first_ms;
  const rawTo = hasCustomTo ? Number(customToMs) : last_ms;
  if (!Number.isFinite(rawFrom) || !Number.isFinite(rawTo)) {
    return {
      label: "Custom range must use valid millisecond timestamps",
      blockReason: "invalid_custom",
    };
  }
  if ((hasCustomFrom || hasCustomTo) && (rawFrom > last_ms || rawTo < first_ms)) {
    return {
      label: "Custom range is outside the available recorded overlap",
      blockReason: "custom_outside",
    };
  }
  const from_ms = Math.max(first_ms, Math.min(rawFrom, last_ms));
  const to_ms = Math.min(last_ms, Math.max(rawTo, first_ms));
  if (to_ms < from_ms) {
    return {
      label: "Custom range is outside the available recorded overlap",
      blockReason: "custom_outside",
    };
  }
  const clampNote =
    (hasCustomFrom && rawFrom !== from_ms) || (hasCustomTo && rawTo !== to_ms) ? " (clamped)" : "";
  return { from_ms, to_ms, label: `${fmt(from_ms)} → ${fmt(to_ms)} (custom${clampNote})` };
}

export function describeReplaySubmissionBlock(input: {
  selectionMode: "all" | "pick";
  catalog: ReplayCatalogMarket[];
  selected: Record<string, boolean>;
  chosenRows: ReplayCatalogMarket[];
  timeRange: ResolvedTimeRange;
  submitting: boolean;
}): SubmissionBlock {
  if (input.submitting) {
    return { kind: "submitting" };
  }
  const readyCount = input.catalog.filter(canReplayMarket).length;
  if (input.selectionMode === "pick") {
    const picked = Object.keys(input.selected).filter((id) => input.selected[id]);
    if (picked.length === 0) {
      return { kind: "no_markets_selected" };
    }
  }
  if (readyCount === 0) {
    return { kind: "no_replay_ready" };
  }
  if (input.chosenRows.length === 0) {
    return { kind: "no_replay_ready" };
  }
  if (input.timeRange.from_ms == null || input.timeRange.to_ms == null) {
    const reason = input.timeRange.blockReason;
    if (reason === "no_overlap") {
      return { kind: "no_overlap", label: input.timeRange.label };
    }
    if (reason === "custom_outside" || reason === "invalid_custom") {
      return { kind: "custom_outside", label: input.timeRange.label };
    }
    return { kind: "no_historical_period", label: input.timeRange.label };
  }
  const coverage = preflightCoverageReasons(
    input.chosenRows,
    input.timeRange.from_ms,
    input.timeRange.to_ms,
  );
  if (coverage.length > 0) {
    return {
      kind: "custom_outside",
      label: coverage.slice(0, 3).join(" ") + (coverage.length > 3 ? ` (+${coverage.length - 3} more)` : ""),
    };
  }
  return { kind: "ok" };
}

export function submissionBlockMessage(block: SubmissionBlock): string | null {
  switch (block.kind) {
    case "ok":
      return null;
    case "submitting":
      return "Replay is starting — please wait.";
    case "no_markets_selected":
      return "Select at least one replay-ready market before starting.";
    case "no_replay_ready":
      return "No replay-ready markets in the current selection. Resolve catalog blockers (metadata, L2, gaps) first.";
    case "no_historical_period":
      return block.label;
    case "no_overlap":
      return block.label;
    case "custom_outside":
      return block.label;
    default:
      return null;
  }
}

export function buildMarketBodies(rows: ReplayCatalogMarket[]) {
  return rows.map((row) => ({
    condition_id: row.condition_id,
    yes_token: row.yes_token_id,
    no_token: row.no_token_id ?? "",
    title: marketLabel(row),
    end_ts: Number(row.end_ts_sec),
  }));
}

export function parseRunMarkets(config: Record<string, unknown>): { condition_id: string; title?: string }[] {
  const raw = config.markets;
  if (!Array.isArray(raw)) return [];
  const out: { condition_id: string; title?: string }[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const row = item as Record<string, unknown>;
    const condition_id = String(row.condition_id ?? "");
    if (!condition_id) continue;
    const entry: { condition_id: string; title?: string } = { condition_id };
    if (row.title) entry.title = String(row.title);
    out.push(entry);
  }
  return out;
}

export function aggregateBatchReports(
  rows: { id: string; condition_id: string; title?: string; status: string; report?: Record<string, unknown> | null }[],
) {
  let net = 0;
  let initial = 0;
  let final = 0;
  let orders = 0;
  let fills = 0;
  let ok = 0;
  let fail = 0;
  const perMarket: {
    condition_id: string;
    title?: string;
    id: string;
    status: string;
    net_pnl?: string;
    roi?: string;
  }[] = [];
  for (const row of rows) {
    perMarket.push({
      condition_id: row.condition_id,
      title: row.title,
      id: row.id,
      status: row.status,
      net_pnl: row.report?.net_pnl != null ? String(row.report.net_pnl) : undefined,
      roi: row.report?.roi != null ? String(row.report.roi) : undefined,
    });
    if (row.status === "completed" && row.report) {
      ok += 1;
      const n = Number(row.report.net_pnl ?? 0);
      if (!Number.isNaN(n)) net += n;
      const i = Number(row.report.initial_capital ?? 0);
      const f = Number(row.report.final_capital ?? 0);
      if (!Number.isNaN(i)) initial += i;
      if (!Number.isNaN(f)) final += f;
      orders += Number(row.report.orders ?? 0) || 0;
      fills += Number(row.report.fills ?? 0) || 0;
    } else if (row.status === "failed" || row.status === "stopped") {
      fail += 1;
    }
  }
  const roi = initial > 0 ? ((final - initial) / initial) * 100 : 0;
  return {
    market_count: rows.length,
    completed: ok,
    failed: fail,
    net_pnl: net.toFixed(4),
    roi: `${roi.toFixed(4)}%`,
    orders,
    fills,
    perMarket,
  };
}