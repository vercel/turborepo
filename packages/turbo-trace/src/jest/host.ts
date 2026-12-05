import { createRequire } from "node:module";
import { dirname, join } from "node:path";

/** What the plugin uses of `jest-config`. */
export interface JestConfigModule {
  readConfigs(
    argv: Record<string, unknown>,
    projects: string[]
  ): Promise<{ configs: object[]; globalConfig: Record<string, unknown> }>;
}

/**
 * The `jest-config` that the running jest loaded, from the module cache.
 * A package manager can install one version several times (one for each set
 * of peers), and then jest loads several copies: any of them reads a
 * configuration as the others do. `undefined` when there is none, or when
 * the copies are of different versions.
 */
export function loadedJestConfig():
  | { filename: string; exports: JestConfigModule }
  | undefined {
  const hits = Object.keys(require.cache)
    .filter((file) => /[\\/]jest-config[\\/]build[\\/]index\.js$/.test(file))
    .sort();
  const versions = new Set(
    hits.map((file) => {
      try {
        return String(
          require(join(dirname(file), "..", "package.json")).version
        );
      } catch {
        return file;
      }
    })
  );
  const module = versions.size === 1 ? require.cache[hits[0]] : undefined;
  return typeof module?.exports?.readConfigs === "function"
    ? { filename: module.filename, exports: module.exports }
    : undefined;
}

/** The variable that names the sequencer the plugin's sequencer extends. */
export const BASE_SEQUENCER = "TURBO_TRACE_JEST_SEQUENCER";

/**
 * The sequencer of the running jest when the configuration names none:
 * `@jest/test-sequencer`, as `jest-config` finds it.
 */
export function defaultSequencer(): string | undefined {
  const config = loadedJestConfig();
  try {
    return config
      ? createRequire(config.filename).resolve("@jest/test-sequencer")
      : undefined;
  } catch {
    return undefined;
  }
}
