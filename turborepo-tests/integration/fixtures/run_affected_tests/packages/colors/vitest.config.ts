import { turboTrace } from "@turbo/trace/vitest";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [turboTrace()],
  test: {
    include: ["test/**/*.test.ts"],
  },
});
