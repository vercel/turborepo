import type { NextConfig } from "next";

const nextConfig: NextConfig = {
  transpilePackages: ["@repo/ui", "@repo/typeorm-service"],
  serverExternalPackages: ["typeorm"],
};

export default nextConfig;
