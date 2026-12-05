import { describe, expect, it } from "vitest";

import {
  canReplayMarket,
  deriveSelectionAfterCatalogLoad,
  describeReplaySubmissionBlock,
  effectiveMarketPeriodMs,
  formatPeriodSummary,
  intersectPeriod,
  mapDatasetMarketToReplayRow,
  mergeReplayCatalogFromSources,
  preflightCoverageReasons,
  resolveTimeRange,
  submissionBlockMessage,
  tokenPairFromDataset,
  type ReplayCatalogMarket,
  type ReplayDatasetMarket,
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

describe("mergeReplayCatalogFromSources", () => {
  it("maps dataset tokens and catalog timestamps into replay-ready rows", () => {
    const ds: ReplayDatasetMarket = {
      condition_id: "cond-hist",
      events: 4,
      segments: 2,
      gaps: 0,
      min_ts_ms: 1_700_000_000_000,
      max_ts_ms: 1_700_000_360_000,
      l2_ready: true,
      manifest_ok: true,
      tokens: {
        "yes-tok": { token_id: "yes-tok", books: 10 },
        "no-tok": { token_id: "no-tok", books: 8 },
      },
    };
    const merged = mergeReplayCatalogFromSources([ds], []);
    expect(merged).toHaveLength(1);
    expect(canReplayMarket(merged[0])).toBe(true);
    expect(merged[0].yes_token_id).toBe("yes-tok");
    expect(merged[0].no_token_id).toBe("no-tok");
    expect(merged[0].end_ts_sec).toBe(Math.ceil(1_700_000_360_000 / 1000));
    const range = resolveTimeRange(merged, "full", "", "");
    expect(range.from_ms).toBe(1_700_000_000_000);
    expect(range.to_ms).toBe(1_700_000_360_000);
  });

  it("does not inherit historical-data backtest blockers onto capture datasets", () => {
    const ds: ReplayDatasetMarket = {
      condition_id: "cond-a",
      min_ts_ms: 100,
      max_ts_ms: 500,
      l2_ready: true,
      gaps: 0,
      tokens: { yes: { token_id: "y1", books: 1 }, no: { token_id: "n1", books: 1 } },
    };
    const meta = [
      row({
        condition_id: "cond-a",
        backtest_ready: false,
        backtest_blockers: ["Not on trading watchlist"],
        yes_token_id: "",
      }),
    ];
    const merged = mergeReplayCatalogFromSources([ds], meta);
    expect(canReplayMarket(merged[0])).toBe(true);
    expect(merged[0].backtest_blockers).toBeUndefined();
  });

  it("merges watchlist metadata when present", () => {
    const ds: ReplayDatasetMarket = {
      condition_id: "cond-a",
      min_ts_ms: 100,
      max_ts_ms: 500,
      l2_ready: true,
      gaps: 0,
      tokens: { yes: { token_id: "y1", books: 1 }, no: { token_id: "n1", books: 1 } },
    };
    const meta = [
      row({
        condition_id: "cond-a",
        question: "Watchlist title",
        end_ts_sec: 9_999,
        yes_token_id: "stale-yes",
      }),
    ];
    const merged = mergeReplayCatalogFromSources([ds], meta);
    expect(merged[0].question).toBe("Watchlist title");
    expect(merged[0].yes_token_id).toBe("y1");
    expect(merged[0].end_ts_sec).toBe(9_999);
  });

  it("returns empty list for empty catalog input", () => {
    expect(mergeReplayCatalogFromSources([], [])).toEqual([]);
    const period = formatPeriodSummary(
      resolveTimeRange([], "full", "", ""),
      0,
      0,
    );
    expect(period.ok).toBe(false);
  });
});

describe("deriveSelectionAfterCatalogLoad", () => {
  it("defaults to all replay-ready when nothing valid is picked", () => {
    const catalog = [row({ condition_id: "a" }), row({ condition_id: "b", l2_ready: false })];
    const next = deriveSelectionAfterCatalogLoad(catalog, { selectionMode: "pick", selected: {} });
    expect(next.selectionMode).toBe("all");
    expect(next.selected).toEqual({});
    const range = resolveTimeRange(catalog.filter(canReplayMarket), "full", "", "");
    expect(range.from_ms).toBeDefined();
  });

  it("preserves valid picks on refresh", () => {
    const catalog = [row({ condition_id: "a" }), row({ condition_id: "b" })];
    const next = deriveSelectionAfterCatalogLoad(catalog, {
      selectionMode: "pick",
      selected: { a: true, b: false, gone: true },
    });
    expect(next.selectionMode).toBe("pick");
    expect(next.selected).toEqual({ a: true });
  });

  it("keeps all mode across refresh", () => {
    const catalog = [row()];
    const next = deriveSelectionAfterCatalogLoad(catalog, { selectionMode: "all", selected: { x: true } });
    expect(next.selectionMode).toBe("all");
    expect(next.selected).toEqual({});
  });
});

describe("formatPeriodSummary", () => {
  it("does not label missing selection as invalid range when replay-ready markets exist", () => {
    const summary = formatPeriodSummary(
      { label: "Select at least one replay-ready market", blockReason: "no_markets" },
      2,
      0,
    );
    expect(summary.ok).toBe(false);
    expect(summary.text).toMatch(/All replay-ready/);
    expect(summary.text).not.toMatch(/invalid/i);
  });

  it("reports overlapping multi-market windows in UTC ms", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 0, catalog_max_ms: 10_000 });
    const b = row({ condition_id: "b", catalog_min_ms: 5_000, catalog_max_ms: 8_000 });
    const resolved = resolveTimeRange([a, b], "full", "", "");
    expect(resolved.from_ms).toBe(5_000);
    expect(resolved.to_ms).toBe(8_000);
    expect(formatPeriodSummary(resolved, 2, 2).ok).toBe(true);
  });

  it("surfaces no-overlap explicitly", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 0, catalog_max_ms: 100 });
    const b = row({ condition_id: "b", catalog_min_ms: 200, catalog_max_ms: 300 });
    const resolved = resolveTimeRange([a, b], "full", "", "");
    expect(resolved.blockReason).toBe("no_overlap");
    expect(formatPeriodSummary(resolved, 2, 2).text).toMatch(/no overlapping/);
  });

  it("rejects reversed custom millisecond range", () => {
    const markets = [row({ catalog_min_ms: 1_000, catalog_max_ms: 10_000 })];
    const resolved = resolveTimeRange(markets, "custom", "9000", "2000");
    expect(resolved.blockReason).toBe("custom_outside");
  });
});

describe("tokenPairFromDataset", () => {
  it("prefers yes/no hints in token ids", () => {
    expect(
      tokenPairFromDataset({
        "tok-yes": { token_id: "poly-yes-1", books: 1 },
        "tok-no": { token_id: "poly-no-9", books: 1 },
      }),
    ).toEqual({ yes_token_id: "poly-yes-1", no_token_id: "poly-no-9" });
  });
});

describe("mapDatasetMarketToReplayRow coverage-only end time", () => {
  it("uses catalog max when watchlist end is absent", () => {
    const mapped = mapDatasetMarketToReplayRow({
      condition_id: "c1",
      max_ts_ms: 4_200_000,
      l2_ready: true,
      gaps: 0,
      tokens: { a: { token_id: "yes-a", books: 2 }, b: { token_id: "no-b", books: 2 } },
    });
    expect(mapped.end_ts_sec).toBe(Math.ceil(4_200_000 / 1000));
  });
});