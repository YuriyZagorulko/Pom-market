import { describe, expect, it } from "vitest";

import { errorText, formatCatalogLoadError } from "./catalog-load-error";

describe("formatCatalogLoadError", () => {
  it("explains a missing CLOB_CAPTURE_DATA_DIR", () => {
    const message = formatCatalogLoadError(new Error("CLOB_CAPTURE_DATA_DIR is required"));
    expect(message).toContain("CLOB_CAPTURE_DATA_DIR");
    expect(message).toMatch(/not configured/i);
    expect(message).toMatch(/Recording status/i);
  });

  it("passes through other catalog failures", () => {
    expect(formatCatalogLoadError(new Error("internal server error"))).toBe("internal server error");
  });
});

describe("errorText", () => {
  it("reads Error messages and stringifies other values", () => {
    expect(errorText(new Error("boom"))).toBe("boom");
    expect(errorText("plain")).toBe("plain");
  });
});
