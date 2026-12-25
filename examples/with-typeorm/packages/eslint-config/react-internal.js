import { defineConfig } from "eslint/config";
import pluginReactHooks from "eslint-plugin-react-hooks";
import globals from "globals";
import { config as baseConfig } from "./library.js";

/**
 * A custom ESLint configuration for internal (bundled by their consumer)
 * libraries that use React.
 */
export const config = defineConfig([
  baseConfig,
  {
    languageOptions: {
      globals: {
        ...globals.serviceworker,
        ...globals.browser,
      },
    },
  },
  pluginReactHooks.configs.flat.recommended,
]);
