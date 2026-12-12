/** Trading lifecycle (Control Center, Liquidation Preview, residuals): types and pure helpers. */

export type Mode =
  | "RUN"
  | "SOFT_CLOSE"
  | "EMERGENCY_STOP"
  | "HARD_CLOSE"
  | "HARD_CLOSE_COMPLETED"
  | "HARD_CLOSE_PARTIAL";

export type AccountRuntime = {
  observed_state: string | null;
  observed_control: string | null;
  observed_at: string | null;
  worker_instance: string | null;
  worker_version: string | null;
  live_orders: number;
  live_buy_orders: number;
  pending_cancels: number;
  reconciliation_status: "pending" | "ok" | "failed";
  reconciled_at: string | null;
  reconciliation_failures: string[] | null;
};

export type ControlAccount = {
  id: string;
  name: string;
  operating_mode: string;
  trading_control_state: string;
  mode: Mode;
  emergency_stop: boolean;
  reduce_only: boolean;
  blocks_buy: boolean;
  blocks_all_trading: boolean;
  resume_requires_confirmation: boolean;
  reason: string | null;
  changed_at: string | null;
  changed_by: string | null;
  runtime: AccountRuntime | null;
  gdsm: { strategies: number; running: number; invested_usd: string; realized_pnl_usd: string };
  residuals: { open: number; needs_attention: number };
  last_hard_close: { id: string; status: string; created_at: string } | null;
};

export type ControlCenter = {
  global_kill_switch: boolean;
  worker: {
    instance_id: string;
    version: string;
    hostname: string | null;
    heartbeat_at: string;
    expires_at: string;
    released: boolean;
    alive: boolean;
  } | null;
  accounts: ControlAccount[];
  live_trading_enabled: boolean;
  note: string;
};

export type SellEstimate = {
  status: string;
  requested: string;
  fillable: string;
  unfilled: string;
  best_bid: string | null;
  limit_price: string | null;
  vwap: string | null;
  gross: string;
  fee: string;
  net: string;
  slippage_usd: string;
  slippage_bps: string | null;
  reliable: boolean;
  reason: string | null;
};

export type Scenario = {
  name: string;
  merge_shares: string;
  merge_collateral: string;
  merge_fee: string;
  sell_yes: SellEstimate;
  sell_no: SellEstimate;
  proceeds: string;
  fees: string;
  slippage_usd: string;
  cost_disposed: string;
  realized_pnl: string;
  remaining_yes: string;
  remaining_no: string;
  fully_executable: boolean;
  reliable: boolean;
};

export type SideMarket = {
  best_bid: string | null;
  best_ask: string | null;
  bid_depth_shares: string;
  bid_depth_usd: string;
  fetched_at: number | null;
  venue_ts: number | null;
  available: boolean;
  stale: boolean;
};

export type Valuation = {
  condition_id: string;
  title: string;
  yes_shares: string;
  no_shares: string;
  yes_avg: string;
  no_avg: string;
  cost_basis: string;
  paired: string;
  unpaired_yes: string;
  unpaired_no: string;
  yes: SideMarket;
  no: SideMarket;
  mark_value: string | null;
  unrealized_pnl: string | null;
  merge_then_sell: Scenario;
  sell_all: Scenario | null;
  recommended: string;
  recommendation_reason: string;
  liquidatable: "full" | "partial" | "none" | "flat";
  reasons: string[];
  data_reliable: boolean;
};

export type PreviewPosition = {
  strategy_id: string;
  strategy_name: string;
  archived: boolean;
  valuation: Valuation;
  estimated_proceeds_usd: string;
  estimated_fees_usd: string;
  estimated_slippage_usd: string;
  estimated_realized_pnl_usd: string;
  can_liquidate: string;
};

export type GdsmPreview = {
  generated_at: number;
  valid_for_secs: number;
  positions: PreviewPosition[];
  totals: {
    capital_deployed_usd: string;
    position_cost_usd: string;
    mark_to_market_usd: string;
    mark_complete: boolean;
    unrealized_pnl_usd: string;
    realized_pnl_to_date_usd: string;
    estimated_liquidation_proceeds_usd: string;
    estimated_fees_usd: string;
    estimated_slippage_usd: string;
    estimated_liquidation_pnl_usd: string;
    current_equity_usd: string;
    estimated_final_equity_usd: string;
    retained_position_cost_usd: string;
    positions: number;
    not_liquidatable: number;
    partially_liquidatable: number;
    archived_positions: number;
  };
  data: {
    books_requested: number;
    books_loaded: number;
    book_errors: number;
    oldest_book_fetched_at: number | null;
    newest_book_fetched_at: number | null;
    reliable: boolean;
    unreliable_positions: number;
  };
  disclaimer: string;
};

export type LiquidationPreview = {
  preview_id: string;
  generated_at: string;
  valid_until: string;
  gdsm: GdsmPreview;
  // Copy-trading part (existing preview shape).
  positions?: Array<Record<string, unknown>>;
  [key: string]: unknown;
};

export const HARD_CLOSE_PHRASE = "CLOSE ALL";

export const MODE_LABEL: Record<Mode, string> = {
  RUN: "Run",
  SOFT_CLOSE: "Soft close · Reduce only",
  EMERGENCY_STOP: "Emergency stop",
  HARD_CLOSE: "Hard close in progress",
  HARD_CLOSE_COMPLETED: "Hard close completed",
  HARD_CLOSE_PARTIAL: "Hard close partial",
};

export function modeTone(mode: Mode): "good" | "warn" | "bad" {
  if (mode === "RUN") return "good";
  if (mode === "SOFT_CLOSE" || mode === "HARD_CLOSE_COMPLETED") return "warn";
  return "bad";
}

/** Seconds a preview stays usable, from the server's `valid_until`; <= 0 means stale. */
export function previewSecondsLeft(validUntil: string | undefined | null, nowMs: number): number {
  if (!validUntil) return 0;
  const until = Date.parse(validUntil);
  if (Number.isNaN(until)) return 0;
  return Math.floor((until - nowMs) / 1000);
}

export function isPreviewStale(preview: { valid_until?: string | null } | null, nowMs: number): boolean {
  return !preview || previewSecondsLeft(preview.valid_until, nowMs) <= 0;
}

/** Why the HARD CLOSE confirm button is disabled, or null when it may be pressed. */
export function hardCloseBlocker(
  preview: LiquidationPreview | null,
  phrase: string,
  nowMs: number,
): string | null {
  if (!preview) return "Calculate the Liquidation Preview first.";
  if (isPreviewStale(preview, nowMs)) return "The preview is stale. Recalculate it before confirming.";
  if (phrase !== HARD_CLOSE_PHRASE) return `Type ${HARD_CLOSE_PHRASE} to confirm.`;
  return null;
}

export function newIdempotencyKey(prefix: string): string {
  const rand =
    typeof crypto !== "undefined" && "randomUUID" in crypto
      ? crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  return `${prefix}-${rand}`;
}

export function usd(value: string | number | null | undefined, digits = 2): string {
  if (value === null || value === undefined || value === "") return "—";
  const n = typeof value === "number" ? value : Number(value);
  if (!Number.isFinite(n)) return "—";
  const sign = n < 0 ? "-" : "";
  return `${sign}$${Math.abs(n).toLocaleString("en-US", { minimumFractionDigits: digits, maximumFractionDigits: digits })}`;
}

export function num(value: string | number | null | undefined, digits = 2): string {
  if (value === null || value === undefined || value === "") return "—";
  const n = typeof value === "number" ? value : Number(value);
  if (!Number.isFinite(n)) return "—";
  return n.toLocaleString("en-US", { maximumFractionDigits: digits });
}

export function signClass(value: string | number | null | undefined): string {
  const n = Number(value);
  if (!Number.isFinite(n) || n === 0) return "";
  return n > 0 ? "positive" : "negative";
}

export function ageLabel(fromMs: number, nowMs: number): string {
  const s = Math.max(0, Math.floor((nowMs - fromMs) / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
  return `${Math.floor(s / 86400)}d ${Math.floor((s % 86400) / 3600)}h`;
}

// ---------------------------------------------------------------------------
// Residuals
// ---------------------------------------------------------------------------

export const RESIDUAL_STATUSES = [
  "open",
  "acknowledged",
  "monitoring",
  "action_pending",
  "partially_resolved",
  "resolved",
  "needs_attention",
] as const;

export type ResidualStatus = (typeof RESIDUAL_STATUSES)[number];

/** Statuses an operator may set by hand; RESOLVED is only set once the position is verified flat. */
export const OPERATOR_SETTABLE_STATUSES: ResidualStatus[] = ["open", "acknowledged", "monitoring", "needs_attention"];

export type ResidualRow = {
  id: string;
  status: ResidualStatus;
  source: string;
  reason: string;
  engine_phase: string | null;
  market_title: string | null;
  condition_id: string;
  strategy_id: string;
  strategy_name: string;
  account_id: string;
  account_name: string;
  yes_shares: string;
  no_shares: string;
  paired_shares: string;
  invested_usd: string;
  estimated_value_usd: string | null;
  executable_value_usd: string | null;
  unrealized_pnl_usd: string | null;
  liquidity: "ok" | "thin" | "none";
  mark_ts: number | null;
  opened_at: string;
  age_secs: number;
  live_orders: number;
  acknowledged_at: string | null;
  resolved_at: string | null;
};

export type ResidualFilters = {
  account_id?: string;
  strategy_id?: string;
  market?: string;
  status?: string;
  min_exposure_usd?: string;
  min_age_hours?: string;
  max_age_hours?: string;
  liquidity?: string;
  sort?: string;
};

export function residualQuery(filters: ResidualFilters): string {
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(filters)) {
    if (v !== undefined && v !== null && String(v).trim() !== "") params.set(k, String(v).trim());
  }
  const q = params.toString();
  return q ? `?${q}` : "";
}

export type ResidualAction =
  | "cancel_orders"
  | "merge"
  | "sell"
  | "close"
  | "acknowledge"
  | "note"
  | "set_status";

/** Trading actions need a preview and explicit confirmation. */
export function isTradingAction(action: ResidualAction): boolean {
  return action === "cancel_orders" || action === "merge" || action === "sell" || action === "close";
}

export type ActionDraft = {
  action: ResidualAction;
  leg?: "YES" | "NO";
  shares?: string;
  min_price?: string;
  note?: string;
  status?: string;
};

/** Client-side validation before a preview/execute request. Returns an error message or null. */
export function validateDraft(draft: ActionDraft, held: { yes: number; no: number }): string | null {
  if (draft.action === "sell") {
    if (draft.leg !== "YES" && draft.leg !== "NO") return "Choose YES or NO.";
    const shares = Number(draft.shares);
    if (!Number.isFinite(shares) || shares <= 0) return "Enter a positive number of shares.";
    const have = draft.leg === "YES" ? held.yes : held.no;
    if (shares > have + 1e-9) return `Only ${have} ${draft.leg} shares are held.`;
    if (draft.min_price !== undefined && draft.min_price !== "") {
      const p = Number(draft.min_price);
      if (!Number.isFinite(p) || p <= 0 || p >= 1) return "Minimum price must be between 0 and 1.";
    }
  }
  if (draft.action === "note") {
    const body = (draft.note ?? "").trim();
    if (!body) return "Write a note.";
    if (body.length > 4000) return "Notes are limited to 4000 characters.";
  }
  if (draft.action === "set_status") {
    if (!draft.status || !OPERATOR_SETTABLE_STATUSES.includes(draft.status as ResidualStatus)) {
      return "Choose open, acknowledged, monitoring or needs attention.";
    }
  }
  return null;
}

export function actionBody(draft: ActionDraft, key: string, confirm: boolean): Record<string, unknown> {
  const body: Record<string, unknown> = { action: draft.action, idempotency_key: key, confirm };
  if (draft.leg) body.leg = draft.leg;
  if (draft.shares !== undefined && draft.shares !== "") body.shares = draft.shares;
  if (draft.min_price !== undefined && draft.min_price !== "") body.min_price = draft.min_price;
  if (draft.note !== undefined) body.note = draft.note;
  if (draft.status) body.status = draft.status;
  return body;
}

export function marketUrl(meta: { url?: string | null; slug?: string | null } | null | undefined): string | null {
  if (!meta) return null;
  if (meta.url) return meta.url;
  if (meta.slug) return `https://polymarket.com/event/${meta.slug}`;
  return null;
}
