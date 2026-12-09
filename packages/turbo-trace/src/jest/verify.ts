import { readFileSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { isAbsolute, join, resolve, sep } from "node:path";
import type { Assumptions, Selection } from "../selection";
import {
  conditionsDiffer,
  differingKeys,
  eachString,
  inRoot,
  named,
  namedPaths,
  processDiffers,
  readingOf,
  type Reading,
  same,
  spellings,
  startHolds,
  unread,
  unreadModule
} from "../verify";
import {
  commandLine,
  loadedJestConfig,
  optionValues,
  switchedOn,
  vouchedPreloads,
  vouchedTransformers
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

/** A `transform` entry of a resolved project: pattern, module, options. */
type Transform = [string, string, Record<string, unknown> | undefined];

const transforms = (config: Record<string, unknown>): Transform[] =>
  Array.isArray(config.transform)
    ? config.transform.filter(
        (entry): entry is Transform =>
          Array.isArray(entry) && typeof entry[1] === "string"
      )
    : [];

const inNodeModules = (path: string): boolean =>
  path.split(sep).includes("node_modules");

/**
 * Options of the transformer that `next/jest` configures which name
 * directories and load nothing from them: the directory of the pages (a
 * file is a page when its path starts with it) and what the `tsconfig.json`
 * says of paths, which the selection reads from that file itself.
 */
const NEXT_TRANSFORMER_NOT_READ = ["jsConfig", "pagesDir", "resolvedBaseUrl"];

/** Whether `path` is `dir` or below it (both relative to the root; `""` is the root). */
const atOrBelow = (path: string, dir: string): boolean =>
  dir === "" || path === dir || path.startsWith(`${dir}/`);

const isDirectory = (path: string): boolean => {
  try {
    return statSync(path).isDirectory();
  } catch {
    return false;
  }
};

/**
 * The places that the string `text` of a transformer's options is the path
 * of, there or not: in each of its spellings ([`spellings`]: `<rootDir>`
 * stands for a directory), itself when it is absolute, else from each
 * directory a relative path of the configuration is taken from (`bases`:
 * the project's root directory and the directory the run is in). None for
 * a string that is no path: empty, of several lines, a URL.
 */
function written(text: string, reading: Reading): string[] {
  if (
    text === "" ||
    text.length > 4096 ||
    /[\0\n]/.test(text) ||
    /^[A-Za-z][A-Za-z0-9+.-]+:/.test(text)
  ) {
    return [];
  }
  const places: string[] = [];
  for (const spelling of spellings(text, reading)) {
    for (const place of isAbsolute(spelling)
      ? [spelling]
      : reading.bases.map((base) => resolve(base, spelling))) {
      if (!places.includes(place)) {
        places.push(place);
      }
    }
  }
  return places;
}

/**
 * The files of the repository that `vouched` names, the transformers of
 * `withTurboTrace(config, { transformers })`: each a path from the root
 * directory of the project `config` (`<rootDir>` stands for it) or an
 * absolute one, as real paths relative to the root of the repository.
 */
function vouchedFiles(
  vouched: readonly string[],
  config: Record<string, unknown>,
  reading: Parameters<typeof unread>[2]
): Set<string> {
  const rootDir = String(config.rootDir ?? process.cwd());
  const files = new Set<string>();
  for (const text of vouched) {
    const written = text.replace(/^<rootDir>/, rootDir);
    // A path that is not there names nothing (not the directory in front
    // of a special character, which `namedPaths` gives for a pattern).
    for (const { path, directory } of namedPaths(
      resolve(rootDir, written),
      reading
    )) {
      if (!directory) {
        files.add(path);
      }
    }
  }
  return files;
}

/**
 * `config` in the form whose strings are looked at for files the selection
 * did not read: without what the options of a transformer say and no
 * module is loaded through. `why` is set when the options of a transformer
 * name a directory with a change below it. `unvouched` are the places in
 * `transform` of the transformers of the repository that the selection
 * read and nobody vouched for, with their files.
 *
 * - The installed transformer of Next.js: its options of
 *   [`NEXT_TRANSFORMER_NOT_READ`].
 * - A transformer that is a file of the repository which the selection
 *   read (`inputs` of the document) and that the configuration vouches for
 *   (`vouched`, [`vouchedFiles`]): none of its options. The user says that
 *   its code reads nothing that only the options name; the code itself and
 *   what it imports are inputs of every test of the run. A file that
 *   `vouched` names and that is not the transformer jest resolved, or not
 *   in `inputs`, vouches for nothing.
 * - Any other transformer that is a file of the repository which the
 *   selection read. Its options are values handed to its
 *   code, and jest loads nothing through them, but the code can read the
 *   files of a directory they name, which no analysis of the code shows.
 *   A directory that only the options name is accepted when
 *
 *   - it is in the package of the task, and
 *   - no file at or below it differs from the base of the changes
 *     (`changed` of the document), and no changed path holds it (a
 *     submodule, which the document lists by its own path): whatever the
 *     transformer reads there is what it read before the change.
 *
 *   With a change below it, every test file is kept. A directory that the
 *   document lists (`directories`: the configuration names it elsewhere, so
 *   the transformer has it from the configuration jest hands it, with or
 *   without the option), a directory outside the package and every file
 *   that the options name are looked at like any other string: they must
 *   be listed.
 */
function walked(
  config: Record<string, unknown>,
  reading: Reading,
  vouched: readonly string[]
): {
  config: Record<string, unknown>;
  why?: string;
  unvouched: Map<number, string>;
} {
  const unvouched = new Map<number, string>();
  if (!Array.isArray(config.transform)) {
    return { config, unvouched };
  }
  const vouchedFor = vouchedFiles(vouched, config, reading);
  let why: string | undefined;
  const transform = config.transform.map((entry: unknown, index: number) => {
    if (!Array.isArray(entry) || typeof entry[2] !== "object" || !entry[2]) {
      return entry;
    }
    const module = String(entry[1]);
    if (
      inNodeModules(module) &&
      /[\\/]next[\\/]dist[\\/]build[\\/]swc[\\/]jest-transformer\.js$/.test(
        module
      )
    ) {
      const options = Object.fromEntries(
        Object.entries(entry[2]).filter(
          ([key]) => !NEXT_TRANSFORMER_NOT_READ.includes(key)
        )
      );
      return [entry[0], entry[1], options];
    }
    const files = namedPaths(module, reading);
    if (
      files.length === 0 ||
      files.some(
        ({ path, directory }) => directory || !reading.inputs.has(path)
      )
    ) {
      return entry;
    }
    if (files.every(({ path }) => vouchedFor.has(path))) {
      return [entry[0], entry[1]];
    }
    unvouched.set(index, files[0].path);
    // A document that does not say what changed accepts no directory.
    const own = reading.changed === undefined ? undefined : reading.package;
    const changed = reading.changed ?? [];
    // A changed path at or below the directory, or one that holds it: git
    // lists a submodule by its own path, whatever changed inside it.
    const below = (path: string): string | undefined =>
      changed.find((file) => atOrBelow(file, path) || atOrBelow(path, file));
    const how = (path: string, file: string): string =>
      atOrBelow(file, path)
        ? `${file} below it changed`
        : `${file || "."}, which holds it, changed`;
    // What is still looked at: the files its options name, and the
    // directories that are not accepted here.
    const named: string[] = [];
    eachString(entry[2], (text) => {
      const places = written(text, reading);
      // A word without a separator (`macros`) that is a directory of the
      // project's root or of the directory the run is in: elsewhere such a
      // word is the name of a mode, but a transformer can join it to
      // either, so here it is the directory.
      const paths = [
        ...namedPaths(text, reading),
        ...places
          .filter((place) => isDirectory(place))
          .flatMap((place) => namedPaths(place, reading))
      ].filter(
        (one, index, all) =>
          all.findIndex(({ path }) => path === one.path) === index
      );
      for (const { path, directory } of paths) {
        if (
          !directory ||
          own === undefined ||
          reading.directories.has(path) ||
          !atOrBelow(path, own)
        ) {
          named.push(join(reading.root, path));
          continue;
        }
        const file = below(path);
        if (file !== undefined) {
          why ??= `the options of the transformer ${files[0].path} name the directory ${path || "."}, and ${how(path, file)}`;
        }
      }
      // A path of the package that is not there any more, written from
      // the root, the project's root or the directory the run is in: what
      // was below it is deleted, and that is a change of what the
      // transformer reads.
      for (const place of paths.length === 0 ? places : []) {
        const gone = inRoot(reading.root, place);
        const file =
          own !== undefined && !gone.startsWith("..") && atOrBelow(gone, own)
            ? below(gone)
            : undefined;
        if (file !== undefined) {
          why ??= `the options of the transformer ${files[0].path} name ${gone}, and ${file} changed`;
        }
      }
      return undefined;
    });
    return [entry[0], entry[1], named];
  });
  return { config: { ...config, transform }, why, unvouched };
}

/**
 * `config` without the strings of `testEnvironmentOptions` that are the
 * directory the run is in: the project's root directory, the working
 * directory, the root of the repository.
 *
 * The options are values handed to the test environment, and jest finds no
 * module through them. Such a directory holds everything and names no file
 * by itself, and it tells the environment nothing that its code does not
 * have without the option (`rootDir` of the configuration it is handed,
 * `process.cwd()`). A program that reports on a run puts it there. Every
 * other string of the options, a file or another directory, is looked at.
 */
function withoutWhereTheRunIs(
  config: Record<string, unknown>,
  reading: Parameters<typeof unread>[2]
): Record<string, unknown> {
  const options = config.testEnvironmentOptions;
  if (typeof options !== "object" || options === null) {
    return config;
  }
  const where = new Set(
    [reading.root, String(config.rootDir ?? ""), process.cwd()]
      .filter((path) => isAbsolute(path))
      .map((path) => inRoot(reading.root, path))
  );
  const kept: string[] = [];
  eachString(options, (text) => {
    const named = namedPaths(text, reading);
    if (
      named.length === 0 ||
      !named.every(({ path, directory }) => directory && where.has(path))
    ) {
      kept.push(text);
    }
    return undefined;
  });
  return { ...config, testEnvironmentOptions: kept };
}

/** Whether `version` (`29.1.0`) is at least `major.minor`. */
const atLeast = (version: unknown, major: number, minor: number): boolean => {
  const [a, b] = String(version).split(".").map(Number);
  return a > major || (a === major && b >= minor);
};

/**
 * Whether the `tsconfig` option of ts-jest (`tsconfig`: a file, the options
 * themselves, or nothing for the `tsconfig.json` of the root directory)
 * sets `isolatedModules`, read with the TypeScript of the project.
 */
function isolatedByTsconfig(tsconfig: unknown, rootDir: string): boolean {
  if (typeof tsconfig === "object" && tsconfig !== null) {
    return (tsconfig as { isolatedModules?: unknown }).isolatedModules === true;
  }
  if (tsconfig !== undefined && typeof tsconfig !== "string") {
    return false;
  }
  const written = (tsconfig ?? "tsconfig.json").replace(/^<rootDir>/, rootDir);
  const file = isAbsolute(written) ? written : join(rootDir, written);
  try {
    const ts = createRequire(join(rootDir, "package.json"))("typescript");
    const parsed = ts.getParsedCommandLineOfConfigFile(
      file,
      {},
      { ...ts.sys, onUnRecoverableConfigFileDiagnostic: () => undefined }
    );
    return parsed?.options?.isolatedModules === true;
  } catch {
    return false;
  }
}

/**
 * Why no test file of the project `config` may be dropped for the way its
 * files are compiled, if none may: ts-jest reports the type errors of every
 * file it compiles, and whether a file has one depends on every file the
 * `tsconfig.json` includes (a declaration nothing imports), which the
 * selection does not follow. It does not when it only transpiles:
 * `diagnostics: false`, `isolatedModules: true` or `transpilation: true`
 * in its options, or `isolatedModules` in the tsconfig (ts-jest 29.1 and
 * later).
 */
export function typesChecked(
  config: Record<string, unknown>
): string | undefined {
  const rootDir = String(config.rootDir ?? process.cwd());
  const legacy = (config.globals as Record<string, unknown> | undefined)?.[
    "ts-jest"
  ];
  for (const [, module, own] of transforms(config)) {
    if (!/[\\/]ts-jest[\\/]/.test(module)) {
      continue;
    }
    const options = {
      ...(typeof legacy === "object" ? legacy : undefined),
      ...own
    } as Record<string, unknown>;
    if (
      options.diagnostics === false ||
      options.isolatedModules === true ||
      options.transpilation === true
    ) {
      continue;
    }
    let version: unknown;
    try {
      const at = module.lastIndexOf(`${sep}ts-jest${sep}`);
      version = JSON.parse(
        readFileSync(
          join(module.slice(0, at), "ts-jest", "package.json"),
          "utf8"
        )
      ).version;
    } catch {
      // Not found: a version that checks types.
    }
    if (
      atLeast(version, 29, 1) &&
      isolatedByTsconfig(options.tsconfig, rootDir)
    ) {
      continue;
    }
    return "ts-jest checks the types of the test files, which depend on files the selection does not follow (it does not with `diagnostics: false` or `isolatedModules: true`)";
  }
  return undefined;
}

/**
 * Why the conditions that the project `config` resolves `exports` with can
 * give another file of the repository than the selection read, for the
 * test files `paths` of the project ([`conditionsDiffer`]). The test
 * environment says the conditions: `customExportConditions` of its
 * options, else `node` for jest's node environment and `browser` for its
 * jsdom environment; those of another environment cannot be told. A test
 * file can name an environment of its own in a comment: the files are
 * read for one only when a manifest of the repository has a condition
 * that matters.
 */
export function exportConditionsDiffer(
  assumptions: Assumptions,
  config: Record<string, unknown>,
  paths: string[]
): string | undefined {
  const environment = String(config.testEnvironment ?? "");
  const custom = (
    config.testEnvironmentOptions as Record<string, unknown> | undefined
  )?.customExportConditions;
  const own = /[\\/]jest-environment-node[\\/]/.test(environment)
    ? ["node", "node-addons"]
    : /[\\/]jest-environment-jsdom[\\/]/.test(environment)
      ? ["browser"]
      : undefined;
  const active =
    own === undefined
      ? undefined
      : new Set(
          Array.isArray(custom)
            ? custom.filter((name) => typeof name === "string")
            : own
        );
  const why = conditionsDiffer(assumptions, active);
  if (why !== undefined) {
    return why;
  }
  // No condition that matters: nothing to read the files for.
  if (conditionsDiffer(assumptions, undefined) === undefined) {
    return undefined;
  }
  const file = paths.find((path) => startHolds(path, ["@jest-environment"]));
  return file === undefined
    ? undefined
    : `a test file names a test environment of its own (\`@jest-environment\`), and ${conditionsDiffer(assumptions, undefined)}`;
}

/**
 * Why the resolved project configuration `config` is not the one the
 * selection read, if it is not: it names a file or a directory of the
 * repository that the document does not list, or directories that modules
 * are looked for in by their bare names: `moduleDirectories` besides
 * `node_modules`, which are looked for above every module and not at one
 * path, and `modulePaths` in the repository.
 */
export function readingDiffers(
  config: Record<string, unknown>,
  reading: Parameters<typeof unread>[2],
  vouched: readonly string[] = []
): string | undefined {
  const directories = config.moduleDirectories;
  const other = Array.isArray(directories)
    ? directories.find((name) => name !== "node_modules")
    : undefined;
  if (other !== undefined) {
    return `jest finds modules in directories named ${other} (\`moduleDirectories\`), which the selection does not follow`;
  }
  for (const entry of Array.isArray(config.modulePaths)
    ? config.modulePaths
    : []) {
    const inside =
      typeof entry === "string" ? namedPaths(entry, reading)[0] : undefined;
    if (inside) {
      return `jest finds modules in ${inside.path || "."} (\`modulePaths\`), which the selection does not follow`;
    }
  }
  const options = walked(config, reading, vouched);
  if (options.why !== undefined) {
    return options.why;
  }
  const missed = unread(
    withoutWhereTheRunIs(options.config, reading),
    NOT_READ_KEYS,
    reading
  );
  if (!missed) {
    return undefined;
  }
  // What the options of a transformer of the repository name: the
  // configuration can vouch for the transformer.
  let hint = "";
  if (missed.key === "transform") {
    const entries = options.config.transform as unknown[];
    for (const [index, transformer] of options.unvouched) {
      const named = unread({ transform: [entries[index]] }, new Set(), reading);
      if (named?.path === missed.path) {
        hint = ` (the \`transformers\` option of the plugin can vouch for the transformer ${transformer})`;
        break;
      }
    }
  }
  return `\`${missed.key}\` names ${missed.path}, which the selection did not read from the configuration${hint}`;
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
  const transformers = vouchedTransformers();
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
  // What is said of the whole run and not of a project: jest 30 hands a
  // sequencer the resolved global configuration. Before, it is that of
  // the configuration file with the words of jest's command line, which
  // are every option of the run only when jest's own binary started it.
  const words = commandLine();
  if (!globalConfig && !words) {
    return "this version of jest does not show a plugin the options of a run that a program starts (jest 30 does)";
  }
  for (const real of new Set(tests.map((test) => test.context.config))) {
    const project = projects.get(identity(real));
    if (!project) {
      return `jest runs a project in ${inRoot(selection.root, String(real.rootDir)) || "."} that ${config} alone does not give`;
    }
    const keys = differingKeys(project, real, HARMLESS_PROJECT_KEYS);
    if (keys.length > 0) {
      return `jest resolved another ${named(keys)} than ${config} alone gives`;
    }
    const why =
      readingDiffers(
        real,
        readingOf(selection, run.assumptions, [
          String(real.rootDir ?? process.cwd()),
          process.cwd()
        ]),
        transformers
      ) ??
      typesChecked(real) ??
      exportConditionsDiffer(
        run.assumptions,
        real,
        tests
          .filter((test) => test.context.config === real)
          .map((test) => test.path)
      );
    if (why !== undefined) {
      return why;
    }
  }
  const reading = readingOf(selection, run.assumptions, [
    String((globalConfig ?? expected.globalConfig).rootDir ?? process.cwd()),
    process.cwd()
  ]);
  // Modules that jest loads into its own process to report a run: one of
  // the repository can fail the run for a result.
  for (const [key, modules] of [
    [
      "reporters",
      globalConfig
        ? globalConfig.reporters
        : [
            ...((expected.globalConfig.reporters as unknown[] | undefined) ??
              []),
            ...optionValues(words ?? [], ["reporters"])
          ]
    ],
    [
      "testResultsProcessor",
      globalConfig
        ? globalConfig.testResultsProcessor
        : [
            expected.globalConfig.testResultsProcessor,
            ...optionValues(words ?? [], ["testResultsProcessor"])
          ]
    ]
  ] as const) {
    const missed = unreadModule(modules, reading);
    if (missed !== undefined) {
      return `\`${key}\` names ${missed}, which the selection did not read from the configuration`;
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
      reading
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
