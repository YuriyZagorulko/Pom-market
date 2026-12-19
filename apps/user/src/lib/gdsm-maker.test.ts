import { describe, expect, it } from "vitest";
import {
  MAKER_DEFAULTS,
  MAKER_NUMBERS,
  activeComponents,
  calibrationOf,
  cents,
  flowBasisLabel,
  decisionLabel,
  entryScenarioLine,
  horizonLabel,
  makerConfigError,
  makerConfigFromForm,
  makerConfigOf,
  makerHeadline,
  pct,
  slotState,
  type MakerMarket,
} from "./gdsm-maker";

describe("maker settings block", () => {
  it("reads as the backend defaults when the strategy stores no block: every component on", () => {
    expect(makerConfigOf({})).toEqual(MAKER_DEFAULTS);
    expect(makerConfigOf(null)).toEqual(MAKER_DEFAULTS);
    const stored = makerConfigOf({ maker_quoting: {} });
    expect(stored).toEqual(MAKER_DEFAULTS);
    expect(activeComponents(stored)).toEqual([
      "adaptive price",
      "inventory skew",
      "adverse-selection protection",
      "opportunity scoring",
      "first-purchase completion",
      "adaptive size",
    ]);
    expect(makerHeadline(stored)).toMatch(/^On: adaptive price/);
  });

  it("says so when every component is switched off", () => {
    const off = {
      ...MAKER_DEFAULTS,
      adaptive_price: false,
      inventory_skew: false,
      adverse_selection: false,
      opportunity_scoring: false,
      complete_initial_entry: false,
      adaptive_size: false,
    };
    expect(activeComponents(off)).toEqual([]);
    expect(makerHeadline(off)).toMatch(/^Every component is off/);
  });

  it("fills missing fields from the backend defaults", () => {
    const stored = makerConfigOf({ maker_quoting: { adaptive_price: false, waiting_max_markets: 12 } });
    expect(stored.adaptive_price).toBe(false);
    expect(stored.min_advantage_pct).toBe("25");
    expect(stored.min_exit_probability).toBe("0.05");
    expect(activeComponents(stored)).toContain("waiting inventory (12)");
    expect(activeComponents(stored)).not.toContain("adaptive price");
  });

  it("reads switches and numbers from the form and keeps untouched fields", () => {
    const form = new FormData();
    form.set("maker_adaptive_price", "on");
    form.set("maker_max_improve_ticks", "2");
    form.set("maker_toxicity_pause_at", "0.55");
    form.set("maker_waiting_after_secs", "");
    const next = makerConfigFromForm(form, { ...MAKER_DEFAULTS, adaptive_price: false });
    expect(next.adaptive_price).toBe(true);
    // An unchecked box is off.
    expect(next.inventory_skew).toBe(false);
    expect(next.max_improve_ticks).toBe(2);
    // Decimals travel as strings, as the API stores them.
    expect(next.toxicity_pause_at).toBe("0.55");
    expect(next.waiting_after_secs).toBe(1800);
    expect(next.fill_horizons_secs).toEqual([60, 300, 900, 3600]);
  });
});

describe("maker settings validation", () => {
  it("accepts the defaults and the profile", () => {
    expect(makerConfigError({ ...MAKER_DEFAULTS })).toBeNull();
    expect(makerConfigError({ ...MAKER_DEFAULTS, waiting_max_markets: 21 })).toBeNull();
  });

  it("refuses what the backend refuses", () => {
    expect(makerConfigError({ ...MAKER_DEFAULTS, max_improve_ticks: 4 })).toMatch(/between 0 and 3/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, max_improve_ticks: 1.5 })).toMatch(/whole number/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, decision_horizon_secs: 30 })).toMatch(/between 60/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, max_size_reduction: "1" })).toMatch(/between 0 and 0.99/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, min_exit_probability: "1.5" })).toMatch(/between 0 and 1/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, flow_prior_prints: "101" })).toMatch(/between 0 and 100/);
    expect(
      makerConfigError({ ...MAKER_DEFAULTS, min_advantage_pct: "60", min_reprice_advantage_pct: "50" }),
    ).toMatch(/at least the advantage/);
    expect(
      makerConfigError({ ...MAKER_DEFAULTS, toxicity_reduce_at: "0.7", toxicity_pause_at: "0.6" }),
    ).toMatch(/ordered/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, size_min_usd: "300", size_max_usd: "250" })).toMatch(/smallest order/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, size_max_usd: "600" })).toMatch(/between 0.01 and 500/);
    expect(makerConfigError({ ...MAKER_DEFAULTS, size_confident_samples: "2" })).toMatch(/between 4 and 1000/);
  });

  it("no longer carries the removed confidence threshold", () => {
    expect("min_flow_samples" in MAKER_DEFAULTS).toBe(false);
    expect(MAKER_NUMBERS.some((f) => (f.key as string) === "min_flow_samples")).toBe(false);
  });

  it("has a bound for every editable number", () => {
    for (const field of MAKER_NUMBERS) {
      expect(field.max).toBeGreaterThan(field.min);
      expect(MAKER_DEFAULTS[field.key]).not.toBeUndefined();
      const value = Number(MAKER_DEFAULTS[field.key]);
      expect(value).toBeGreaterThanOrEqual(field.min);
      expect(value).toBeLessThanOrEqual(field.max);
    }
  });
});

describe("maker diagnostics formatting", () => {
  it("labels decisions and falls back to the code", () => {
    expect(decisionLabel("adaptive")).toBe("Adaptive price");
    expect(decisionLabel("negative_ev")).toMatch(/expected value/);
    expect(decisionLabel("no_exit")).toMatch(/SELL or MERGE/);
    expect(decisionLabel("no_flow")).toMatch(/nothing trades/);
    expect(decisionLabel("something_new")).toBe("something_new");
  });

  it("states the exits a purchase counts on", () => {
    expect(entryScenarioLine(null)).toBe("");
    const line = entryScenarioLine({
      p_sell: 0.4,
      sell_price: 0.5,
      sell_net: 0.5,
      p_merge: 0.25,
      merge_bid: 0.5,
      merge_net: 0.48,
      merge_capital: 0.5,
      p_exit: 0.55,
      hold_value: 0.46,
      price_risk: 0.01,
      adverse_cost: 0,
      cycle_days: 1,
      carry: 0.0002,
    });
    expect(line).toContain("SELL at 0.500: 40%");
    expect(line).toContain("then MERGE: 25%");
    expect(line).toContain("hold: 45%");
  });

  it("formats probabilities, horizons and cents", () => {
    expect(pct(0.256)).toBe("26%");
    expect(pct(0.256, 1)).toBe("25.6%");
    expect(pct(null)).toBe("—");
    expect(horizonLabel(5)).toBe("5 s");
    expect(horizonLabel(900)).toBe("15 min");
    expect(horizonLabel(3600)).toBe("1 h");
    expect(cents(0.0125)).toBe("+1.25¢");
    expect(cents(-0.004)).toBe("-0.40¢");
    expect(cents(undefined)).toBe("—");
  });

  it("separates active slots, waiting inventory and watched markets", () => {
    const base = { in_slot: false, waiting: false } as MakerMarket;
    expect(slotState({ ...base, in_slot: true })).toBe("Active slot");
    expect(slotState({ ...base, waiting: true })).toBe("Waiting inventory (no slot)");
    expect(slotState(base)).toBe("Watched");
  });
});

describe("fill-probability calibration and flow basis", () => {
  it("reads the calibration block with censored orders and its ratio", () => {
    const cal = calibrationOf({
      buckets: [{ range_pct: [0, 20], orders: 10, predicted_pct: 12, filled_pct: 10, censored: 4, censored_expected: 0.2 }],
      complete: 10,
      censored: 4,
      fills: 1,
      expected_fills: 1.4,
      ratio: 0.714,
      sufficient: false,
    });
    expect(cal.censored).toBe(4);
    expect(cal.ratio).toBeCloseTo(0.714);
    expect(cal.sufficient).toBe(false);
  });

  it("reads an older bare list of buckets and an absent block", () => {
    const cal = calibrationOf([{ range_pct: [0, 20], orders: 40, predicted_pct: 10, filled_pct: 8 }]);
    expect(cal.complete).toBe(40);
    expect(cal.sufficient).toBe(true);
    expect(cal.ratio).toBeNull();
    expect(calibrationOf(undefined).buckets).toEqual([]);
  });

  it("labels where the trade rate comes from", () => {
    expect(flowBasisLabel("long")).toMatch(/long-run/);
    expect(flowBasisLabel("silence_cap")).toMatch(/silence/);
    expect(flowBasisLabel("other")).toBe("other");
    expect(flowBasisLabel(undefined)).toBe("—");
  });
});
