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
  /** Historical Data catalog bucket: watchlist | archive | other */
  catalog_scope?: "watchlist" | "archive" | "other" | string;
  /** Present on capture watchlist with an active watch row */
  on_active_watchlist?: boolean;
  has_capture_dataset?: boolean;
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
  | { kind: "ok"; marketCount: number; skippedCount?: number }
  | { kind: "submitting" }
  | { kind: "no_markets_selected" }
  | { kind: "no_replay_ready" }
  | { kind: "no_eligible"; skipped: SkippedMarket[]; label: string }
  | { kind: "no_historical_period"; label: string }
  | { kind: "no_overlap"; label: string; limits?: ReturnType<typeof overlapLimitingMarkets> }
  | { kind: "shared_coverage"; failing: SkippedMarket[]; label: string }
  | { kind: "custom_outside"; label: string };

export type SkippedMarket = {
  condition_id: string;
  title: string;
  reason: string;
};

export type MarketEligibilityPartition = {
  eligible: ReplayCatalogMarket[];
  skipped: SkippedMarket[];
  globalFrom_ms?: number;
  globalTo_ms?: number;
};

export type CatalogSourceFilter = "active" | "archive" | "all";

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
  return marketDisplayTitle(row).title;
}

export function marketDisplayTitle(row: ReplayCatalogMarket): { title: string; subtitle: string } {
  const question = row.question?.trim();
  const id = row.condition_id?.trim() || "";
  if (question) {
    return { title: question.slice(0, 120), subtitle: conditionIdPreview(row, 22) };
  }
  if (id) {
    return {
      title: "Metadata unavailable",
      subtitle: conditionIdPreview(row, 28),
    };
  }
  return { title: "Unknown market", subtitle: "—" };
}

export function isActiveCaptureMarket(row: ReplayCatalogMarket) {
  return Boolean(row.has_capture_dataset && row.on_active_watchlist);
}

export function filterCatalogBySource(
  catalog: ReplayCatalogMarket[],
  source: CatalogSourceFilter,
): ReplayCatalogMarket[] {
  if (source === "all") return catalog;
  if (source === "active") {
    return catalog.filter((row) => row.on_active_watchlist && row.has_capture_dataset);
  }
  return catalog.filter((row) => row.has_capture_dataset && !row.on_active_watchlist);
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

/** Non-zero L2 catalog span (excludes zero-duration archive rows that poison multi-market overlap). */
export function hasReplayableL2Span(row: ReplayCatalogMarket): boolean {
  const period = effectiveMarketPeriodMs(row);
  if (period.first_ms == null || period.last_ms == null) return false;
  return period.last_ms > period.first_ms;
}

export function canReplayMarket(row: ReplayCatalogMarket) {
  return (
    metadataBlockers(row).length === 0 &&
    (row.backtest_ready ?? row.l2_ready) &&
    hasReplayableL2Span(row)
  );
}

/** Replay-ready markets on the active capture watchlist (default batch scope). */
export function watchlistReplayReadyMarkets(catalog: ReplayCatalogMarket[]): ReplayCatalogMarket[] {
  return catalog.filter((row) => canReplayMarket(row) && isActiveCaptureMarket(row));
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
  meta?: Partial<ReplayCatalogMarket> & { catalog_scope?: string },
): Partial<ReplayCatalogMarket> | undefined {
  if (!meta) return undefined;
  const scope = meta.catalog_scope === "watchlist" ? "watchlist" : meta.catalog_scope === "archive" ? "archive" : meta.catalog_scope;
  return {
    question: meta.question,
    end_ts_sec: meta.end_ts_sec,
    yes_token_id: meta.yes_token_id,
    no_token_id: meta.no_token_id,
    catalog_scope: scope,
    on_active_watchlist: scope === "watchlist",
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
    catalog_scope: meta?.catalog_scope ?? "archive",
    on_active_watchlist: meta?.on_active_watchlist ?? false,
    has_capture_dataset: true,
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
 * Preserve manual pick selections on catalog refresh; otherwise default to active-watchlist
 * replay-ready markets (never silently include archive-only catalog rows).
 */
export function deriveSelectionAfterCatalogLoad(
  catalog: ReplayCatalogMarket[],
  prev: { selectionMode: "all" | "pick"; selected: Record<string, boolean> },
): { selectionMode: "all" | "pick"; selected: Record<string, boolean> } {
  const activeReady = catalog.filter((row) => canReplayMarket(row) && isActiveCaptureMarket(row));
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
  if (activeReady.length > 0) {
    const selected: Record<string, boolean> = {};
    for (const row of activeReady) {
      if (row.condition_id) selected[row.condition_id] = true;
    }
    return { selectionMode: "pick", selected };
  }
  return { selectionMode: "pick", selected: {} };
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
      text: "Select replay-ready market(s) or choose “All watchlist replay-ready” to set the period from catalog coverage.",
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

/** Mirrors backend `catalog_period_overlaps_request` (catalog min/max vs requested window). */
export function periodOverlapsRequest(
  row: ReplayCatalogMarket,
  from_ms?: number,
  to_ms?: number,
): boolean {
  const period = effectiveMarketPeriodMs(row);
  const min = period.first_ms;
  const max = period.last_ms;
  if (min == null || max == null) {
    return from_ms == null && to_ms == null;
  }
  if (from_ms == null && to_ms == null) return true;
  if (from_ms != null && to_ms == null) return min <= from_ms && max >= from_ms;
  if (from_ms == null && to_ms != null) return min <= to_ms && max >= to_ms;
  if (from_ms != null && to_ms != null) {
    if (from_ms > to_ms) return false;
    return max >= from_ms && min <= to_ms;
  }
  return false;
}

export function periodSkipReason(row: ReplayCatalogMarket, from_ms?: number, to_ms?: number): string | null {
  const blockers = metadataBlockers(row);
  if (blockers.length > 0) return blockers[0];
  const period = effectiveMarketPeriodMs(row);
  if (period.first_ms == null || period.last_ms == null) {
    return "No indexed L2 catalog period";
  }
  if (!periodOverlapsRequest(row, from_ms, to_ms)) {
    return "No L2 catalog data in the requested time window";
  }
  return null;
}

/** Mirrors backend preflight period checks (overlap, not full envelope). */
export function preflightCoverageReasons(
  markets: ReplayCatalogMarket[],
  from_ms?: number,
  to_ms?: number,
): string[] {
  const reasons: string[] = [];
  for (const row of markets) {
    const skip = periodSkipReason(row, from_ms, to_ms);
    if (skip) {
      reasons.push(`${marketLabel(row)} (${conditionIdPreview(row, 10)}): ${skip}`);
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

/** Union envelope across markets (global replay clock bounds). */
export function unionPeriodBounds(rows: ReplayCatalogMarket[]): { first_ms?: number; last_ms?: number } {
  let first: number | undefined;
  let last: number | undefined;
  for (const row of rows) {
    const period = effectiveMarketPeriodMs(row);
    if (period.first_ms == null || period.last_ms == null) continue;
    first = first == null ? period.first_ms : Math.min(first, period.first_ms);
    last = last == null ? period.last_ms : Math.max(last, period.last_ms);
  }
  return { first_ms: first, last_ms: last };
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

/**
 * Global replay clock bounds for the selected markets.
 * Shared and per-market modes both use the **union** of catalog spans — matching backend tape
 * filter and `catalog_period_overlaps_request` (each market must intersect the window, not cover it).
 * Simultaneous overlap (intersection) is diagnostic only; disjoint spans are valid for shared capital.
 */
function periodBoundsForMode(
  rows: ReplayCatalogMarket[],
): { first_ms?: number; last_ms?: number; blockReason?: TimeRangeBlockReason } {
  const { first_ms, last_ms } = unionPeriodBounds(rows);
  if (first_ms == null || last_ms == null) {
    return { blockReason: "no_market_period" };
  }
  return { first_ms, last_ms };
}

export function resolveTimeRange(
  rows: ReplayCatalogMarket[],
  mode: TimeRangeMode,
  customFromMs: string,
  customToMs: string,
  capitalMode: CapitalMode = "shared",
): ResolvedTimeRange {
  if (rows.length === 0) {
    return { label: "Select at least one replay-ready market", blockReason: "no_markets" };
  }
  const fmt = (ms: number) => new Date(ms).toLocaleString();
  const bounds = periodBoundsForMode(rows);
  if (bounds.blockReason === "no_market_period" || bounds.first_ms == null || bounds.last_ms == null) {
    return {
      label: "No recorded L2 catalog period for the selected market(s)",
      blockReason: "no_market_period",
    };
  }
  const spanStart = bounds.first_ms;
  const spanEnd = bounds.last_ms;
  if (mode === "full") {
    const intersect = intersectPeriod(rows);
    const simultaneous =
      intersect.first_ms != null &&
      intersect.last_ms != null &&
      intersect.last_ms > intersect.first_ms;
    const note =
      capitalMode === "shared"
        ? simultaneous
          ? "combined catalog span (markets overlap in time)"
          : "combined catalog span (markets active at different times)"
        : "union of selected catalog spans";
    return {
      from_ms: spanStart,
      to_ms: spanEnd,
      label: `${fmt(spanStart)} → ${fmt(spanEnd)} (${note})`,
    };
  }
  if (mode === "last24h") {
    const day = 24 * 60 * 60 * 1000;
    const to_ms = spanEnd;
    const from_ms = Math.max(spanStart, to_ms - day);
    return { from_ms, to_ms, label: `${fmt(from_ms)} → ${fmt(to_ms)} (last 24h)` };
  }
  const hasCustomFrom = customFromMs.trim().length > 0;
  const hasCustomTo = customToMs.trim().length > 0;
  const rawFrom = hasCustomFrom ? Number(customFromMs) : spanStart;
  const rawTo = hasCustomTo ? Number(customToMs) : spanEnd;
  if (!Number.isFinite(rawFrom) || !Number.isFinite(rawTo)) {
    return {
      label: "Custom range must use valid millisecond timestamps",
      blockReason: "invalid_custom",
    };
  }
  if ((hasCustomFrom || hasCustomTo) && (rawFrom > spanEnd || rawTo < spanStart)) {
    return {
      label: "Custom range is outside the available catalog span for this mode",
      blockReason: "custom_outside",
    };
  }
  const from_ms = Math.max(spanStart, Math.min(rawFrom, spanEnd));
  const to_ms = Math.min(spanEnd, Math.max(rawTo, spanStart));
  if (to_ms < from_ms) {
    return {
      label: "Custom range is outside the available catalog span for this mode",
      blockReason: "custom_outside",
    };
  }
  const clampNote =
    (hasCustomFrom && rawFrom !== from_ms) || (hasCustomTo && rawTo !== to_ms) ? " (clamped)" : "";
  return { from_ms, to_ms, label: `${fmt(from_ms)} → ${fmt(to_ms)} (custom${clampNote})` };
}

export function partitionMarketsForReplay(
  rows: ReplayCatalogMarket[],
  from_ms?: number,
  to_ms?: number,
): MarketEligibilityPartition {
  const eligible: ReplayCatalogMarket[] = [];
  const skipped: SkippedMarket[] = [];
  for (const row of rows) {
    const reason = periodSkipReason(row, from_ms, to_ms);
    if (reason) {
      skipped.push({
        condition_id: row.condition_id,
        title: marketLabel(row),
        reason,
      });
    } else {
      eligible.push(row);
    }
  }
  return { eligible, skipped, globalFrom_ms: from_ms, globalTo_ms: to_ms };
}

function sharedCoverageFailures(
  rows: ReplayCatalogMarket[],
  from_ms: number,
  to_ms: number,
): SkippedMarket[] {
  const failing: SkippedMarket[] = [];
  for (const row of rows) {
    const reason = periodSkipReason(row, from_ms, to_ms);
    if (reason) {
      failing.push({ condition_id: row.condition_id, title: marketLabel(row), reason });
    }
  }
  return failing;
}

export function describeReplaySubmissionBlock(input: {
  selectionMode: "all" | "pick";
  catalog: ReplayCatalogMarket[];
  selected: Record<string, boolean>;
  chosenRows: ReplayCatalogMarket[];
  timeRange: ResolvedTimeRange;
  capitalMode: CapitalMode;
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
      return {
        kind: "no_overlap",
        label: input.timeRange.label,
        limits: overlapLimitingMarkets(input.chosenRows),
      };
    }
    if (reason === "custom_outside" || reason === "invalid_custom") {
      return { kind: "custom_outside", label: input.timeRange.label };
    }
    return { kind: "no_historical_period", label: input.timeRange.label };
  }

  const { from_ms, to_ms } = input.timeRange;

  if (input.capitalMode === "shared") {
    const failing = sharedCoverageFailures(input.chosenRows, from_ms, to_ms);
    if (failing.length > 0) {
      return {
        kind: "shared_coverage",
        failing,
        label: "Shared capital requires every selected market to have L2 data in the common replay window.",
      };
    }
    return { kind: "ok", marketCount: input.chosenRows.length };
  }

  const partition = partitionMarketsForReplay(input.chosenRows, from_ms, to_ms);
  if (partition.eligible.length === 0) {
    return {
      kind: "no_eligible",
      skipped: partition.skipped,
      label: "No selected markets have L2 data in the requested window.",
    };
  }
  return {
    kind: "ok",
    marketCount: partition.eligible.length,
    skippedCount: partition.skipped.length,
  };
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
    case "shared_coverage":
      if (block.failing.length === 1) {
        return `${block.label} ${block.failing[0].title}: ${block.failing[0].reason}`;
      }
      return `${block.label} (${block.failing.length} markets — see list below).`;
    case "no_eligible":
      if (block.skipped.length === 1) {
        return `${block.skipped[0].title}: ${block.skipped[0].reason}`;
      }
      return `${block.label} (${block.skipped.length} skipped — see list below).`;
    case "custom_outside":
      return block.label;
    default:
      return null;
  }
}

/** Extended UI copy for validation panels (shared vs per-market). */
export function submissionBlockHints(block: SubmissionBlock, capitalMode: CapitalMode): string[] {
  const hints: string[] = [];
  if (block.kind === "shared_coverage") {
    hints.push(
      "Each selected market must have L2 catalog data overlapping the replay window (same rule as API preflight).",
    );
    hints.push("Narrow the time range or deselect markets without coverage in that window.");
  }
  if (block.kind === "no_eligible" && capitalMode === "per_market") {
    hints.push("Per-market mode can queue separate runs for each valid market; invalid markets are listed below.");
  }
  return hints;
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