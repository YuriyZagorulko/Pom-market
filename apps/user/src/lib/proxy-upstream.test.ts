import { describe, expect, it } from "vitest";
import { buildProxyResponseHeaders } from "./proxy-upstream";

describe("buildProxyResponseHeaders", () => {
  it("forwards set-cookie from upstream", () => {
    const upstream = new Response("{}", {
      headers: {
        "content-type": "application/json",
        "set-cookie": "pom_refresh=abc; Path=/; HttpOnly; SameSite=Lax",
      },
    });
    const headers = buildProxyResponseHeaders(upstream);
    expect(headers.get("content-type")).toBe("application/json");
    expect(headers.get("set-cookie")).toContain("pom_refresh=abc");
  });
});