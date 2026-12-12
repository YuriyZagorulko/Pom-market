import { describe, expect, it } from "vitest";
import {
  exposureLimitRows,
  exposureLimitsHeadline,
  isDynamicLimitKey,
  type ExposureLimitsView,
} from "./gdsm-exposure-limits";

const standard = {
  max_unpaired_per_market_pct: "5",
  max_event_group_unpaired_pct: "5",
  shared_event_exposure_pct: "5",
  max_unpaired_total_pct: "21",
};

describe("exposureLimitRows", () => {
  it("shows dollars and bankroll shares for dynamic limits", () => {
    const view: ExposureLimitsView = {
      mode: "dynamic",
      bankroll_usd: "10000",
      percentages: standard,
      max_unpaired_per_market_usd: "500",
      max_event_group_unpaired_usd: "500",
      shared_event_exposure_usd: "500",
      max_unpaired_total_usd: "2100",
    };
    expect(exposureLimitRows(view)).toEqual([
      { label: "Max unpaired / market", dollars: "$500", share: "5% of bankroll" },
      { label: "Max unpaired / event", dollars: "$500", share: "5% of bankroll" },
      { label: "Owner-wide max unpaired / event", dollars: "$500", share: "5% of bankroll" },
      { label: "Max unpaired total", dollars: "$2,100", share: "21% of bankroll" },
    ]);
    expect(exposureLimitsHeadline(view)).toBe("Dynamic: derived from bankroll $10,000");
  });

  it("marks fixed limits and falls back to the event cap for the owner-wide row", () => {
    const view: ExposureLimitsView = {
      mode: "fixed",
      bankroll_usd: "2500",
      max_unpaired_per_market_usd: "2000",
      max_event_group_unpaired_usd: "3000",
      shared_event_exposure_usd: null,
      max_unpaired_total_usd: "3000",
    };
    expect(exposureLimitRows(view)[2]).toEqual({
      label: "Owner-wide max unpaired / event",
      dollars: "$3,000",
      share: "fixed",
    });
    expect(exposureLimitsHeadline(view)).toBe("Fixed dollar limits");
  });

  it("explains closed limits", () => {
    const view: ExposureLimitsView = {
      mode: "dynamic",
      bankroll_usd: "0",
      percentages: standard,
      max_unpaired_per_market_usd: "0",
      max_event_group_unpaired_usd: "0",
      shared_event_exposure_usd: "0",
      max_unpaired_total_usd: "0",
      error: "dynamic exposure limits need a positive configured bankroll (got 0)",
    };
    expect(exposureLimitsHeadline(view)).toMatch(/^Limits closed: /);
    expect(exposureLimitRows(view)[3].dollars).toBe("$0");
  });

  it("locks only the derived keys when dynamic", () => {
    expect(isDynamicLimitKey(true, "max_unpaired_total_usd")).toBe(true);
    expect(isDynamicLimitKey(true, "max_clip_usd")).toBe(false);
    expect(isDynamicLimitKey(false, "max_unpaired_total_usd")).toBe(false);
  });
});
