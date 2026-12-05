import { join } from "node:path";
import type { Selection } from "../selection";
import {
  differingKeys,
  inRoot,
  named,
  processDiffers,
  readingOf,
  same,
  unread
} from "../verify";
import {
  commandLine,
  loadedJestConfig,
  switchedOn,
  vouchedPreloads
} from "./host";

/**
 * Keys of jest's project configuration that change neither the modules a
 * test file loads, nor how they are found, nor which files are its tests:
 * where results and caches go, what is measured and reported, how long
 * things may take. Every other key, also one this does not know, must be as
 * in the run the selection was made for.
 *
 * Which files are tests is compared too (`testMatch`, `testRegex`,
 * `testPathIgnorePatterns`): the selection lists a file as not selected for
 * the runners it knows to take it, and with other patterns jest can take a
 * file that the selection lists as the test of another runner.
 */
export const HARMLESS_PROJECT_KEYS: ReadonlySet<string> = new Set([
  "bail",
  "cache",
  "cacheDirectory",
  "ci",
  "collectCoverage",
  "collectCoverageFrom",
  "coverageDirectory",
  "coveragePathIgnorePatterns",
  "coverageProvider",
  "coverageReporters",
  "coverageThreshold",
  "detectLeaks",
  "detectOpenHandles",
  "errorOnDeprecated",
  "expand",
  "filter",
  "forceCoverageMatch",
  "json",
  "logHeapUsage",
  "maxConcurrency",
  "maxWorkers",
  "noStackTrace",
  "notify",
  "notifyMode",
  "openHandlesTimeout",
  "outputFile",
  "reporters",
  "silent",
  "skipFilter",
  "slowTestThreshold",
  "testLocationInResults",
  "testTimeout",
  "useStderr",
  "verbose",
  "watchPathIgnorePatterns",
  "workerIdleMemoryLimit"
]);

/**
 * Keys of jest's project configuration whose strings are not looked at for
 * files the selection did not read ([`unread`]), besides the harmless ones:
 *
 * - where the run is (`rootDir`, `cwd`): directories that hold everything
 *   and name no module, and what names the project (`id`, `name`,
 *   `displayName`);
 * - patterns that say which files are tests, are left out of the module
 *   map, or are not transformed: a pattern loads nothing.
 *
 * Each of them is compared with the run the selection was made for. A
 * directory is exempt by its key, never by its path: `modulePaths` that
 * hold the root directory are a directory modules are found in.
 */
export const NOT_READ_KEYS: ReadonlySet<string> = new Set([
  ...HARMLESS_PROJECT_KEYS,
  "cwd",
  "displayName",
  "id",
  "modulePathIgnorePatterns",
  "name",
  "rootDir",
  "testMatch",
  "testPathIgnorePatterns",
  "testRegex",
  "transformIgnorePatterns"
]);

/**
 * Why the resolved project configuration `config` is not the one the
 * selection read, if it is not: it names a file or a directory of the
 * repository that the document does not list, or directories of modules
 * (`moduleDirectories`) besides `node_modules`, which are looked for above
 * every module and not at one path.
 */
export function readingDiffers(
  config: Record<string, unknown>,
  reading: Parameters<typeof unread>[2]
): string | undefined {
  const directories = config.moduleDirectories;
  const other = Array.isArray(directories)
    ? directories.find((name) => name !== "node_modules")
    : undefined;
  if (other !== undefined) {
    return `jest finds modules in directories named ${other} (\`moduleDirectories\`), which the selection does not follow`;
  }
  const missed = unread(config, NOT_READ_KEYS, reading);
  return missed
    ? `\`${missed.key}\` names ${missed.path}, which the selection did not read from the configuration`
    : undefined;
}

/** Keys of jest's global configuration that name code run for every test. */
const GLOBAL_KEYS = ["globalSetup", "globalTeardown", "rootDir"];

const thresholds = (config: Record<string, unknown> | undefined): boolean => {
  const value = config?.coverageThreshold;
  return (
    typeof value === "object" && value !== null && Object.keys(value).length > 0
  );
};

/**
 * Why no test file may be dropped for the coverage of the run, if none may:
 * coverage is measured and a threshold is checked. With fewer test files
 * less code is covered, and a threshold is then met or missed differently
 * than in the run of every test.
 *
 * `globalConfig` is the resolved one (jest 30 hands it to a sequencer).
 * Without it the answer is put together from `configured`, the global
 * configuration that the configuration file alone gives, and the words of
 * the command; a program that starts jest itself can switch coverage on
 * unseen, so a threshold of the configuration is enough there.
 */
export function thresholdsChecked(
  globalConfig: Record<string, unknown> | undefined,
  configured: Record<string, unknown> | undefined
): string | undefined {
  const why =
    "coverage is measured against a threshold, which fewer test files would change";
  if (globalConfig) {
    return globalConfig.collectCoverage && thresholds(globalConfig)
      ? why
      : undefined;
  }
  const words = commandLine();
  if (!words) {
    return thresholds(configured) ? why : undefined;
  }
  const checked =
    thresholds(configured) || switchedOn(words, ["coverageThreshold"]);
  const measured =
    Boolean(configured?.collectCoverage) ||
    switchedOn(words, ["coverage", "collectCoverage"]);
  return checked && measured ? why : undefined;
}

/** A test as jest hands it to a sequencer. */
export interface JestTest {
  path: string;
  context: { config: Record<string, unknown> };
}

const identity = (config: Record<string, unknown>): string =>
  JSON.stringify([config.id ?? config.name, config.rootDir]);

/** Runs `task` without what the configuration reader prints. */
async function quietly<T>(task: () => Promise<T>): Promise<T> {
  const { warn, error, log } = console;
  const quiet = () => undefined;
  console.warn = quiet;
  console.error = quiet;
  console.log = quiet;
  try {
    return await task();
  } finally {
    Object.assign(console, { warn, error, log });
  }
}

/**
 * Why the run of `tests` is not the run the selection was made for, if it
 * is not: jest in the package's directory with the configuration file of
 * the document and nothing else. `globalConfig` is what jest 30 hands a
 * sequencer.
 */
export async function runDiffers(
  selection: Selection,
  tests: JestTest[],
  globalConfig: Record<string, unknown> | undefined
): Promise<string | undefined> {
  const run = processDiffers(selection, "jest", vouchedPreloads());
  if (run.why !== undefined) {
    return run.why;
  }
  const { config } = run.assumptions;
  const reader = loadedJestConfig();
  if (!reader) {
    return "the configuration reader of this jest was not found";
  }
  let expected: Awaited<ReturnType<typeof reader.exports.readConfigs>>;
  try {
    expected = await quietly(() =>
      reader.exports.readConfigs(
        { $0: "jest", _: [], config: join(selection.root, config) },
        [process.cwd()]
      )
    );
  } catch (error) {
    return `the configuration ${config} cannot be read as the selection assumes (${error})`;
  }
  const projects = new Map(
    expected.configs.map((project) => [
      identity(project as Record<string, unknown>),
      project
    ])
  );
  for (const real of new Set(tests.map((test) => test.context.config))) {
    const project = projects.get(identity(real));
    if (!project) {
      return `jest runs a project in ${inRoot(selection.root, String(real.rootDir)) || "."} that ${config} alone does not give`;
    }
    const keys = differingKeys(project, real, HARMLESS_PROJECT_KEYS);
    if (keys.length > 0) {
      return `jest resolved another ${named(keys)} than ${config} alone gives`;
    }
    const why = readingDiffers(
      real,
      readingOf(selection, run.assumptions, [
        String(real.rootDir ?? process.cwd()),
        process.cwd()
      ])
    );
    if (why !== undefined) {
      return why;
    }
  }
  if (globalConfig) {
    const missed = unread(
      Object.fromEntries(
        GLOBAL_KEYS.filter((name) => name !== "rootDir").map((name) => [
          name,
          globalConfig[name]
        ])
      ),
      new Set(),
      readingOf(selection, run.assumptions, [
        String(globalConfig.rootDir ?? process.cwd()),
        process.cwd()
      ])
    );
    if (missed) {
      return `\`${missed.key}\` names ${missed.path}, which the selection did not read from the configuration`;
    }
    const keys = GLOBAL_KEYS.filter(
      (name) => !same(expected.globalConfig[name], globalConfig[name])
    );
    if (keys.length > 0) {
      return `jest resolved another ${named(keys)} than ${config} alone gives`;
    }
  } else if (
    expected.configs.length > 1 ||
    (expected.globalConfig.projects as unknown[] | undefined)?.length
  ) {
    return "this version of jest does not show a plugin the configuration of a run with projects (jest 30 does)";
  }
  return thresholdsChecked(globalConfig, expected.globalConfig);
}
