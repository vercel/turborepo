import { defineConfig } from "eslint/config";
import { config } from "@repo/eslint-config/library";

export default defineConfig([
  config,
  {
    rules: {
      "@typescript-eslint/no-explicit-any": "off",
      "@typescript-eslint/no-unsafe-function-type": "off",
    },
  },
]);
