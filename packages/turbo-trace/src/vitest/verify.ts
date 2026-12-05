import { createRequire } from "node:module";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import type { Selection } from "../selection";
import {
  at,
  canonical,
  differingKeys,
  named,
  processDiffers,
  same
} from "../verify";

/** The key of vitest 5's resolved configuration that holds its projects. */
const PROJECTS = "resolvedProjects";

/**
 * Keys of vitest's resolved configuration that change neither the modules a
 * test file loads, nor how they are found, nor which files are its tests:
 * how the run is watched, reported, measured, timed and spread over
 * workers, and what leaves test files out (`exclude`, `dir`, a shard, a
 * filter). Every other key, also one this does not know, must be as in the
 * run the selection was made for: `include` is one, because with other
 * patterns vitest can take a file that the selection lists as the test of
 * another runner.
 */
export const HARMLESS_KEYS: ReadonlySet<string> = new Set([
  // What is left of the command line: its words, and the short forms of
  // options that are compared under their names.
  "--",
  "_cliFilters",
  "c",
  // The file is compared as vite's `configFile`.
  "config",
  "providedOptions",
  "r",
  "reporter",
  "t",
  "u",
  "w",
  "allowOnly",
  "api",
  "bail",
  "cache",
  "changed",
  "cliExclude",
  "cliOptions",
  "color",
  "coverage",
  "dir",
  "exclude",
  "fileParallelism",
  "filters",
  "hideSkippedTests",
  "hookTimeout",
  "inspect",
  "inspectBrk",
  "inspector",
  "logHeapUsage",
  "maxConcurrency",
  "maxWorkers",
  "mergeReports",
  "minWorkers",
  "open",
  "outputFile",
  "passWithNoTests",
  "pool",
  "printConsoleTrace",
  "project",
  "related",
  "reporters",
  // Compared project by project.
  PROJECTS,
  "retry",
  "run",
  "sequence",
  "shard",
  "silent",
  "slowTestThreshold",
  "snapshotOptions",
  "standalone",
  "teardownTimeout",
  "testNamePattern",
  "testTimeout",
  "ui",
  "update",
  "watch"
]);

/**
 * The values of vite's resolved configuration that decide what a module is
 * and where it is found.
 */
export const VITE_VALUES = [
  "configFile",
  "root",
  "mode",
  "envDir",
  "resolve.alias",
  "resolve.conditions",
  "resolve.mainFields",
  "resolve.extensions",
  "resolve.dedupe",
  "resolve.preserveSymlinks",
  "define",
  "ssr.noExternal",
  "ssr.external",
  "ssr.resolve"
];

/**
 * A resolved configuration of vitest in the form that is compared, without
 * the values below a compared key that are harmless: where vitest caches
 * what it transforms, whether the files of a browser run in parallel, and
 * of the options of each pool everything but the options of `node`.
 */
export function comparable(
  config: Record<string, unknown>
): Record<string, unknown> {
  const form = canonical(config) as Record<string, unknown>;
  const below = (key: string) =>
    typeof form[key] === "object" && form[key] !== null
      ? (form[key] as Record<string, Record<string, unknown> | undefined>)
      : {};
  delete below("server").deps?.cacheDir;
  delete (below("browser") as Record<string, unknown>).fileParallelism;
  if ("poolOptions" in form) {
    form.poolOptions = Object.fromEntries(
      Object.entries(below("poolOptions")).map(([pool, options]) => [
        pool,
        options?.execArgv
      ])
    );
  }
  return form;
}

/** What the plugin uses of a running vitest. */
export interface Vitest {
  config: Record<string, unknown>;
  vite?: { config: Record<string, unknown> };
  server?: { config: Record<string, unknown> };
}

export interface Resolved {
  vitestConfig: Record<string, unknown>;
  viteConfig: Record<string, unknown>;
}

/** What the plugin uses of `vitest/node`: an ES module. */
interface VitestNode {
  resolveConfig?: (options: Record<string, unknown>) => Promise<unknown>;
}

/**
 * A resolved configuration in one form. `resolveConfig` of vitest 3 and 4
 * gives vitest's and vite's; that of vitest 5 gives vite's with vitest's as
 * its `test`, and each project there as vite's and the project's.
 */
function resolved(answer: unknown): Resolved | undefined {
  if (typeof answer !== "object" || answer === null) {
    return undefined;
  }
  const { vitestConfig, viteConfig, projectConfig, test } = answer as Record<
    string,
    Record<string, unknown> | undefined
  >;
  const own = vitestConfig ?? projectConfig;
  if (own && viteConfig) {
    return { vitestConfig: own, viteConfig };
  }
  return test
    ? { vitestConfig: test, viteConfig: answer as Record<string, unknown> }
    : undefined;
}

let resolving = 0;

/** Whether a configuration is being resolved for a comparison: the plugin does nothing in it. */
export const comparing = (): boolean => resolving > 0;

const pluginNames = (config: Record<string, unknown>): string[] =>
  ((config.plugins as { name?: string }[] | undefined) ?? []).map((plugin) =>
    String(plugin?.name)
  );

/**
 * Why the run of `vitest` is not the run the selection was made for, if it
 * is not: vitest in the package's directory with the configuration file of
 * the document and nothing else.
 */
export async function runDiffers(
  selection: Selection,
  vitest: Vitest
): Promise<string | undefined> {
  const run = processDiffers(selection, "vitest");
  if (run.why !== undefined) {
    return run.why;
  }
  const { config } = run.assumptions;
  const vite = (vitest.vite ?? vitest.server)?.config;
  if (!vite) {
    return "this vitest does not show a plugin its resolved configuration";
  }
  let expected: Resolved;
  resolving += 1;
  try {
    const node = createRequire(join(process.cwd(), "package.json")).resolve(
      "vitest/node"
    );
    const { resolveConfig }: VitestNode = await import(
      pathToFileURL(node).href
    );
    if (typeof resolveConfig !== "function") {
      return "this vitest cannot resolve a configuration for a plugin";
    }
    const answer = resolved(
      await resolveConfig({
        config: join(selection.root, config),
        run: true,
        watch: false
      })
    );
    if (!answer) {
      return "this vitest resolves a configuration in a form the plugin does not know";
    }
    expected = answer;
  } catch (error) {
    return `the configuration ${config} cannot be read as the selection assumes (${error})`;
  } finally {
    resolving -= 1;
  }
  return configDiffers(
    expected,
    { vitestConfig: vitest.config, viteConfig: vite },
    config
  );
}

/**
 * Why the configuration vitest resolved (`actual`) is not the one that the
 * file `config` alone gives (`expected`), if it is not.
 */
export function configDiffers(
  expected: Resolved,
  actual: Resolved,
  config: string,
  ofProject = false
): string | undefined {
  const than = `than ${config} alone gives`;
  const values = VITE_VALUES.filter(
    (path) => !same(at(expected.viteConfig, path), at(actual.viteConfig, path))
  );
  if (values.length > 0) {
    return `vitest resolved another ${named(values)} ${than}`;
  }
  if (!same(pluginNames(expected.viteConfig), pluginNames(actual.viteConfig))) {
    return `vitest runs with other plugins ${than}`;
  }
  const keys = differingKeys(
    comparable(expected.vitestConfig),
    comparable(actual.vitestConfig),
    HARMLESS_KEYS
  );
  if (keys.length > 0) {
    return `vitest resolved another ${named(keys)} ${than}`;
  }
  // Vitest 5 resolves the projects with the root: each is compared as the
  // root is.
  const projects = [expected, actual].map(
    (side) => side.vitestConfig[PROJECTS]
  );
  if (ofProject || projects.every((list) => list === undefined)) {
    return undefined;
  }
  const [wanted, real] = projects.map((list) =>
    Array.isArray(list) ? list.map(resolved) : undefined
  );
  if (!wanted || !real || wanted.length !== real.length) {
    return `vitest resolved other projects ${than}`;
  }
  for (const [index, project] of wanted.entries()) {
    const other = real[index];
    const why =
      project && other
        ? configDiffers(project, other, config, true)
        : `vitest resolved other projects ${than}`;
    if (why !== undefined) {
      return why;
    }
  }
  return undefined;
}
