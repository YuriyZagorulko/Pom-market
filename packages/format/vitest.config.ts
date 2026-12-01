import { defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    environment: "node",
    include: ["src/**/*.test.ts", "../historical-data-ui/src/**/*.test.ts"],
  },
});
