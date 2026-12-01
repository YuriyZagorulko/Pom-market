import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.dirname(fileURLToPath(import.meta.url));
const prod = process.env.NODE_ENV === "production";

/** @type {import('next').NextConfig} */
const nextConfig = {
  distDir: process.env.NEXT_DIST_DIR || ".next",
  ...(prod ? { output: "standalone" } : {}),
  eslint: { ignoreDuringBuilds: true },
  webpack: (config) => {
    config.resolve.alias["@pom/format"] = path.join(root, "../../packages/format/src/numeric-input.ts");
    config.resolve.alias["@pom/historical-data-ui"] = path.join(root, "../../packages/historical-data-ui/src");
    return config;
  },
};

export default nextConfig;
