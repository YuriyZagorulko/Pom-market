import { describe, expect, it } from "vitest";
import { pathMatches } from "./desk-nav";

describe("desk nav active state", () => {
  it("highlights backtesting hub and legacy /backtests routes", () => {
    expect(pathMatches("/backtesting", "/backtesting")).toBe(true);
    expect(pathMatches("/backtests/historical", "/backtesting")).toBe(true);
    expect(pathMatches("/historical-replay", "/backtesting")).toBe(false);
  });

  it("highlights historical replay nested routes", () => {
    expect(pathMatches("/historical-replay", "/historical-replay")).toBe(true);
    expect(pathMatches("/historical-replay/abc", "/historical-replay")).toBe(true);
  });

  it("highlights strategy lab nested routes", () => {
    expect(pathMatches("/strategy-lab", "/strategy-lab")).toBe(true);
    expect(pathMatches("/strategy-lab/new", "/strategy-lab")).toBe(true);
    expect(pathMatches("/strategy-lab/uuid", "/strategy-lab")).toBe(true);
  });
});