/**
 * GDSM entry and quoting engine: the settings block (`maker_quoting` in the strategy config),
 * the bounds the backend enforces (`maker_quote::validate`) and the shape of the read-only
 * summary (`GET /api/v1/gdsm/{id}/maker`).
 */

export type MakerConfig = {
  adaptive_price: boolean;
  inventory_skew: boolean;
  adverse_selection: boolean;
  opportunity_scoring: boolean;
  complete_initial_entry: boolean;
  waiting_max_markets: number;
  waiting_after_secs: number;
  max_improve_ticks: number;
  max_passive_ticks: number;
  sell_improve_ticks: number;
  fill_horizons_secs: number[];
  decision_horizon_secs: number;
  cycle_horizon_secs: number;
  flow_half_life_secs: number;
  min_advantage_pct: string;
  min_reprice_advantage_pct: string;
  reprice_min_age_secs: number;
  opportunity_cost_bps_per_day: string;
  risk_aversion: string;
  refuse_negative_ev: boolean;
  markout_horizons_secs: number[];
  toxicity_reduce_at: string;
  toxicity_pause_at: string;
  toxicity_cancel_at: string;
  toxicity_pause_secs: number;
  max_size_reduction: string;
  skew_max_ticks: number;
  skew_size_reduction: string;
  entry_completion_secs: number;
  flow_prior_prints: string;
  min_exit_probability: string;
  adaptive_size: boolean;
  size_min_usd: string;
  size_max_usd: string;
  size_confident_samples: string;
  size_max_depth_share: string;
};

/** `MakerQuotingConfig::default()`: every component on. A config stored without the block reads as this. */
export const MAKER_DEFAULTS: Readonly<MakerConfig> = {
  adaptive_price: true,
  inventory_skew: true,
  adverse_selection: true,
  opportunity_scoring: true,
  complete_initial_entry: true,
  waiting_max_markets: 0,
  waiting_after_secs: 1800,
  max_improve_ticks: 1,
  max_passive_ticks: 2,
  sell_improve_ticks: 1,
  fill_horizons_secs: [60, 300, 900, 3600],
  decision_horizon_secs: 900,
  cycle_horizon_secs: 86_400,
  flow_half_life_secs: 3600,
  min_advantage_pct: "25",
  min_reprice_advantage_pct: "50",
  reprice_min_age_secs: 120,
  opportunity_cost_bps_per_day: "5",
  risk_aversion: "1",
  refuse_negative_ev: true,
  markout_horizons_secs: [1, 5, 30, 60, 300, 900, 3600],
  toxicity_reduce_at: "0.35",
  toxicity_pause_at: "0.6",
  toxicity_cancel_at: "0.8",
  toxicity_pause_secs: 900,
  max_size_reduction: "0.5",
  skew_max_ticks: 2,
  skew_size_reduction: "0.5",
  entry_completion_secs: 3600,
  flow_prior_prints: "2",
  min_exit_probability: "0.05",
  adaptive_size: true,
  size_min_usd: "15",
  size_max_usd: "250",
  size_confident_samples: "16",
  size_max_depth_share: "1",
};

export type MakerSwitch =
  | "adaptive_price"
  | "inventory_skew"
  | "adverse_selection"
  | "opportunity_scoring"
  | "complete_initial_entry"
  | "refuse_negative_ev"
  | "adaptive_size";

export const MAKER_SWITCHES: ReadonlyArray<{ key: MakerSwitch; label: string; help: string }> = [
  {
    key: "adaptive_price",
    label: "Adaptive price",
    help: "Choose the bid and the exit ask among several prices by expected result per dollar and day over SELL, second leg with MERGE and holding. Never crosses the book.",
  },
  {
    key: "inventory_skew",
    label: "Inventory skew",
    help: "As exposure limits fill, a new purchase steps back and gets smaller, and an exit is valued more.",
  },
  {
    key: "adverse_selection",
    label: "Adverse-selection protection",
    help: "Smaller and more conservative bids, a pause of new entries and withdrawal of an unfilled first leg when the market trades against resting bids. Never sells inventory.",
  },
  {
    key: "opportunity_scoring",
    label: "Market opportunity scoring",
    help: "Discovery orders candidates by the expected result of repeated cycles and refuses a confident non-positive one. A wide spread or a completable pair alone earns nothing.",
  },
  {
    key: "complete_initial_entry",
    label: "Complete the first purchase",
    help: "Re-post the unfilled remainder of a market's first purchase at its original price, inside its original share count. Never below it.",
  },
  {
    key: "refuse_negative_ev",
    label: "Refuse non-positive expected value",
    help: "Place no new purchase whose expected value is not positive, or that has no observed way out by SELL or MERGE.",
  },
  {
    key: "adaptive_size",
    label: "Adaptive order size",
    help: "Size a new purchase by its expected result between the smallest and the largest size: above the base order only with enough prints behind the trade rate, never above the displayed depth or any exposure limit. Never adds below cost.",
  },
];

export type MakerNumber = {
  key: keyof MakerConfig;
  label: string;
  min: number;
  max: number;
  step: string;
  /** Sent to the API as a decimal string. */
  decimal?: boolean;
};

/** Editable numbers and their bounds (`maker_quote::validate`). */
export const MAKER_NUMBERS: ReadonlyArray<MakerNumber> = [
  { key: "waiting_max_markets", label: "Waiting positions (0 = off)", min: 0, max: 500, step: "1" },
  { key: "waiting_after_secs", label: "Wait after, seconds", min: 0, max: 2_592_000, step: "1" },
  { key: "max_improve_ticks", label: "Bid improvement, ticks", min: 0, max: 3, step: "1" },
  { key: "max_passive_ticks", label: "Passive bid, ticks", min: 0, max: 10, step: "1" },
  { key: "sell_improve_ticks", label: "Ask improvement, ticks", min: 0, max: 3, step: "1" },
  { key: "decision_horizon_secs", label: "Entry horizon, seconds", min: 60, max: 2_592_000, step: "1" },
  { key: "cycle_horizon_secs", label: "Exit horizon, seconds", min: 60, max: 2_592_000, step: "1" },
  { key: "flow_half_life_secs", label: "Trade-flow half-life, seconds", min: 60, max: 2_592_000, step: "1" },
  { key: "min_advantage_pct", label: "Advantage over standard, %", min: 0, max: 1000, step: "any", decimal: true },
  { key: "min_reprice_advantage_pct", label: "Advantage to move a resting order, %", min: 0, max: 1000, step: "any", decimal: true },
  { key: "reprice_min_age_secs", label: "Order age before a move, seconds", min: 0, max: 86_400, step: "1" },
  { key: "opportunity_cost_bps_per_day", label: "Cost of capital, bps a day", min: 0, max: 1000, step: "any", decimal: true },
  { key: "risk_aversion", label: "Risk aversion, standard deviations", min: 0, max: 10, step: "any", decimal: true },
  { key: "toxicity_reduce_at", label: "Adverse score: reduce at", min: 0, max: 1, step: "0.01", decimal: true },
  { key: "toxicity_pause_at", label: "Adverse score: pause at", min: 0, max: 1, step: "0.01", decimal: true },
  { key: "toxicity_cancel_at", label: "Adverse score: cancel at", min: 0, max: 1, step: "0.01", decimal: true },
  { key: "toxicity_pause_secs", label: "Pause length, seconds", min: 0, max: 86_400, step: "1" },
  { key: "max_size_reduction", label: "Largest size cut for adverse flow", min: 0, max: 0.99, step: "0.01", decimal: true },
  { key: "skew_max_ticks", label: "Skew, ticks at a full limit", min: 0, max: 10, step: "1" },
  { key: "skew_size_reduction", label: "Size cut at a full limit", min: 0, max: 0.99, step: "0.01", decimal: true },
  { key: "entry_completion_secs", label: "First-purchase window, seconds", min: 0, max: 2_592_000, step: "1" },
  { key: "flow_prior_prints", label: "Weight of the strategy-wide trade flow, prints", min: 0, max: 100, step: "any", decimal: true },
  { key: "min_exit_probability", label: "Least probability of a profitable exit", min: 0, max: 1, step: "0.01", decimal: true },
  { key: "size_min_usd", label: "Smallest order, $", min: 0.01, max: 500, step: "any", decimal: true },
  { key: "size_max_usd", label: "Largest order, $", min: 0.01, max: 500, step: "any", decimal: true },
  { key: "size_confident_samples", label: "Prints behind the rate for the largest order", min: 4, max: 1000, step: "any", decimal: true },
  { key: "size_max_depth_share", label: "Largest order as a share of displayed bid depth", min: 0.01, max: 10, step: "any", decimal: true },
];

type Cfg = Record<string, unknown>;

/** The stored block with defaults filled in; the defaults when the strategy stores none. */
export function makerConfigOf(config: Cfg | null | undefined): MakerConfig {
  const raw = config?.maker_quoting;
  if (!raw || typeof raw !== "object") return { ...MAKER_DEFAULTS };
  return { ...MAKER_DEFAULTS, ...(raw as Partial<MakerConfig>) };
}

/** Components that change orders (the rest only measure). */
export function activeComponents(m: MakerConfig): string[] {
  const out: string[] = [];
  if (m.adaptive_price) out.push("adaptive price");
  if (m.inventory_skew) out.push("inventory skew");
  if (m.adverse_selection) out.push("adverse-selection protection");
  if (m.opportunity_scoring) out.push("opportunity scoring");
  if (m.complete_initial_entry) out.push("first-purchase completion");
  if (m.adaptive_size) out.push("adaptive size");
  if (m.waiting_max_markets > 0) out.push(`waiting inventory (${m.waiting_max_markets})`);
  return out;
}

export function makerHeadline(m: MakerConfig): string {
  const on = activeComponents(m);
  return on.length === 0
    ? "Every component is off: a purchase joins the best bid without a valuation. Fills, markouts and fill-probability calibration are still collected."
    : `On: ${on.join(", ")}.`;
}

/** Read the settings form. Unknown or empty fields keep `base`. */
export function makerConfigFromForm(form: FormData, base: MakerConfig): MakerConfig {
  const next: MakerConfig = { ...base };
  for (const sw of MAKER_SWITCHES) {
    next[sw.key] = form.get(`maker_${sw.key}`) === "on";
  }
  for (const field of MAKER_NUMBERS) {
    const raw = form.get(`maker_${field.key}`);
    if (raw === null || String(raw).trim() === "") continue;
    const text = String(raw).trim();
    (next as Record<string, unknown>)[field.key] = field.decimal ? text : Number(text);
  }
  return next;
}

/** First violation of the backend rules, or null. */
export function makerConfigError(m: MakerConfig): string | null {
  for (const field of MAKER_NUMBERS) {
    const n = Number(m[field.key]);
    if (!Number.isFinite(n)) return `${field.label}: a number is required`;
    if (n < field.min || n > field.max) return `${field.label}: must be between ${field.min} and ${field.max}`;
    if (!field.decimal && !Number.isInteger(n)) return `${field.label}: must be a whole number`;
  }
  const num = (k: keyof MakerConfig) => Number(m[k]);
  if (num("min_reprice_advantage_pct") < num("min_advantage_pct")) {
    return "The advantage to move a resting order must be at least the advantage over standard";
  }
  if (num("size_min_usd") > num("size_max_usd")) {
    return "The smallest order must not be above the largest order";
  }
  if (num("toxicity_reduce_at") > num("toxicity_pause_at") || num("toxicity_pause_at") > num("toxicity_cancel_at")) {
    return "Adverse score thresholds must be ordered: reduce ≤ pause ≤ cancel";
  }
  return null;
}

/** What one share bought at a candidate price is expected to do (`maker_quote::EntryScenarios`). */
export type EntryScenarios = {
  p_sell: number;
  sell_price: number;
  sell_net: number;
  p_merge: number;
  merge_bid: number;
  merge_net: number;
  merge_capital: number;
  p_exit: number;
  hold_value: number;
  price_risk: number;
  adverse_cost: number;
  cycle_days: number;
  carry: number;
  sell_fraction?: number;
  merge_fraction?: number;
};

/** One size the adaptive sizing valued (`maker_quote::SizeOption`). */
export type SizeOption = {
  usd: string;
  shares: string;
  fill_fraction: number;
  exit_fraction: number;
  ev_usd: number;
  block?: string | null;
};

/** How a new purchase was sized (`maker_quote::SizeDecision`). */
export type SizeDecision = {
  base_usd: string;
  usd: string;
  shares: string;
  ceiling_usd: string;
  risk_multiplier: string;
  samples: number;
  reasons: string[];
  options: SizeOption[];
  refused?: string | null;
};

export type Candidate = {
  label: string;
  price: string;
  queue: number;
  p_fill: number[];
  p_fill_low: number;
  fill_fraction: number;
  ev_per_share: number;
  efficiency_pct_day: number;
  eligible: boolean;
  block?: string | null;
  scenarios?: EntryScenarios | null;
};

export type QuoteDiag = {
  ts: number;
  side: "buy" | "sell";
  leg: "yes" | "no";
  standard: string | null;
  chosen: string | null;
  code: string;
  reason: string;
  size_multiplier: number;
  toxicity: number;
  toxicity_parts: Array<[string, number]>;
  utilisation: number;
  samples: number;
  uncertain: boolean;
  candidates: Candidate[];
  /** Where the trade rate comes from: long, recent_higher, silence_cap, strategy_prior, none. */
  flow_basis?: string;
  size?: SizeDecision | null;
};

export type MakerMarket = {
  condition_id: string;
  title: string;
  in_slot: boolean;
  waiting: boolean;
  waiting_since: number | null;
  paused_until: number | null;
  buy: QuoteDiag | null;
  sell: QuoteDiag | null;
  exit: { action: string; reason: string; leg: string; shares: string; avg_cost: string } | null;
  entry_plan?: { leg: string; price: string; shares: string } | null;
  flow_per_hour: { yes_sells: number; yes_buys: number; no_sells: number; no_buys: number };
};

export type MarkoutRow = {
  horizon_secs: number;
  n: number;
  per_share: number | null;
  after_fill_move: number | null;
  adverse_pct: number | null;
  missed: number;
};

export type CalibrationBucket = {
  range_pct: [number, number];
  /** Orders watched to their horizon (complete observations). */
  orders: number;
  predicted_pct: number | null;
  predicted_low_pct?: number | null;
  filled_pct: number | null;
  predicted_full_pct?: number | null;
  filled_full_pct?: number | null;
  /** Orders withdrawn unfilled before their horizon, and the fills they were expected to have. */
  censored?: number;
  censored_expected?: number;
  mean_wait_secs?: number | null;
};

/** Predicted against realised fills, censored orders included (`maker_quote::summary`). */
export type Calibration = {
  buckets: CalibrationBucket[];
  complete: number;
  censored: number;
  fills: number;
  expected_fills: number;
  /** Fills over expected fills; 1 is calibrated. */
  ratio: number | null;
  /** At least 30 scored orders. */
  sufficient: boolean;
};

/** The calibration block, also from a summary that still sends the bare bucket list. */
export function calibrationOf(raw: Calibration | CalibrationBucket[] | null | undefined): Calibration {
  if (!raw) return { buckets: [], complete: 0, censored: 0, fills: 0, expected_fills: 0, ratio: null, sufficient: false };
  if (Array.isArray(raw)) {
    const complete = raw.reduce((n, b) => n + b.orders, 0);
    return { buckets: raw, complete, censored: 0, fills: 0, expected_fills: 0, ratio: null, sufficient: complete >= 30 };
  }
  return raw;
}

const FLOW_BASIS_LABELS: Readonly<Record<string, string>> = {
  long: "long-run rate (6 h half-life)",
  recent_higher: "recent rate, confidently above the long-run one",
  silence_cap: "capped by the silence since the last print",
  strategy_prior: "blended with the strategy-wide rate (leg watched briefly)",
  none: "no prints",
};

export function flowBasisLabel(basis: string | undefined): string {
  if (!basis) return "—";
  return FLOW_BASIS_LABELS[basis] ?? basis;
}

export type MakerSummary = {
  enabled: boolean;
  config: MakerConfig | null;
  as_of: number;
  slots: {
    limit: number;
    active: number;
    waiting: number;
    waiting_limit: number;
    positions: number;
    unpaired_usd: string;
    unpaired_limit_usd: string;
  };
  markets: MakerMarket[];
  execution: {
    decisions: Record<string, number>;
    protection: Record<string, number>;
    inventory: Record<string, number>;
    fills: { at_limit_after_queue: number; through_the_limit: number; orders_with_a_fill: number; mean_wait_secs: number | null };
    buy_markout: MarkoutRow[];
    sell_markout: MarkoutRow[];
    sizing?: { above_base: number; at_base: number; below_base: number; refused: number };
    fill_probability_calibration: Calibration | CalibrationBucket[];
    fill_probability_calibration_sell?: Calibration | CalibrationBucket[];
  };
  performance: {
    realized_pnl: string;
    unrealized_pnl_mid: string | null;
    net_pnl_mid: string | null;
    mtm_equity: string | null;
    bought_usd: number;
    sold_usd: number;
    turnover_usd: number;
    capital_turnover: number | null;
    net_pnl_bps_of_turnover: number | null;
    deployed_usd: string;
  };
  pnl_by_mechanism: Record<string, string>;
};

const DECISION_LABELS: Readonly<Record<string, string>> = {
  standard: "Best bid",
  adaptive: "Adaptive price",
  keep_resting: "Resting order kept",
  uncertain_standard: "Best bid (too few prints for a confident estimate)",
  negative_ev: "No order: expected value not positive",
  no_flow: "No order: nothing trades here",
  no_exit: "No order: no observed way out by SELL or MERGE",
  no_price: "No allowed price",
  second_leg_standard: "Second leg at the touch",
  second_leg_adaptive: "Second leg at an adaptive price",
  second_leg_keep: "Resting second leg kept",
  second_leg_uncertain: "Second leg at the touch (too few prints for an estimate)",
  take_profit_adaptive: "Take-profit ask above the profit floor",
};

/** The exit an entry mostly counts on, for the one-line reason of a purchase. */
export function entryScenarioLine(s: EntryScenarios | null | undefined): string {
  if (!s) return "";
  const parts = [
    `SELL at ${s.sell_price.toFixed(3)}: ${pct(s.p_sell)}`,
    `second leg at ${s.merge_bid.toFixed(3)} then MERGE: ${pct(s.p_merge)}`,
    `hold: ${pct(Math.max(0, 1 - s.p_exit))} (worth ${s.hold_value.toFixed(3)})`,
  ];
  return `${parts.join(" · ")} · cycle ${s.cycle_days.toFixed(2)} d`;
}

export function decisionLabel(code: string): string {
  return DECISION_LABELS[code] ?? code;
}

export function pct(p: number | null | undefined, digits = 0): string {
  return p === null || p === undefined || !Number.isFinite(p) ? "—" : `${(p * 100).toFixed(digits)}%`;
}

export function horizonLabel(secs: number): string {
  if (secs < 60) return `${secs} s`;
  if (secs < 3600) return `${Math.round(secs / 60)} min`;
  return `${Math.round(secs / 3600)} h`;
}

/** Cents per share with a sign, for markouts and expected values. */
export function cents(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "—";
  const c = v * 100;
  return `${c > 0 ? "+" : ""}${c.toFixed(2)}¢`;
}

/** Where a market's position stands for the slot accounting. */
export function slotState(m: MakerMarket): string {
  if (m.waiting) return "Waiting inventory (no slot)";
  if (m.in_slot) return "Active slot";
  return "Watched";
}
