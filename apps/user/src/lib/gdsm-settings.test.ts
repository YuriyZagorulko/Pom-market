import { describe, expect, it } from "vitest";
import {
  MIN_SCAN_INTERVAL_SECS,
  RECOMMENDED_SCAN_INTERVAL_SECS,
  creationDefaultRows,
  inactiveReason,
  inputBounds,
  replacementRows,
  settingsError,
} from "./gdsm-settings";

describe("scan interval bounds", () => {
  it("matches the backend floor and the recommended default", () => {
    expect(MIN_SCAN_INTERVAL_SECS).toBe(60);
    expect(RECOMMENDED_SCAN_INTERVAL_SECS).toBe(300);
    expect(inputBounds("selection_scan_interval_secs")).toEqual({ min: 60, max: 86_400, step: "1" });
  });

  it("refuses values the worker cannot honour", () => {
    for (const bad of [0, 5, 15, 30, 59, 86_401]) {
      expect(settingsError({ selection_scan_interval_secs: bad })).toMatch(/selection_scan_interval_secs/);
    }
    for (const ok of [60, 300, 900, 86_400]) {
      expect(settingsError({ selection_scan_interval_secs: ok })).toBeNull();
    }
  });
});

describe("settingsError", () => {
  it("accepts the paper defaults", () => {
    expect(
      settingsError({
        reserve_ratio: "0.30",
        min_clip_usd: "15",
        max_clip_usd: "40",
        max_pair_cost: "0.98",
        min_net_edge: "0.01",
        max_spread: "0.06",
        horizon_min_days: 7,
        horizon_max_days: 90,
        max_open_orders: 40,
      }),
    ).toBeNull();
  });

  it("refuses inverted ranges, out-of-price ceilings and blanks", () => {
    expect(settingsError({ min_clip_usd: "40", max_clip_usd: "15" })).toMatch(/max_clip_usd/);
    expect(settingsError({ horizon_min_days: 120, horizon_max_days: 90 })).toMatch(/horizon/);
    expect(settingsError({ max_pair_cost: "1.2" })).toMatch(/max_pair_cost/);
    expect(settingsError({ min_net_edge: "-0.01" })).toMatch(/min_net_edge/);
    expect(settingsError({ reserve_ratio: "1" })).toMatch(/reserve_ratio/);
    expect(settingsError({ min_depth_usd: "" })).toMatch(/required/);
  });
});

describe("inactiveReason", () => {
  const smartHoldFirst = { order_replacement_policy: "smart", hold_first: true };

  it("flags legacy reprice fields under smart replacement", () => {
    expect(inactiveReason(smartHoldFirst, "min_meaningful_improve_ticks")).toMatch(/Legacy/);
    expect(inactiveReason({ order_replacement_policy: "legacy" }, "min_meaningful_improve_ticks")).toBeNull();
  });

  it("flags the 48 h timeout and unwind settings under hold-first", () => {
    expect(inactiveReason(smartHoldFirst, "second_leg_timeout_secs")).toMatch(/hold-first/);
    expect(inactiveReason(smartHoldFirst, "unwind_enabled")).toMatch(/never unwound/);
    expect(inactiveReason({ hold_first: false }, "second_leg_timeout_secs")).toBeNull();
  });

  it("leaves acting fields alone", () => {
    expect(inactiveReason(smartHoldFirst, "max_pair_cost")).toBeNull();
  });
});

describe("creationDefaultRows", () => {
  it("summarises what a new strategy starts with", () => {
    const rows = creationDefaultRows({
      selection_mode: "automatic",
      selection_scan_interval_secs: 300,
      market_rotation: { enabled: true },
      max_pair_cost: "0.98",
      min_net_edge: "0.01",
      min_clip_usd: "15",
      max_clip_usd: "40",
      exposure_limits_pct: {
        max_unpaired_per_market_pct: "5",
        max_event_group_unpaired_pct: "5",
        max_unpaired_total_pct: "21",
      },
      hold_first: true,
      second_leg_window_secs: 2_592_000,
      max_concurrent_markets: 20,
      max_open_orders: 40,
    });
    const byLabel = Object.fromEntries(rows.map((r) => [r.label, r.value]));
    expect(byLabel["Market selection"]).toBe("Automatic discovery");
    expect(byLabel["Scan pause"]).toBe("300 s between discovery passes");
    expect(byLabel["Pair ceiling / min edge"]).toBe("0.98 / 0.01");
    expect(byLabel["Unpaired limits"]).toContain("21% total");
    expect(byLabel["Second-leg window"]).toBe("30 days");
    expect(byLabel["Execution"]).toBe("Paper only");
  });
});

describe("replacementRows", () => {
  it("shows the effective smart settings only under smart", () => {
    expect(replacementRows({ order_replacement_policy: "legacy" })).toEqual([]);
    const rows = replacementRows({
      order_replacement_policy: "smart",
      order_replacement_min_ticks: 2,
      order_replacement_spread_fraction: "0.5",
      order_replacement_min_age_secs: 120,
      order_replacement_confirm_secs: 45,
      order_replacement_hysteresis_ticks: 2,
      reprice_cooldown_secs: 30,
      max_reprices_per_market: 12,
    });
    expect(rows.map((r) => r.value)).toContain("120 s");
    expect(rows.map((r) => r.value)).toContain("45 s");
  });
});
