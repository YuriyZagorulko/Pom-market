import os from "node:os";
import path from "node:path";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [react()],
  cacheDir: path.join(os.tmpdir(), "pom-user-vitest-cache"),
  test: {
    environment: "node",
    environmentMatchGlobs: [["**/*.test.tsx", "jsdom"]],
    include: [
      "src/**/*.test.ts",
      "src/**/*.test.tsx",
      "../../packages/historical-data-ui/src/**/*.test.ts",
    ],
  },
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
      "@pom/format": path.resolve(__dirname, "../../packages/format/src/numeric-input.ts"),
      "@pom/historical-data-ui": path.resolve(__dirname, "../../packages/historical-data-ui/src"),
    },
  },
});
