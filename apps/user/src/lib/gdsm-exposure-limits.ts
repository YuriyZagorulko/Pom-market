/** Unpaired-exposure caps as served by `diagnostics.exposure_limits` (`gdsm/exposure_limits.rs`). */
export type ExposureLimitPercentages = {
  max_unpaired_per_market_pct: string;
  max_event_group_unpaired_pct: string;
  shared_event_exposure_pct: string;
  max_unpaired_total_pct: string;
};

export type ExposureLimitsView = {
  mode: "dynamic" | "fixed" | string;
  bankroll_usd: string;
  percentages?: ExposureLimitPercentages | null;
  max_unpaired_per_market_usd: string;
  max_event_group_unpaired_usd: string;
  shared_event_exposure_usd?: string | null;
  max_unpaired_total_usd: string;
  error?: string | null;
};

export type ExposureLimitRow = { label: string; dollars: string; share: string };

/** Config keys the server derives from the bankroll when dynamic limits are on. */
export const DYNAMIC_LIMIT_KEYS: readonly string[] = [
  "max_unpaired_per_market_usd",
  "max_unpaired_total_usd",
  "max_event_group_unpaired_usd",
];

export function isDynamicLimitKey(dynamic: boolean, key: string): boolean {
  return dynamic && DYNAMIC_LIMIT_KEYS.includes(key);
}

function money(v: string | null | undefined): string {
  if (v === null || v === undefined || v === "") return "—";
  const n = Number(v);
  if (!Number.isFinite(n)) return String(v);
  return `$${n.toLocaleString("en-US", { maximumFractionDigits: 2 })}`;
}

function pct(v: string | undefined): string {
  if (v === undefined) return "fixed";
  const n = Number(v);
  return Number.isFinite(n) ? `${n}% of bankroll` : String(v);
}

export function exposureLimitRows(view: ExposureLimitsView): ExposureLimitRow[] {
  const p = view.percentages ?? undefined;
  const ownerWide = view.shared_event_exposure_usd ?? view.max_event_group_unpaired_usd;
  return [
    { label: "Max unpaired / market", dollars: money(view.max_unpaired_per_market_usd), share: pct(p?.max_unpaired_per_market_pct) },
    { label: "Max unpaired / event", dollars: money(view.max_event_group_unpaired_usd), share: pct(p?.max_event_group_unpaired_pct) },
    { label: "Owner-wide max unpaired / event", dollars: money(ownerWide), share: pct(p?.shared_event_exposure_pct) },
    { label: "Max unpaired total", dollars: money(view.max_unpaired_total_usd), share: pct(p?.max_unpaired_total_pct) },
  ];
}

export function exposureLimitsHeadline(view: ExposureLimitsView): string {
  if (view.error) return `Limits closed: ${view.error}`;
  return view.mode === "dynamic"
    ? `Dynamic: derived from bankroll ${money(view.bankroll_usd)}`
    : "Fixed dollar limits";
}
