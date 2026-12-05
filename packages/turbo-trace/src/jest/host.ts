import { createRequire } from "node:module";
import { realpathSync } from "node:fs";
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

/**
 * The variable that says the configuration itself lets a run without test
 * files pass (`passWithNoTests`), set by `withTurboTrace`, which overrides
 * the value for the runs in which the plugin drops every file.
 */
export const PASSES_WITHOUT_TESTS = "TURBO_TRACE_JEST_PASSES_WITHOUT_TESTS";

/**
 * The words of jest's command line, when this process was started by
 * jest's own binary: then they are every option of the run that is not in
 * its configuration. `undefined` for a program that starts jest itself,
 * with options this cannot see.
 */
export function commandLine(): string[] | undefined {
  const main = process.argv[1] ?? "";
  let script = main;
  try {
    script = realpathSync(main);
  } catch {
    // Not a file: as it is written.
  }
  return /[\\/]jest(-cli)?[\\/]bin[\\/]jest(\.js)?$/.test(script)
    ? process.argv.slice(2)
    : undefined;
}

const camel = (name: string): string =>
  name.replace(/-([a-z])/g, (_, letter: string) => letter.toUpperCase());

/**
 * Whether `words` switch on one of the options `names` (`passWithNoTests`,
 * also written `--pass-with-no-tests`, with `=true`, or as the one-letter
 * form `short` alone or in a group), as jest's own parser reads them.
 */
export function switchedOn(
  words: string[],
  names: string[],
  short?: string
): boolean {
  for (const word of words) {
    if (word === "--") {
      break;
    }
    if (short && /^-[A-Za-z]+$/.test(word) && word.includes(short)) {
      return true;
    }
    if (!word.startsWith("--")) {
      continue;
    }
    const equals = word.indexOf("=");
    const name = camel(word.slice(2, equals === -1 ? undefined : equals));
    const value = equals === -1 ? "true" : word.slice(equals + 1);
    if (names.includes(name) && value !== "false" && value !== "0") {
      return true;
    }
  }
  return false;
}

/**
 * The variable that carries the installed packages the configuration
 * vouches for as preloaded modules (`withTurboTrace(config, { preloads })`)
 * to the sequencer, which jest loads by its path.
 */
export const VOUCHED_PRELOADS = "TURBO_TRACE_JEST_PRELOADS";

/** The packages of [`VOUCHED_PRELOADS`]. */
export function vouchedPreloads(): string[] {
  try {
    const list: unknown = JSON.parse(process.env[VOUCHED_PRELOADS] ?? "[]");
    return Array.isArray(list)
      ? list.filter((item): item is string => typeof item === "string")
      : [];
  } catch {
    return [];
  }
}
