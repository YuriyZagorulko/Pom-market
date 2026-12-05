import { describe, expect, it } from "vitest";
import { formatDuration, formatEta, progressPercent, stageLabel } from "./historical-replay-progress";

describe("historical-replay-progress", () => {
  it("labels known stages", () => {
    expect(stageLabel("gdsm_execution")).toBe("GDSM execution");
  });

  it("computes percent from steps", () => {
    expect(progressPercent({ total_steps: 100, completed_steps: 25 })).toBe(25);
  });

  it("does not fabricate ETA display", () => {
    expect(formatEta(null)).toBe("—");
    expect(formatEta(undefined)).toBe("—");
  });

  it("formats elapsed time", () => {
    expect(formatDuration(125)).toBe("2m 5s");
  });
});