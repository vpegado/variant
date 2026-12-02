import path from "node:path";
import type { NextConfig } from "next";

const nextConfig: NextConfig = {
  // The client library is a local package (../../clients/typescript): widen the
  // workspace root so Turbopack can follow the symlink, and compile it like app code.
  turbopack: { root: path.resolve(process.cwd(), "../..") },
  transpilePackages: ["@variant/client"],
};

export default nextConfig;
