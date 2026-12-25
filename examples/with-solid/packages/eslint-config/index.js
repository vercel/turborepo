import js from "@eslint/js";
import { defineConfig, globalIgnores } from "eslint/config";
import eslintConfigPrettier from "eslint-config-prettier";
import turboConfig from "eslint-config-turbo/flat";
import solid from "eslint-plugin-solid/configs/v2";
import globals from "globals";
import tseslint from "typescript-eslint";

/**
 * Shared ESLint flat configuration for Solid 2 + TypeScript packages.
 * typescript-eslint uses its supported TypeScript compiler API peer, while
 * each workspace's TypeScript 7 pin supplies the native tsc executable.
 */
export const config = defineConfig(
  globalIgnores(["**/dist/**", "**/.turbo/**"]),
  js.configs.recommended,
  turboConfig,
  tseslint.configs.recommended,
  {
    files: ["**/*.{ts,tsx}"],
    extends: [solid],
  },
  {
    languageOptions: {
      globals: {
        ...globals.browser,
        ...globals.node,
      },
    },
  },
  eslintConfigPrettier,
);
