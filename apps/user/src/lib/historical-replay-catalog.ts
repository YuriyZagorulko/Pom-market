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
  l2_ready: boolean;
  l2_yes?: boolean;
  l2_no?: boolean;
  backtest_ready?: boolean;
  backtest_blockers?: string[];
  end_ts_sec?: number | null;
};

export type TimeRangeMode = "full" | "last24h" | "custom";
export type CapitalMode = "shared" | "per_market";

export type ResolvedTimeRange = {
  from_ms?: number;
  to_ms?: number;
  label: string;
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

export function intersectPeriod(rows: ReplayCatalogMarket[]): { first_ms?: number; last_ms?: number } {
  let first: number | undefined;
  let last: number | undefined;
  for (const row of rows) {
    if (row.first_ms != null) first = first == null ? row.first_ms : Math.max(first, row.first_ms);
    if (row.last_ms != null) last = last == null ? row.last_ms : Math.min(last, row.last_ms);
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
  const { first_ms, last_ms } = intersectPeriod(rows);
  if (first_ms == null || last_ms == null) {
    return { label: "No overlapping recorded period", from_ms: undefined, to_ms: undefined };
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
  const rawFrom = customFromMs.trim() ? Number(customFromMs) : first_ms;
  const rawTo = customToMs.trim() ? Number(customToMs) : last_ms;
  const from_ms = Math.max(first_ms, Math.min(rawFrom, last_ms));
  const to_ms = Math.min(last_ms, Math.max(rawTo, first_ms));
  if (to_ms < from_ms) {
    return { label: "Custom range is outside recorded overlap", from_ms: undefined, to_ms: undefined };
  }
  return { from_ms, to_ms, label: `${fmt(from_ms)} → ${fmt(to_ms)} (custom, clamped)` };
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