import path from "node:path";
import type { NextConfig } from "next";

const nextConfig: NextConfig = {
  // The client library is a local package (../../clients/typescript): widen the
  // workspace root so Turbopack can follow the symlink, and compile it like app code.
  turbopack: { root: path.resolve(process.cwd(), "../..") },
  transpilePackages: ["@vpegado/variant-client"],
  // To open the dev server from another device (phone, tablet), list the hosts
  // it is opened as, e.g. ALLOWED_DEV_ORIGINS=192.168.1.54 in .env.local.
  allowedDevOrigins: process.env.ALLOWED_DEV_ORIGINS?.split(",").map((s) => s.trim()).filter(Boolean),
};

export default nextConfig;
