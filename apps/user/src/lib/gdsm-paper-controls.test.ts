import { describe, expect, it } from "vitest";

import {
  canStartPaper,
  canStopPaper,
  EMPTY_UNIVERSE_START_HINT,
  isAutomaticSelection,
  parseSelectionMode,
  startPaperLabel,
  stopPaperLabel,
} from "./gdsm-paper-controls";

describe("gdsm paper controls", () => {
  it("enables Start only when stopped-like and universe has markets (manual)", () => {
    expect(canStartPaper("stopped", 1, null, "manual")).toBe(true);
    expect(canStartPaper("draft", 2, null, "manual")).toBe(true);
    expect(canStartPaper("halted", 1, null, "manual")).toBe(true);
    expect(canStartPaper("running", 1, null, "manual")).toBe(false);
    expect(canStartPaper("stopped", 0, null, "manual")).toBe(false);
  });

  it("allows Start with empty universe in automatic mode", () => {
    expect(canStartPaper("stopped", 0, null, "automatic")).toBe(true);
    expect(isAutomaticSelection(parseSelectionMode({ selection_mode: "automatic" }))).toBe(true);
  });

  it("blocks both actions while a request is in flight", () => {
    expect(canStartPaper("stopped", 1, "start", "manual")).toBe(false);
    expect(canStopPaper("running", "start")).toBe(false);
    expect(canStartPaper("stopped", 1, "stop", "manual")).toBe(false);
    expect(canStopPaper("running", "stop")).toBe(false);
  });

  it("enables Stop only when running", () => {
    expect(canStopPaper("running", null)).toBe(true);
    expect(canStopPaper("stopped", null)).toBe(false);
    expect(canStopPaper("draft", null)).toBe(false);
  });

  it("shows loading labels on the active control", () => {
    expect(startPaperLabel("stopped", "start")).toBe("Starting…");
    expect(stopPaperLabel("running", "stop")).toBe("Stopping…");
  });

  it("documents empty-universe hint copy", () => {
    expect(EMPTY_UNIVERSE_START_HINT).toMatch(/No markets selected/);
  });
});