import { createRequire } from "node:module";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { realpathSync } from "node:fs";
import type { Assumptions, Selection } from "../selection";
import {
  at,
  canonical,
  conditionsDiffer,
  differingKeys,
  importedByStrings,
  named,
  processDiffers,
  readingOf,
  same,
  unread,
  unreadModule
} from "../verify";
import type { Reading } from "../verify";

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
 * Keys of vitest's resolved configuration whose strings are not looked at
 * for files the selection did not read ([`unread`]):
 *
 * - where the run is (`root`, `dir`, `config`) and what names it (`name`);
 * - patterns and filters that say which files are tests (`include`,
 *   `exclude`, `includeSource`, the words of the command): they load
 *   nothing;
 * - what the runner's own process writes and reports (`cache`, `coverage`,
 *   `outputFile`, `api`, and `reporters`, whose modules are looked at by
 *   themselves), and the files whose change makes a watching vitest run
 *   again (`forceRerunTriggers`, `watchTriggerPatterns`).
 *
 * Every other key is looked at, also a harmless one of the comparison: a
 * `pool` can be a file.
 */
export const NOT_READ_KEYS: ReadonlySet<string> = new Set([
  "--",
  "_cliFilters",
  "api",
  "cache",
  "cliExclude",
  "config",
  "coverage",
  "dir",
  "exclude",
  "filters",
  "forceRerunTriggers",
  "include",
  "includeSource",
  "name",
  "outputFile",
  "project",
  "providedOptions",
  "related",
  "reporter",
  "reporters",
  PROJECTS,
  "root",
  "watchTriggerPatterns"
]);

/**
 * Keys of vite's resolved configuration whose strings are not looked at
 * for files the selection did not read, or for code that imports one:
 *
 * - where the run is and what vite itself reads and writes there (`root`,
 *   `base`, `cacheDir`, `publicDir`, `envDir`, `configFile` and the files
 *   it was assembled from, which the document lists by itself);
 * - what vite builds, serves and optimizes outside a test run (`build`,
 *   `preview`, `server`, `optimizeDeps`, `worker`), also for each of its
 *   environments;
 * - `plugins` (objects; the selection has its own reading of them), `test`
 *   (looked at in its resolved form), what a program handed vite
 *   (`inlineConfig`: its resolved values are looked at), loggers, the
 *   variables of `.env` files (values of the code, not modules), and what
 *   vite keeps of a run (`packageCache`, `safeModulePaths`).
 *
 * Every other key is looked at, also one this does not know.
 */
export const VITE_NOT_READ_KEYS: ReadonlySet<string> = new Set([
  "base",
  "build",
  "builder",
  "bundleChain",
  "cacheDir",
  "configFile",
  "configFileDependencies",
  "customLogger",
  "decodedBase",
  "dev",
  "devtools",
  "env",
  "envDir",
  "fsDenyGlob",
  "inlineConfig",
  "logger",
  "mainConfig",
  "optimizeDeps",
  "packageCache",
  "plugins",
  "preview",
  "publicDir",
  "rawBase",
  "root",
  "safeModulePaths",
  "server",
  "test",
  "webSocketToken",
  "worker"
]);

/** The keys of [`VITE_NOT_READ_KEYS`] that an environment of vite has. */
const ENVIRONMENT_NOT_READ = ["build", "dev", "optimizeDeps", "plugins"];

/** Vite's resolved configuration in the form whose strings are looked at. */
function viteWalked(vite: Record<string, unknown>): Record<string, unknown> {
  const walked = Object.fromEntries(
    Object.entries(vite).filter(([key]) => !VITE_NOT_READ_KEYS.has(key))
  );
  const environments = vite.environments;
  if (typeof environments === "object" && environments !== null) {
    walked.environments = Object.fromEntries(
      Object.entries(environments).map(([name, environment]) => [
        name,
        typeof environment === "object" && environment !== null
          ? Object.fromEntries(
              Object.entries(environment).filter(
                ([key]) => !ENVIRONMENT_NOT_READ.includes(key)
              )
            )
          : environment
      ])
    );
  }
  return walked;
}

/**
 * The conditions that vite resolves `exports` with for the modules of a
 * project whose test environment is `environment`: those of vite's `ssr`
 * environment for tests that run in node (`node`, `edge-runtime`), and
 * those of its `client` environment for tests that run with a DOM
 * (`jsdom`, `happy-dom`, a browser). `undefined` for an environment the
 * plugin does not know, and for a configuration that names an environment
 * by the path of a test file (`environmentMatchGlobs`).
 *
 * Vite 6 and later resolve the conditions of each environment with their
 * defaults. Before, `resolve.conditions` are added to vite's own: `module`,
 * `node` or `browser`, and `development` or `production`.
 */
export function viteConditions(
  config: Record<string, unknown>,
  vite: Record<string, unknown> | undefined
): Set<string> | undefined {
  const environment = String(config.environment ?? "node");
  const globs = config.environmentMatchGlobs;
  const browser = (config.browser as { enabled?: unknown } | undefined)
    ?.enabled;
  const kind = browser
    ? "client"
    : ["node", "edge-runtime"].includes(environment)
      ? "ssr"
      : ["jsdom", "happy-dom"].includes(environment)
        ? "client"
        : undefined;
  if (!kind || (Array.isArray(globs) && globs.length > 0)) {
    return undefined;
  }
  const list = (path: string): string[] | undefined => {
    const value = at(vite, path);
    return Array.isArray(value) ? value.map(String) : undefined;
  };
  const own = list(`environments.${kind}.resolve.conditions`);
  const names = own ?? [
    ...((kind === "ssr" ? list("ssr.resolve.conditions") : undefined) ??
      list("resolve.conditions") ??
      []),
    "module",
    kind === "ssr" ? "node" : "browser",
    "development|production"
  ];
  const mode = vite?.isProduction === true ? "production" : "development";
  return new Set(
    names.map((name) => (name === "development|production" ? mode : name))
  );
}

/**
 * Why vite can enter a package of the repository through another file than
 * the selection followed, if it can: a package without `exports` is entered
 * through the first field of vite's lists of main fields that its manifest
 * has (`resolve.mainFields`, `ssr.resolve.mainFields`, those of each
 * environment of vite 6 and later), and then through `main`. The selection
 * follows the file behind each field the document names (`mainFields`;
 * `main` alone in a document that names none). A field of vite's lists
 * that is not among them keeps every test file.
 */
export function mainFieldsDiffer(
  assumptions: Assumptions,
  vite: Record<string, unknown> | undefined
): string | undefined {
  const followed = new Set(assumptions.mainFields ?? ["main"]);
  const keys = ["resolve.mainFields", "ssr.resolve.mainFields"];
  const environments = at(vite, "environments");
  if (typeof environments === "object" && environments !== null) {
    for (const name of Object.keys(environments).sort()) {
      keys.push(`environments.${name}.resolve.mainFields`);
    }
  }
  for (const key of keys) {
    const fields = at(vite, key);
    const other = Array.isArray(fields)
      ? fields.find((field) => !followed.has(String(field)))
      : undefined;
    if (other !== undefined) {
      return `vite enters packages through the field \`${String(other)}\` of their manifests (\`${key}\`), which the selection does not follow for the packages of the repository`;
    }
  }
  return undefined;
}

/**
 * Why the resolved configuration `config` of a project, with vite's
 * (`vite`), is not the one the selection read, if it is not: it names a
 * file or a directory of the repository that the document does not list,
 * or it holds code that imports one (`esbuild.jsxInject`).
 */
export function readingDiffers(
  config: Record<string, unknown>,
  vite: Record<string, unknown> | undefined,
  reading: Reading
): string | undefined {
  const reporter = unreadModule(config.reporters, reading);
  if (reporter !== undefined) {
    return `\`reporters\` names ${reporter}, which the selection did not read from the configuration`;
  }
  const walked = viteWalked(vite ?? {});
  const missed =
    unread(comparable(config), NOT_READ_KEYS, reading) ??
    unread(
      { "resolve.alias": at(vite, "resolve.alias") },
      new Set(),
      reading
    ) ??
    unread(walked, new Set(), reading);
  if (missed) {
    return `\`${missed.key}\` names ${missed.path}, which the selection did not read from the configuration`;
  }
  const imported = importedByStrings(walked, process.cwd());
  return imported
    ? `\`${imported.key}\` holds code that imports ${imported.module}, which the selection does not follow`
    : undefined;
}

/**
 * [`readingDiffers`] for a project of the run whose selection is
 * `selection`, and whether the conditions the project resolves `exports`
 * with are those of the selection ([`conditionsDiffer`],
 * [`viteConditions`]). `undefined` also when the document says nothing of
 * the run: nothing is dropped then anyway.
 */
export function projectReadingDiffers(
  selection: Selection,
  config: Record<string, unknown>,
  vite: Record<string, unknown> | undefined
): string | undefined {
  if (!selection.assumptions) {
    return undefined;
  }
  const root = String(config.root ?? vite?.root ?? process.cwd());
  return (
    readingDiffers(
      config,
      vite,
      readingOf(selection, selection.assumptions, [root, process.cwd()])
    ) ??
    conditionsDiffer(selection.assumptions, viteConditions(config, vite)) ??
    mainFieldsDiffer(selection.assumptions, vite)
  );
}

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
 * Keys of vite's resolved configuration that are not compared as they are:
 *
 * - `plugins`: compared by their names, and `test`: vitest's configuration
 *   as it is written, which is compared in its resolved form;
 * - `inlineConfig`: the options that vitest, or a program that starts it,
 *   hands vite before vite resolves them. What they change is a resolved
 *   value, and every resolved value is compared;
 * - `webSocketToken`: a random token of one server.
 *
 * Every other key, also one this does not know, must be as in the run the
 * selection was made for (vitest 3.1 to 5 resolve each of them alike for
 * the run and for the configuration alone): a program that starts vitest
 * with options of its own for vite changes one of them.
 */
export const VITE_NOT_COMPARED: ReadonlySet<string> = new Set([
  "inlineConfig",
  "plugins",
  "test",
  "webSocketToken"
]);

/**
 * The keys of vite's resolved configuration, but [`VITE_NOT_COMPARED`],
 * whose values differ between `expected` and `actual`. A value that cannot
 * be compared differs.
 */
export function viteKeysDiffering(
  expected: Record<string, unknown>,
  actual: Record<string, unknown>
): string[] {
  return [...new Set([...Object.keys(expected), ...Object.keys(actual)])]
    .sort()
    .filter((key) => {
      if (VITE_NOT_COMPARED.has(key)) {
        return false;
      }
      try {
        return !same(expected[key], actual[key]);
      } catch {
        return true;
      }
    });
}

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
  const deps = below("server").deps;
  delete deps?.cacheDir;
  // The dependencies that are inlined or left to node: a module is one of
  // them when any entry matches it, in whatever order vitest keeps them
  // (the run sorts a list that a resolved configuration has as written).
  for (const list of ["inline", "external"]) {
    const entries = deps?.[list];
    if (deps && Array.isArray(entries)) {
      deps[list] = entries.map((entry) => JSON.stringify(entry)).sort();
    }
  }
  // Vitest 3.2 lists a setup file here as a path and as a file URL in the
  // run, and once in a configuration that is only resolved: the files, once.
  if (deps && Array.isArray(deps.inlineFiles)) {
    deps.inlineFiles = [
      ...new Set(
        deps.inlineFiles.map((file: unknown) => {
          if (typeof file !== "string") {
            return file;
          }
          try {
            return realpathSync(
              file.startsWith("file://") ? fileURLToPath(file) : file
            );
          } catch {
            return file;
          }
        })
      )
    ].sort();
  }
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

/**
 * Why no test file may be dropped for the coverage of the run, if none may:
 * coverage is measured and a threshold is checked (also one for each file,
 * one that is updated, `100`). With fewer test files less code is covered,
 * and a threshold is then met or missed differently than in the run of
 * every test.
 */
export function thresholdsChecked(
  config: Record<string, unknown>
): string | undefined {
  const coverage = config.coverage as
    | { enabled?: unknown; thresholds?: unknown }
    | undefined;
  const thresholds = coverage?.thresholds;
  return coverage?.enabled &&
    typeof thresholds === "object" &&
    thresholds !== null &&
    Object.keys(thresholds).length > 0
    ? "coverage is measured against a threshold, which fewer test files would change"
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
  vitest: Vitest,
  vouched: string[] = []
): Promise<string | undefined> {
  const run = processDiffers(selection, "vitest", vouched);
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
  return (
    configDiffers(
      expected,
      { vitestConfig: vitest.config, viteConfig: vite },
      config
    ) ?? thresholdsChecked(vitest.config)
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
  const other = viteKeysDiffering(expected.viteConfig, actual.viteConfig);
  if (other.length > 0) {
    return `vitest resolved another ${named(other.map((key) => `vite ${key}`))} ${than}`;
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
