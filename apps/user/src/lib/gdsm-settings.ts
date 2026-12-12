/**
 * GDSM strategy settings: the bounds the backend enforces (`engine::validate_settings`) and the
 * explanations the forms show, so the UI never accepts a value the worker would refuse or
 * silently change.
 */

/** `MIN_SELECTION_SCAN_INTERVAL_SECS`: the selection loop wakes every 60 s. */
export const MIN_SCAN_INTERVAL_SECS = 60;
/** `MAX_SELECTION_SCAN_INTERVAL_SECS`: one day. */
export const MAX_SCAN_INTERVAL_SECS = 86_400;
/** `RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS`: new paper strategies. */
export const RECOMMENDED_SCAN_INTERVAL_SECS = 300;
/** `MAX_SELECTION_ADDS_PER_SCAN`. */
export const MAX_ADDS_PER_SCAN = 50;

export const SCAN_INTERVAL_HELP =
  "Pause after one full market-discovery pass before the next starts. A pass reads every listed " +
  "market and takes about 10–12 minutes. It is not the trading speed: resting orders, order books " +
  "and fills are re-evaluated every ~8–10 seconds regardless.";

export type Bounds = { min?: number; max?: number; step?: string; exclusiveMin?: boolean; exclusiveMax?: boolean };

/** Bounds per editable config key, mirroring `engine::validate_settings`. */
export const SETTING_BOUNDS: Readonly<Record<string, Bounds>> = {
  selection_scan_interval_secs: { min: MIN_SCAN_INTERVAL_SECS, max: MAX_SCAN_INTERVAL_SECS, step: "1" },
  selection_auto_max_adds_per_scan: { min: 0, max: MAX_ADDS_PER_SCAN, step: "1" },
  reserve_ratio: { min: 0, max: 1, exclusiveMax: true, step: "0.01" },
  max_deployed_usd: { min: 0, step: "any" },
  min_clip_usd: { min: 0, exclusiveMin: true, step: "any" },
  max_clip_usd: { min: 0, exclusiveMin: true, step: "any" },
  max_pair_cost: { min: 0, max: 1, exclusiveMin: true, step: "any" },
  min_net_edge: { min: 0, max: 1, exclusiveMax: true, step: "any" },
  max_unpaired_per_market_usd: { min: 0, step: "any" },
  max_unpaired_total_usd: { min: 0, step: "any" },
  max_event_group_unpaired_usd: { min: 0, step: "any" },
  min_liquidity_usd: { min: 0, step: "any" },
  min_depth_usd: { min: 0, step: "any" },
  max_spread: { min: 0, max: 1, exclusiveMin: true, step: "any" },
  max_volatility: { min: 0, max: 1, exclusiveMin: true, step: "any" },
  event_jump: { min: 0, max: 1, exclusiveMin: true, step: "any" },
  trend_volatility: { min: 0, max: 1, exclusiveMin: true, step: "any" },
  merge_fee_per_share: { min: 0, step: "any" },
  max_daily_loss_usd: { min: 0, step: "any" },
  horizon_min_days: { min: 0, max: 3650, step: "1" },
  horizon_max_days: { min: 0, max: 3650, step: "1" },
  fee_bps: { min: 0, max: 10_000, step: "1" },
  capital_cost_bps: { min: 0, max: 10_000, step: "1" },
  second_leg_timeout_secs: { min: 1, step: "1" },
  unwind_max_loss_usd: { min: 0, step: "any" },
  unwind_max_fraction: { min: 0, max: 1, exclusiveMin: true, step: "any" },
  min_meaningful_improve_ticks: { min: 0, step: "any" },
  reprice_hysteresis_ticks: { min: 0, step: "any" },
  max_open_orders: { min: 0, step: "1" },
  max_concurrent_markets: { min: 0, step: "1" },
};

/** `min`/`max`/`step` attributes for an `<input type="number">`. */
export function inputBounds(key: string): { min?: number; max?: number; step?: string } {
  const b = SETTING_BOUNDS[key];
  if (!b) return {};
  return { min: b.min, max: b.max, step: b.step };
}

/** First violation of `SETTING_BOUNDS` (and the cross-field rules), or null. */
export function settingsError(config: Record<string, unknown>): string | null {
  for (const [key, b] of Object.entries(SETTING_BOUNDS)) {
    if (!(key in config)) continue;
    const raw = config[key];
    if (raw === "" || raw === null || raw === undefined) return `${key} is required`;
    const n = Number(raw);
    if (!Number.isFinite(n)) return `${key} must be a number`;
    if (b.min !== undefined && (b.exclusiveMin ? n <= b.min : n < b.min)) {
      return `${key} must be ${b.exclusiveMin ? "above" : "at least"} ${b.min}`;
    }
    if (b.max !== undefined && (b.exclusiveMax ? n >= b.max : n > b.max)) {
      return `${key} must be ${b.exclusiveMax ? "below" : "at most"} ${b.max}`;
    }
  }
  const num = (k: string) => Number(config[k]);
  if ("min_clip_usd" in config && "max_clip_usd" in config && num("max_clip_usd") < num("min_clip_usd")) {
    return "max_clip_usd must be at least min_clip_usd";
  }
  if ("horizon_min_days" in config && "horizon_max_days" in config && num("horizon_max_days") < num("horizon_min_days")) {
    return "horizon_max_days must be at least horizon_min_days";
  }
  return null;
}

type Cfg = Record<string, unknown>;

/** Why a stored field has no effect under the strategy's current policy, or null when it acts. */
export function inactiveReason(config: Cfg, key: string): string | null {
  const policy = String(config.order_replacement_policy ?? "legacy");
  if ((key === "min_meaningful_improve_ticks" || key === "reprice_hysteresis_ticks") && policy === "smart") {
    return "Legacy replacement only. Smart replacement uses the order-replacement settings shown below.";
  }
  if (key === "second_leg_timeout_secs" && Boolean(config.hold_first)) {
    return "Inactive with hold-first: the second leg is sought for the 30-day window and nothing is sold on a timer.";
  }
  if ((key === "residual_policy" || key === "unwind_enabled" || key === "unwind_max_loss_usd" || key === "unwind_max_fraction") && Boolean(config.hold_first)) {
    return "Inactive with hold-first: an unpaired leg is held, never unwound.";
  }
  return null;
}

export type SettingRow = { label: string; value: string };

function money(v: unknown): string {
  const n = Number(v);
  return Number.isFinite(n) ? `$${n.toLocaleString("en-US", { maximumFractionDigits: 2 })}` : "—";
}

function days(secs: unknown): string {
  const n = Number(secs);
  return Number.isFinite(n) ? `${Math.round(n / 86_400)} days` : "—";
}

/** The settings a new strategy starts with (`GET /api/v1/gdsm/profile`), for the create form. */
export function creationDefaultRows(profile: Cfg): SettingRow[] {
  const pct = (profile.exposure_limits_pct ?? null) as Record<string, string> | null;
  const rotation = (profile.market_rotation ?? {}) as Record<string, unknown>;
  return [
    {
      label: "Market selection",
      value: profile.selection_mode === "automatic" ? "Automatic discovery" : String(profile.selection_mode ?? "manual"),
    },
    { label: "Scan pause", value: `${profile.selection_scan_interval_secs ?? "—"} s between discovery passes` },
    { label: "Order evaluation", value: "Every paper tick (~8–10 s)" },
    { label: "Market rotation", value: rotation.enabled ? "On (slow, flat markets are replaced)" : "Off" },
    { label: "Pair ceiling / min edge", value: `${profile.max_pair_cost ?? "—"} / ${profile.min_net_edge ?? "—"}` },
    { label: "Order size", value: `${money(profile.min_clip_usd)}–${money(profile.max_clip_usd)} per order` },
    {
      label: "Unpaired limits",
      value: pct
        ? `${pct.max_unpaired_per_market_pct}% per market · ${pct.max_event_group_unpaired_pct}% per event · ${pct.max_unpaired_total_pct}% total of bankroll`
        : `${money(profile.max_unpaired_per_market_usd)} per market · ${money(profile.max_unpaired_total_usd)} total`,
    },
    { label: "Unpaired leg", value: profile.hold_first ? "Held; second leg sought at the touch" : String(profile.residual_policy ?? "—") },
    { label: "Second-leg window", value: days(profile.second_leg_window_secs) },
    { label: "Markets / open orders", value: `${profile.max_concurrent_markets ?? "—"} / ${profile.max_open_orders ?? "—"}` },
    { label: "Execution", value: "Paper only" },
  ];
}

/** Effective Smart order-replacement settings, shown read-only when that policy is active. */
export function replacementRows(config: Cfg): SettingRow[] {
  if (String(config.order_replacement_policy ?? "legacy") !== "smart") return [];
  return [
    { label: "Material move", value: `≥ ${config.order_replacement_min_ticks ?? "—"} ticks or ${config.order_replacement_spread_fraction ?? "—"} × spread` },
    { label: "Minimum order age", value: `${config.order_replacement_min_age_secs ?? "—"} s` },
    { label: "Confirm a move", value: `${config.order_replacement_confirm_secs ?? "—"} s` },
    { label: "Reversal hysteresis", value: `${config.order_replacement_hysteresis_ticks ?? "—"} ticks` },
    { label: "Reprice cooldown / cap", value: `${config.reprice_cooldown_secs ?? "—"} s / ${config.max_reprices_per_market ?? "—"} per hour` },
  ];
}
