import { describe, expect, it } from "vitest";
import {
  HARD_CLOSE_PHRASE,
  actionBody,
  hardCloseBlocker,
  isPreviewStale,
  isTradingAction,
  marketUrl,
  modeTone,
  previewSecondsLeft,
  residualQuery,
  usd,
  validateDraft,
  type LiquidationPreview,
} from "./trading-lifecycle";

const at = Date.parse("2026-12-09T12:00:00Z");
const preview = (validUntil: string) => ({ preview_id: "p1", valid_until: validUntil, generated_at: "x" }) as unknown as LiquidationPreview;

describe("liquidation preview freshness", () => {
  it("counts down from the server valid_until", () => {
    expect(previewSecondsLeft("2026-12-09T12:01:00Z", at)).toBe(60);
    expect(previewSecondsLeft("2026-12-09T11:59:00Z", at)).toBeLessThan(0);
    expect(previewSecondsLeft(undefined, at)).toBe(0);
    expect(previewSecondsLeft("garbage", at)).toBe(0);
  });

  it("treats a missing or expired preview as stale", () => {
    expect(isPreviewStale(null, at)).toBe(true);
    expect(isPreviewStale(preview("2026-12-09T12:00:00Z"), at)).toBe(true);
    expect(isPreviewStale(preview("2026-12-09T12:00:30Z"), at)).toBe(false);
  });

  it("blocks HARD CLOSE without a fresh preview and the exact phrase", () => {
    expect(hardCloseBlocker(null, HARD_CLOSE_PHRASE, at)).toMatch(/Calculate/);
    expect(hardCloseBlocker(preview("2026-12-09T11:00:00Z"), HARD_CLOSE_PHRASE, at)).toMatch(/stale/);
    expect(hardCloseBlocker(preview("2026-12-09T12:05:00Z"), "close all", at)).toMatch(/Type CLOSE ALL/);
    expect(hardCloseBlocker(preview("2026-12-09T12:05:00Z"), HARD_CLOSE_PHRASE, at)).toBeNull();
  });
});

describe("modes", () => {
  it("tones", () => {
    expect(modeTone("RUN")).toBe("good");
    expect(modeTone("SOFT_CLOSE")).toBe("warn");
    expect(modeTone("EMERGENCY_STOP")).toBe("bad");
    expect(modeTone("HARD_CLOSE")).toBe("bad");
  });
});

describe("residual helpers", () => {
  it("builds the query without empty filters", () => {
    expect(residualQuery({})).toBe("");
    expect(residualQuery({ status: "active", market: "  ", min_exposure_usd: "50" })).toBe("?status=active&min_exposure_usd=50");
  });

  it("classifies trading actions (preview + confirm required)", () => {
    expect(isTradingAction("sell")).toBe(true);
    expect(isTradingAction("merge")).toBe(true);
    expect(isTradingAction("close")).toBe(true);
    expect(isTradingAction("cancel_orders")).toBe(true);
    expect(isTradingAction("note")).toBe(false);
    expect(isTradingAction("acknowledge")).toBe(false);
  });

  it("validates sells against the held position and price bounds", () => {
    const held = { yes: 10, no: 0 };
    expect(validateDraft({ action: "sell", leg: "YES", shares: "5" }, held)).toBeNull();
    expect(validateDraft({ action: "sell", leg: "YES", shares: "11" }, held)).toMatch(/Only 10/);
    expect(validateDraft({ action: "sell", leg: "NO", shares: "1" }, held)).toMatch(/Only 0/);
    expect(validateDraft({ action: "sell", leg: "YES", shares: "0" }, held)).toMatch(/positive/);
    expect(validateDraft({ action: "sell", leg: "YES", shares: "1", min_price: "1.5" }, held)).toMatch(/between 0 and 1/);
    expect(validateDraft({ action: "sell", shares: "1" }, held)).toMatch(/YES or NO/);
  });

  it("never lets an operator set RESOLVED by hand", () => {
    expect(validateDraft({ action: "set_status", status: "resolved" }, { yes: 0, no: 0 })).toMatch(/Choose/);
    expect(validateDraft({ action: "set_status", status: "monitoring" }, { yes: 0, no: 0 })).toBeNull();
  });

  it("requires a note body", () => {
    expect(validateDraft({ action: "note", note: "  " }, { yes: 0, no: 0 })).toMatch(/Write/);
  });

  it("builds the request body with the idempotency key and confirmation", () => {
    expect(actionBody({ action: "sell", leg: "NO", shares: "3", min_price: "" }, "k1", true)).toEqual({
      action: "sell",
      idempotency_key: "k1",
      confirm: true,
      leg: "NO",
      shares: "3",
    });
  });

  it("market url and money", () => {
    expect(marketUrl({ url: "https://polymarket.com/event/x" })).toBe("https://polymarket.com/event/x");
    expect(marketUrl({ slug: "abc" })).toBe("https://polymarket.com/event/abc");
    expect(marketUrl(null)).toBeNull();
    expect(usd("-12.5")).toBe("-$12.50");
    expect(usd(null)).toBe("—");
  });
});
