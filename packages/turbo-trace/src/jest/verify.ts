import { join } from "node:path";
import type { Selection } from "../selection";
import { differingKeys, inRoot, named, processDiffers, same } from "../verify";
import { loadedJestConfig } from "./host";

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

/** Keys of jest's global configuration that name code run for every test. */
const GLOBAL_KEYS = ["globalSetup", "globalTeardown", "rootDir"];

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
  const run = processDiffers(selection, "jest");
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
  }
  if (globalConfig) {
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
  return undefined;
}
