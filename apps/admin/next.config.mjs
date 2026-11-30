import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.dirname(fileURLToPath(import.meta.url));
const api = process.env.API_INTERNAL_URL || "http://127.0.0.1:4321";
const prod = process.env.NODE_ENV === "production";

/** @type {import('next').NextConfig} */
const nextConfig = {
  distDir: process.env.NEXT_DIST_DIR || ".next",
  ...(prod ? { output: "standalone" } : {}),
  transpilePackages: ["@pom/historical-data-ui"],
  eslint: { ignoreDuringBuilds: true },
  webpack: (config) => {
    config.resolve.alias["@pom/historical-data-ui"] = path.join(root, "../../packages/historical-data-ui/src");
    return config;
  },
  async rewrites() {
    return [
      { source: "/api/:path*", destination: `${api}/api/:path*` },
      { source: "/health", destination: `${api}/health` },
    ];
  },
};

export default nextConfig;
