import { defineConfig } from "tsdown";

export default defineConfig({
  entry: {
    index: "src/index.ts",
    bin: "src/bin.ts",
    jest: "src/jest.ts",
    "jest/filter": "src/jest/filter.ts",
    "jest/sequencer": "src/jest/sequencer.ts",
    "jest/placeholder": "src/jest/placeholder.ts",
    vitest: "src/vitest.ts"
  },
  format: ["cjs"],
  dts: false,
  outExtensions: () => ({
    js: ".js"
  })
});
