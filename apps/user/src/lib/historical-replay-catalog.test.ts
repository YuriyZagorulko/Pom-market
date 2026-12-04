import { describe, expect, it } from "vitest";

import {
  canReplayMarket,
  describeReplaySubmissionBlock,
  effectiveMarketPeriodMs,
  intersectPeriod,
  preflightCoverageReasons,
  resolveTimeRange,
  submissionBlockMessage,
  type ReplayCatalogMarket,
} from "./historical-replay-catalog";

function row(overrides: Partial<ReplayCatalogMarket> = {}): ReplayCatalogMarket {
  return {
    condition_id: "cond-a",
    yes_token_id: "yes",
    no_token_id: "no",
    events: 10,
    segments: 1,
    gaps: 0,
    l2_ready: true,
    backtest_ready: true,
    end_ts_sec: 1_700_000_000,
    first_ms: 1_000,
    last_ms: 5_000,
    ...overrides,
  };
}

describe("effectiveMarketPeriodMs", () => {
  it("prefers catalog timestamps when both catalog and segment are present", () => {
    expect(
      effectiveMarketPeriodMs(row({ first_ms: 100, last_ms: 200, catalog_min_ms: 50, catalog_max_ms: 300 })),
    ).toEqual({ first_ms: 50, last_ms: 300 });
  });

  it("ignores wider segment span than L2 catalog (preflight alignment)", () => {
    expect(
      effectiveMarketPeriodMs(row({ first_ms: 50, last_ms: 9_999, catalog_min_ms: 100, catalog_max_ms: 500 })),
    ).toEqual({ first_ms: 100, last_ms: 500 });
  });

  it("falls back to catalog timestamps when segment aggregates are absent", () => {
    expect(
      effectiveMarketPeriodMs(
        row({ first_ms: null, last_ms: null, catalog_min_ms: 500, catalog_max_ms: 900 }),
      ),
    ).toEqual({ first_ms: 500, last_ms: 900 });
  });

  it("returns empty when both sources are absent", () => {
    expect(
      effectiveMarketPeriodMs(row({ first_ms: null, last_ms: null, catalog_min_ms: null, catalog_max_ms: null })),
    ).toEqual({ first_ms: undefined, last_ms: undefined });
  });
});

describe("resolveTimeRange", () => {
  it("uses catalog fallback for full overlap", () => {
    const markets = [row({ first_ms: null, last_ms: null, catalog_min_ms: 1_000, catalog_max_ms: 4_000 })];
    const resolved = resolveTimeRange(markets, "full", "", "");
    expect(resolved.from_ms).toBe(1_000);
    expect(resolved.to_ms).toBe(4_000);
    expect(resolved.blockReason).toBeUndefined();
  });

  it("rejects when no period exists", () => {
    const markets = [row({ first_ms: null, last_ms: null, catalog_min_ms: null, catalog_max_ms: null })];
    const resolved = resolveTimeRange(markets, "full", "", "");
    expect(resolved.blockReason).toBe("no_market_period");
    expect(resolved.from_ms).toBeUndefined();
  });

  it("rejects non-overlapping multi-market windows", () => {
    const a = row({ condition_id: "a", first_ms: 100, last_ms: 200 });
    const b = row({ condition_id: "b", first_ms: 500, last_ms: 800 });
    const resolved = resolveTimeRange([a, b], "full", "", "");
    expect(resolved.blockReason).toBe("no_overlap");
  });

  it("accepts overlapping multi-market windows", () => {
    const a = row({ condition_id: "a", first_ms: 100, last_ms: 500 });
    const b = row({ condition_id: "b", first_ms: 200, last_ms: 400 });
    const resolved = resolveTimeRange([a, b], "full", "", "");
    expect(resolved.from_ms).toBe(200);
    expect(resolved.to_ms).toBe(400);
  });

  it("allows custom interval within overlap", () => {
    const markets = [row({ first_ms: 1_000, last_ms: 10_000 })];
    const resolved = resolveTimeRange(markets, "custom", "2000", "8000");
    expect(resolved.from_ms).toBe(2_000);
    expect(resolved.to_ms).toBe(8_000);
  });

  it("rejects custom interval outside overlap", () => {
    const markets = [row({ first_ms: 1_000, last_ms: 5_000 })];
    const resolved = resolveTimeRange(markets, "custom", "9000", "12000");
    expect(resolved.blockReason).toBe("custom_outside");
    expect(resolved.from_ms).toBeUndefined();
  });

  it("full overlap ends at catalog max when segment last_ms is later", () => {
    const markets = [
      row({ first_ms: 1_000, last_ms: 20_000, catalog_min_ms: 1_000, catalog_max_ms: 4_000 }),
    ];
    const resolved = resolveTimeRange(markets, "full", "", "");
    expect(resolved.to_ms).toBe(4_000);
    expect(resolved.from_ms).toBe(1_000);
  });
});

describe("preflightCoverageReasons", () => {
  it("matches backend end-of-period rejection when UI used segment bounds", () => {
    const markets = [
      row({ condition_id: "wide-seg", first_ms: 1_000, last_ms: 10_000, catalog_min_ms: 1_000, catalog_max_ms: 4_000 }),
    ];
    expect(preflightCoverageReasons(markets, 1_000, 10_000)).toEqual([
      "wide-seg does not cover the end of the requested period",
    ]);
    expect(preflightCoverageReasons(markets, 1_000, 4_000)).toEqual([]);
  });
});

describe("describeReplaySubmissionBlock", () => {
  it("reports no markets selected in pick mode", () => {
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: [row()],
      selected: {},
      chosenRows: [],
      timeRange: resolveTimeRange([], "full", "", ""),
      submitting: false,
    });
    expect(block.kind).toBe("no_markets_selected");
    expect(submissionBlockMessage(block)).toMatch(/Select at least one/);
  });

  it("allows submit when catalog fallback yields a valid range", () => {
    const markets = [row({ first_ms: null, last_ms: null, catalog_min_ms: 1, catalog_max_ms: 9 })];
    const chosen = markets.filter(canReplayMarket);
    const timeRange = resolveTimeRange(chosen, "full", "", "");
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: markets,
      selected: { [markets[0].condition_id]: true },
      chosenRows: chosen,
      timeRange,
      submitting: false,
    });
    expect(block.kind).toBe("ok");
    expect(intersectPeriod(chosen).first_ms).toBe(1);
  });

  it("blocks submit when resolved range still fails preflight coverage", () => {
    const markets = [
      row({
        condition_id: "m1",
        first_ms: 1_000,
        last_ms: 10_000,
        catalog_min_ms: 1_000,
        catalog_max_ms: 4_000,
      }),
    ];
    const chosen = markets.filter(canReplayMarket);
    const timeRange = {
      from_ms: 1_000,
      to_ms: 10_000,
      label: "forced bad range for test",
    };
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: markets,
      selected: { m1: true },
      chosenRows: chosen,
      timeRange,
      submitting: false,
    });
    expect(block.kind).toBe("custom_outside");
    expect(submissionBlockMessage(block)).toMatch(/does not cover the end/);
  });

  it("reports submitting state", () => {
    const markets = [row()];
    const timeRange = resolveTimeRange(markets, "full", "", "");
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: markets,
      selected: { [markets[0].condition_id]: true },
      chosenRows: markets,
      timeRange,
      submitting: true,
    });
    expect(block.kind).toBe("submitting");
  });
});