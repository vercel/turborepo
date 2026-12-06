import { createRequire } from "node:module";
import { readFileSync, realpathSync } from "node:fs";
import { dirname, join, sep } from "node:path";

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
 * The words of jest's command line, when this process was started by
 * jest's own binary (`bin/jest.js` of an installed `jest` or `jest-cli`):
 * then they are every option of the run that is not in its configuration.
 * `undefined` for a program that starts jest itself, with options this
 * cannot see: a binary of the repository is one, whatever its name is.
 */
export function commandLine(): string[] | undefined {
  const main = process.argv[1] ?? "";
  let script = main;
  try {
    script = realpathSync(main);
  } catch {
    // Not a file: as it is written.
  }
  if (
    !/[\\/]bin[\\/]jest(\.js)?$/.test(script) ||
    !script.split(sep).includes("node_modules")
  ) {
    return undefined;
  }
  try {
    const { name } = JSON.parse(
      readFileSync(join(dirname(script), "..", "package.json"), "utf8")
    );
    return name === "jest" || name === "jest-cli"
      ? process.argv.slice(2)
      : undefined;
  } catch {
    return undefined;
  }
}

/**
 * The values that `words` give the options `names` (`--reporters a b`,
 * `--reporters=a`), as jest's own parser reads a list.
 */
export function optionValues(words: string[], names: string[]): string[] {
  const values: string[] = [];
  for (let index = 0; index < words.length; index += 1) {
    const word = words[index];
    if (word === "--") {
      break;
    }
    if (!word.startsWith("--")) {
      continue;
    }
    const equals = word.indexOf("=");
    if (
      !names.includes(camel(word.slice(2, equals === -1 ? undefined : equals)))
    ) {
      continue;
    }
    if (equals !== -1) {
      values.push(word.slice(equals + 1));
    }
    while (index + 1 < words.length && !words[index + 1].startsWith("-")) {
      values.push(words[(index += 1)]);
    }
  }
  return values;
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

/**
 * The variable that carries the transformers of the repository whose
 * options the configuration vouches for
 * (`withTurboTrace(config, { transformers })`) to the sequencer, as the
 * configuration wrote them.
 */
export const VOUCHED_TRANSFORMERS = "TURBO_TRACE_JEST_TRANSFORMERS";

/** The strings of the list that the variable `name` carries. */
function vouchedList(name: string): string[] {
  try {
    const list: unknown = JSON.parse(process.env[name] ?? "[]");
    return Array.isArray(list)
      ? list.filter((item): item is string => typeof item === "string")
      : [];
  } catch {
    return [];
  }
}

/** The packages of [`VOUCHED_PRELOADS`]. */
export const vouchedPreloads = (): string[] => vouchedList(VOUCHED_PRELOADS);

/** The transformers of [`VOUCHED_TRANSFORMERS`]. */
export const vouchedTransformers = (): string[] =>
  vouchedList(VOUCHED_TRANSFORMERS);
