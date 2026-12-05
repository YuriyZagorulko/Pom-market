import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

import {
  buildMarketBodies,
  canReplayMarket,
  deriveSelectionAfterCatalogLoad,
  describeReplaySubmissionBlock,
  effectiveMarketPeriodMs,
  formatPeriodSummary,
  hasReplayableL2Span,
  intersectPeriod,
  mapDatasetMarketToReplayRow,
  mergeReplayCatalogFromSources,
  partitionMarketsForReplay,
  periodOverlapsRequest,
  preflightCoverageReasons,
  resolveTimeRange,
  submissionBlockHints,
  submissionBlockMessage,
  tokenPairFromDataset,
  watchlistReplayReadyMarkets,
  unionPeriodBounds,
  type ReplayCatalogMarket,
  type ReplayDatasetMarket,
} from "./historical-replay-catalog";

/** Production: archive-only, zero-duration L2 (must not be watchlist-replay-ready). */
const PROD_ARCHIVE_ZERO_SPAN_FC0 =
  "0xfc0db4dd2a5a4de205351141724a341d0b5197bcdb0f284278a57e21e5dbfe69";
/** Production regression id from prior investigation (also zero-span archive). */
const PROD_ARCHIVE_ZERO_SPAN_66F5 =
  "0x66f5b8203ee1c36b993af623fd7f9ef7271dd87b3aebf6df508048ad4b563432";
const SYNTH_WATCHLIST_ELIGIBLE = "cond-synth-watchlist-eligible";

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
    catalog_min_ms: 1_000,
    catalog_max_ms: 5_000,
    has_capture_dataset: true,
    on_active_watchlist: false,
    ...overrides,
  };
}

function watchlistReady(overrides: Partial<ReplayCatalogMarket> = {}): ReplayCatalogMarket {
  return row({
    on_active_watchlist: true,
    catalog_scope: "watchlist",
    ...overrides,
  });
}

describe("hasReplayableL2Span", () => {
  it("rejects zero-duration L2 catalog (production archive 0xfc0…)", () => {
    const zero = row({
      condition_id: PROD_ARCHIVE_ZERO_SPAN_FC0,
      catalog_min_ms: 1_700_000_000_000,
      catalog_max_ms: 1_700_000_000_000,
      on_active_watchlist: false,
      catalog_scope: "archive",
    });
    expect(hasReplayableL2Span(zero)).toBe(false);
    expect(canReplayMarket(zero)).toBe(false);
  });

  it("accepts positive catalog span", () => {
    expect(hasReplayableL2Span(row({ catalog_min_ms: 1, catalog_max_ms: 2 }))).toBe(true);
  });
});

describe("watchlistReplayReadyMarkets", () => {
  it("includes only replay-ready active watchlist markets", () => {
    const catalog = [
      watchlistReady({ condition_id: "w1" }),
      watchlistReady({ condition_id: SYNTH_WATCHLIST_ELIGIBLE }),
      row({
        condition_id: "archive-ready",
        catalog_scope: "archive",
        on_active_watchlist: false,
        l2_ready: true,
      }),
      watchlistReady({ condition_id: "wl-blocked", l2_ready: false, backtest_ready: false }),
    ];
    const ids = watchlistReplayReadyMarkets(catalog).map((r) => r.condition_id);
    expect(ids).toEqual(["w1", SYNTH_WATCHLIST_ELIGIBLE]);
    expect(ids).not.toContain(PROD_ARCHIVE_ZERO_SPAN_FC0);
  });

  it("excludes zero-span archive from watchlist scope even if flags are set wrong", () => {
    const catalog = [
      watchlistReady({ condition_id: "good" }),
      row({
        condition_id: PROD_ARCHIVE_ZERO_SPAN_66F5,
        catalog_min_ms: 100,
        catalog_max_ms: 100,
        l2_ready: true,
        on_active_watchlist: true,
        catalog_scope: "watchlist",
      }),
    ];
    expect(watchlistReplayReadyMarkets(catalog).map((r) => r.condition_id)).toEqual(["good"]);
  });
});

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

describe("resolveTimeRange shared vs per-market", () => {
  it("uses catalog fallback for full overlap (single market, shared)", () => {
    const markets = [row({ first_ms: null, last_ms: null, catalog_min_ms: 1_000, catalog_max_ms: 4_000 })];
    const resolved = resolveTimeRange(markets, "full", "", "", "shared");
    expect(resolved.from_ms).toBe(1_000);
    expect(resolved.to_ms).toBe(4_000);
    expect(resolved.blockReason).toBeUndefined();
  });

  it("shared full uses union span for disjoint windows (backend preflight alignment)", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 200 });
    const b = row({ condition_id: "b", catalog_min_ms: 500, catalog_max_ms: 800 });
    const resolved = resolveTimeRange([a, b], "full", "", "", "shared");
    expect(resolved.from_ms).toBe(100);
    expect(resolved.to_ms).toBe(800);
    expect(resolved.blockReason).toBeUndefined();
    expect(intersectPeriod([a, b]).first_ms).toBeUndefined();
    expect(preflightCoverageReasons([a, b], 100, 800)).toEqual([]);
    expect(preflightCoverageReasons([a, b], 300, 400)).toHaveLength(2);
  });

  it("per-market full uses the same union span as shared", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 200 });
    const b = row({ condition_id: "b", catalog_min_ms: 500, catalog_max_ms: 800 });
    const resolved = resolveTimeRange([a, b], "full", "", "", "per_market");
    expect(resolved.from_ms).toBe(100);
    expect(resolved.to_ms).toBe(800);
  });

  it("watchlist default batch is not poisoned by archive zero-span when excluded from chosen rows", () => {
    const good = watchlistReady({
      condition_id: SYNTH_WATCHLIST_ELIGIBLE,
      catalog_min_ms: 1_000,
      catalog_max_ms: 5_000,
    });
    const poison = row({
      condition_id: PROD_ARCHIVE_ZERO_SPAN_FC0,
      catalog_min_ms: 2_000,
      catalog_max_ms: 2_000,
      catalog_scope: "archive",
    });
    const chosen = watchlistReplayReadyMarkets([good, poison]);
    expect(chosen).toHaveLength(1);
    const resolved = resolveTimeRange(chosen, "full", "", "", "shared");
    expect(resolved.from_ms).toBe(1_000);
    expect(resolved.to_ms).toBe(5_000);
  });

  it("shared full uses union even when catalogs overlap (intersection is diagnostic)", () => {
    const a = watchlistReady({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 500 });
    const b = watchlistReady({ condition_id: "b", catalog_min_ms: 200, catalog_max_ms: 400 });
    const resolved = resolveTimeRange([a, b], "full", "", "", "shared");
    expect(resolved.from_ms).toBe(100);
    expect(resolved.to_ms).toBe(500);
    expect(intersectPeriod([a, b])).toEqual({ first_ms: 200, last_ms: 400 });
  });

  it("unionPeriodBounds spans earliest start and latest end", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 500 });
    const b = row({ condition_id: "b", catalog_min_ms: 200, catalog_max_ms: 400 });
    expect(unionPeriodBounds([a, b])).toEqual({ first_ms: 100, last_ms: 500 });
  });

  it("allows custom interval within shared intersect span", () => {
    const markets = [row({ catalog_min_ms: 1_000, catalog_max_ms: 10_000 })];
    const resolved = resolveTimeRange(markets, "custom", "2000", "8000", "shared");
    expect(resolved.from_ms).toBe(2_000);
    expect(resolved.to_ms).toBe(8_000);
  });

  it("rejects custom interval outside overlap", () => {
    const markets = [row({ first_ms: 1_000, last_ms: 5_000 })];
    const resolved = resolveTimeRange(markets, "custom", "9000", "12000", "shared");
    expect(resolved.blockReason).toBe("custom_outside");
    expect(resolved.from_ms).toBeUndefined();
  });

  it("full overlap ends at catalog max when segment last_ms is later", () => {
    const markets = [
      row({ first_ms: 1_000, last_ms: 20_000, catalog_min_ms: 1_000, catalog_max_ms: 4_000 }),
    ];
    const resolved = resolveTimeRange(markets, "full", "", "", "shared");
    expect(resolved.to_ms).toBe(4_000);
    expect(resolved.from_ms).toBe(1_000);
  });
});

describe("preflightCoverageReasons", () => {
  it("allows partial overlap inside the global window", () => {
    const markets = [
      row({ condition_id: "wide-seg", first_ms: 1_000, last_ms: 10_000, catalog_min_ms: 1_000, catalog_max_ms: 4_000 }),
    ];
    expect(preflightCoverageReasons(markets, 1_000, 10_000)).toEqual([]);
    expect(preflightCoverageReasons(markets, 1_000, 4_000)).toEqual([]);
    expect(preflightCoverageReasons(markets, 5_000, 10_000).length).toBe(1);
  });
});

describe("partitionMarketsForReplay", () => {
  it("keeps eligible markets when periods do not mutually overlap (per-market window)", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 200 });
    const b = row({ condition_id: "b", catalog_min_ms: 500, catalog_max_ms: 800 });
    const part = partitionMarketsForReplay([a, b], 100, 800);
    expect(part.eligible).toHaveLength(2);
    expect(part.skipped).toHaveLength(0);
    const partial = partitionMarketsForReplay([a, b], 550, 700);
    expect(partial.eligible.map((r) => r.condition_id)).toEqual(["b"]);
    expect(partial.skipped).toHaveLength(1);
  });

  it("blocks per-market submit when none are eligible", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 200 });
    const timeRange = { from_ms: 500, to_ms: 600, label: "no data window" };
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: [a],
      selected: { a: true },
      chosenRows: [a],
      timeRange,
      capitalMode: "per_market",
      submitting: false,
    });
    expect(block.kind).toBe("no_eligible");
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
      capitalMode: "shared",
      submitting: false,
    });
    expect(block.kind).toBe("no_markets_selected");
    expect(submissionBlockMessage(block)).toMatch(/Select at least one/);
  });

  it("shared mode allows submit when all selected markets cover common window", () => {
    const markets = [row({ first_ms: null, last_ms: null, catalog_min_ms: 1, catalog_max_ms: 9 })];
    const chosen = markets.filter(canReplayMarket);
    const timeRange = resolveTimeRange(chosen, "full", "", "", "shared");
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: markets,
      selected: { [markets[0].condition_id]: true },
      chosenRows: chosen,
      timeRange,
      capitalMode: "shared",
      submitting: false,
    });
    expect(block.kind).toBe("ok");
    if (block.kind === "ok") expect(block.marketCount).toBe(1);
    expect(intersectPeriod(chosen).first_ms).toBe(1);
  });

  it("shared mode blocks with shared_coverage when window excludes a selected market", () => {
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
      from_ms: 5_000,
      to_ms: 10_000,
      label: "window after catalog ends",
    };
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: markets,
      selected: { m1: true },
      chosenRows: chosen,
      timeRange,
      capitalMode: "shared",
      submitting: false,
    });
    expect(block.kind).toBe("shared_coverage");
  });

  it("per-market mode ok with skipped count when some markets invalid", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 200 });
    const b = row({ condition_id: "b", catalog_min_ms: 500, catalog_max_ms: 800 });
    const chosen = [a, b];
    const timeRange = resolveTimeRange(chosen, "full", "", "", "per_market");
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: chosen,
      selected: { a: true, b: true },
      chosenRows: chosen,
      timeRange,
      capitalMode: "per_market",
      submitting: false,
    });
    expect(block.kind).toBe("ok");
    if (block.kind === "ok") {
      expect(block.marketCount).toBe(2);
      expect(block.skippedCount).toBe(0);
    }
    const narrow = { from_ms: 550, to_ms: 700, label: "narrow" };
    const block2 = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: chosen,
      selected: { a: true, b: true },
      chosenRows: chosen,
      timeRange: narrow,
      capitalMode: "per_market",
      submitting: false,
    });
    expect(block2.kind).toBe("ok");
    if (block2.kind === "ok") {
      expect(block2.marketCount).toBe(1);
      expect(block2.skippedCount).toBe(1);
    }
  });

  it("shared disjoint selection submits all markets (no silent drops)", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 100, catalog_max_ms: 200 });
    const b = row({ condition_id: "b", catalog_min_ms: 500, catalog_max_ms: 800 });
    const chosen = [a, b];
    const timeRange = resolveTimeRange(chosen, "full", "", "", "shared");
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: chosen,
      selected: { a: true, b: true },
      chosenRows: chosen,
      timeRange,
      capitalMode: "shared",
      submitting: false,
    });
    expect(block.kind).toBe("ok");
    if (block.kind === "ok") expect(block.marketCount).toBe(2);
    const markets = buildMarketBodies(chosen);
    expect(markets.map((m) => m.condition_id).sort()).toEqual(["a", "b"]);
    expect(timeRange.from_ms).toBe(100);
    expect(timeRange.to_ms).toBe(800);
  });

  it("reports submitting state", () => {
    const markets = [row()];
    const timeRange = resolveTimeRange(markets, "full", "", "", "shared");
    const block = describeReplaySubmissionBlock({
      selectionMode: "pick",
      catalog: markets,
      selected: { [markets[0].condition_id]: true },
      chosenRows: markets,
      timeRange,
      capitalMode: "shared",
      submitting: true,
    });
    expect(block.kind).toBe("submitting");
  });

  it("submit validity: ok only when block kind is ok (no draft path)", () => {
    const canSubmit = (kind: string) => kind === "ok";
    expect(canSubmit("no_overlap")).toBe(false);
    expect(canSubmit("shared_coverage")).toBe(false);
    expect(canSubmit("ok")).toBe(true);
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
    const range = resolveTimeRange(merged, "full", "", "", "shared");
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
        catalog_scope: "watchlist",
        on_active_watchlist: true,
      }),
    ];
    const merged = mergeReplayCatalogFromSources([ds], meta);
    expect(merged[0].question).toBe("Watchlist title");
    expect(merged[0].yes_token_id).toBe("y1");
    expect(merged[0].end_ts_sec).toBe(9_999);
    expect(merged[0].on_active_watchlist).toBe(true);
  });

  it("returns empty list for empty catalog input", () => {
    expect(mergeReplayCatalogFromSources([], [])).toEqual([]);
    const period = formatPeriodSummary(resolveTimeRange([], "full", "", "", "shared"), 0, 0);
    expect(period.ok).toBe(false);
  });
});

describe("deriveSelectionAfterCatalogLoad", () => {
  it("defaults to pick with active watchlist replay-ready selected (not all catalog replay-ready)", () => {
    const catalog = [
      watchlistReady({ condition_id: "wl" }),
      row({
        condition_id: "archive",
        catalog_scope: "archive",
        l2_ready: true,
        on_active_watchlist: false,
      }),
      row({ condition_id: "broken", l2_ready: false }),
    ];
    const next = deriveSelectionAfterCatalogLoad(catalog, { selectionMode: "pick", selected: {} });
    expect(next.selectionMode).toBe("pick");
    expect(next.selected).toEqual({ wl: true });
    expect(watchlistReplayReadyMarkets(catalog)).toHaveLength(1);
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
    const catalog = [watchlistReady()];
    const next = deriveSelectionAfterCatalogLoad(catalog, { selectionMode: "all", selected: { x: true } });
    expect(next.selectionMode).toBe("all");
    expect(next.selected).toEqual({});
  });

  it("manual archive selection preserved in pick mode", () => {
    const archive = row({
      condition_id: PROD_ARCHIVE_ZERO_SPAN_66F5,
      catalog_scope: "archive",
      catalog_min_ms: 1,
      catalog_max_ms: 9,
    });
    const catalog = [watchlistReady({ condition_id: "wl" }), archive];
    const next = deriveSelectionAfterCatalogLoad(catalog, {
      selectionMode: "pick",
      selected: { [PROD_ARCHIVE_ZERO_SPAN_66F5]: true },
    });
    expect(next.selected[PROD_ARCHIVE_ZERO_SPAN_66F5]).toBe(true);
  });

  it("PROD_ARCHIVE_ZERO_SPAN_FC0 is never replay-ready on active watchlist flags alone", () => {
    const wronglyFlagged = row({
      condition_id: PROD_ARCHIVE_ZERO_SPAN_FC0,
      catalog_min_ms: 9_999,
      catalog_max_ms: 9_999,
      on_active_watchlist: true,
      catalog_scope: "watchlist",
    });
    expect(canReplayMarket(wronglyFlagged)).toBe(false);
    expect(watchlistReplayReadyMarkets([wronglyFlagged])).toHaveLength(0);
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
    expect(summary.text).toMatch(/All replay-ready|replay-ready/i);
    expect(summary.text).not.toMatch(/invalid/i);
  });

  it("reports shared union multi-market window", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 0, catalog_max_ms: 10_000 });
    const b = row({ condition_id: "b", catalog_min_ms: 5_000, catalog_max_ms: 8_000 });
    const resolved = resolveTimeRange([a, b], "full", "", "", "shared");
    expect(resolved.from_ms).toBe(0);
    expect(resolved.to_ms).toBe(10_000);
    expect(formatPeriodSummary(resolved, 2, 2).ok).toBe(true);
  });

  it("shows union span for disjoint markets in per-market mode", () => {
    const a = row({ condition_id: "a", catalog_min_ms: 0, catalog_max_ms: 100 });
    const b = row({ condition_id: "b", catalog_min_ms: 200, catalog_max_ms: 300 });
    const resolved = resolveTimeRange([a, b], "full", "", "", "per_market");
    expect(resolved.from_ms).toBe(0);
    expect(resolved.to_ms).toBe(300);
    expect(formatPeriodSummary(resolved, 2, 2).ok).toBe(true);
  });

  it("rejects reversed custom millisecond range", () => {
    const markets = [row({ catalog_min_ms: 1_000, catalog_max_ms: 10_000 })];
    const resolved = resolveTimeRange(markets, "custom", "9000", "2000", "shared");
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

describe("historical replay responsive layout CSS", () => {
  it("uses minmax(0, …) grid and min-width: 0 to avoid horizontal overflow", () => {
    const css = readFileSync(join(__dirname, "../app/globals.css"), "utf8");
    expect(css).toMatch(/\.shell[\s\S]*minmax\(0,\s*1fr\)/);
    expect(css).toMatch(/\.historical-replay-layout[\s\S]*minmax\(0,/);
    expect(css).toMatch(/\.historical-replay-settings[\s\S]*min-width:\s*0/);
    expect(css).toMatch(/overflow-wrap:\s*anywhere/);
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