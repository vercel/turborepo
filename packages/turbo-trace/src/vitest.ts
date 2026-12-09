import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import {
  inRepository,
  keepEverything,
  loadSelection,
  report
} from "./selection";
import type { Selection } from "./selection";
import { conditionsDiffer, startHolds } from "./verify";
import {
  comparing,
  projectReadingDiffers,
  runDiffers,
  thresholdsChecked
} from "./vitest/verify";
import type { Vitest } from "./vitest/verify";

interface TestConfig {
  dir?: string;
  exclude?: string[];
  passWithNoTests?: boolean;
  root?: string;
  watch?: boolean;
}

/**
 * A vitest that watches the files runs again for a changed file, and a
 * test file the selection dropped can be the one that changed.
 */
const WATCHES =
  "vitest watches the files, and the selection was made for the files as they were before the run";

/** The dropped test files below `dir`, as patterns for `test.exclude`. */
function drop(selection: Selection, dir: string, exclude: string[]): void {
  const inside = inRepository(selection, dir);
  const prefix = inside === "" ? "" : `${inside}/`;
  const below = (file: string) => file.startsWith(prefix);
  const dropped = [...selection.dropped].filter(below);
  const total = selection.known.filter(below).length;
  exclude.push(
    ...dropped.map((file) =>
      file.slice(prefix.length).replace(/[\\()[\]{}!*?@+|]/g, "\\$&")
    )
  );
  report(selection, "vitest", dir, total - dropped.length, total);
}

/** The version of the vitest that a project in `root` runs, if it is found. */
function vitestVersion(root: string): number[] | undefined {
  const require = createRequire(join(root, "package.json"));
  const read = (manifest: string): number[] | undefined => {
    const { name, version } = JSON.parse(readFileSync(manifest, "utf8"));
    return name === "vitest"
      ? String(version).split(".").map(Number)
      : undefined;
  };
  try {
    return read(require.resolve("vitest/package.json"));
  } catch {
    // A vitest that does not export its manifest: the one above its entry.
  }
  try {
    let dir = dirname(require.resolve("vitest"));
    while (dirname(dir) !== dir) {
      if (existsSync(join(dir, "package.json"))) {
        return read(join(dir, "package.json"));
      }
      dir = dirname(dir);
    }
  } catch {
    // No vitest of its own (vite-plus brings one).
  }
  return undefined;
}

/**
 * Why each running vitest is not the run its selection was made for (a
 * promise of `undefined`: it is). Asked once for each vitest, by the first
 * of its projects.
 */
const verdicts = new WeakMap<object, Promise<string | undefined>>();

function verdict(
  selection: Selection,
  vitest: Vitest,
  vouched: string[]
): Promise<string | undefined> {
  let known = verdicts.get(vitest);
  if (!known) {
    known = runDiffers(selection, vitest, vouched)
      .catch(
        (error) =>
          `the run cannot be compared with the one the selection was made for (${error})`
      )
      .then((why) => {
        if (why !== undefined) {
          keepEverything(why);
        }
        return why;
      });
    verdicts.set(vitest, known);
  }
  return known;
}

/** Whether `version` of vitest calls `configureVitest` (3.1 and later). */
const configures = (version: number[] | undefined): boolean =>
  !version || version[0] > 3 || (version[0] === 3 && version[1] >= 1);

interface Project {
  config: Required<Omit<TestConfig, "watch">>;
  vite?: { config: Record<string, unknown> };
  globTestFiles?: (
    ...args: unknown[]
  ) => Promise<{ testFiles: string[]; typecheckTestFiles: string[] }>;
}

/** For each running vitest: the files each project collected, and whether one was dropped. */
const collected = new WeakMap<
  object,
  { files: Map<object, number>; dropped: boolean }
>();

/**
 * Makes `project` leave out the dropped test files when it collects its
 * files, after every pattern and filter of the run.
 *
 * A run fails for having no test file exactly when it does without the
 * plugin. Vitest fails a run that collects no file, and one that is split
 * into more shards than it has files, unless `passWithNoTests` is set. So
 * the plugin sets it only when it dropped a file and the files vitest
 * collected by itself are enough for the run to pass: at least one, and at
 * least as many as the shards.
 */
function dropCollected(
  selection: Selection,
  project: Project,
  vitest: { config: TestConfig & { shard?: { count?: number } } }
): boolean {
  const collect = project.globTestFiles;
  if (typeof collect !== "function") {
    return false;
  }
  project.globTestFiles = async function (this: unknown, ...args: unknown[]) {
    const found = await collect.apply(this, args);
    // A test file can name a test environment of its own in a comment, and
    // with it other conditions for the `exports` of packages: looked for
    // only when a manifest of the repository has a condition that matters.
    if (
      selection.assumptions &&
      conditionsDiffer(selection.assumptions, undefined) !== undefined &&
      found.testFiles.some((file) =>
        startHolds(file, ["@vitest-environment", "@jest-environment"])
      )
    ) {
      keepEverything(
        `a test file names a test environment of its own, and ${conditionsDiffer(selection.assumptions, undefined)}`
      );
      return found;
    }
    const testFiles = found.testFiles.filter(
      (file) => !selection.dropped.has(inRepository(selection, file))
    );
    let run = collected.get(vitest);
    if (!run) {
      run = { files: new Map(), dropped: false };
      collected.set(vitest, run);
    }
    run.files.set(project, found.testFiles.length);
    run.dropped ||= testFiles.length < found.testFiles.length;
    const total = [...run.files.values()].reduce(
      (sum, count) => sum + count,
      0
    );
    if (run.dropped && total >= Math.max(1, vitest.config.shard?.count ?? 1)) {
      vitest.config.passWithNoTests = true;
    }
    const { dir, root } = project.config;
    report(
      selection,
      "vitest",
      dir || root,
      testFiles.length,
      found.testFiles.length
    );
    return { ...found, testFiles };
  };
  return true;
}

/** What the plugin can be told. */
export interface TurboTraceOptions {
  /**
   * Installed packages that the run may preload (`node --require`,
   * `--import`) without the selection knowing them. Naming one says that it
   * reads nothing of the repository that a test depends on.
   */
  preloads?: string[];
}

/**
 * A Vite plugin that makes vitest run only the test files of the selection
 * named by `TURBO_TRACE_SELECTION`. It does nothing without the variable, and
 * nothing outside vitest.
 *
 * A document that `turbo run` made for one run (version 3) is applied only
 * where the plugin can see that the run is that one: in `configureVitest`
 * (vitest 3.1 and later), on the resolved configuration.
 */
export function turboTrace(options: TurboTraceOptions = {}) {
  const selection = () =>
    process.env.VITEST ? loadSelection("vitest") : undefined;
  return {
    name: "turbo-trace",
    config(config: { root?: string; test?: TestConfig }) {
      // Not in a configuration that is resolved to compare the run with.
      const active = comparing() ? undefined : selection();
      if (!active) {
        return;
      }
      const test = (config.test ??= {});
      const root = resolve(test.root ?? config.root ?? "");
      const version = vitestVersion(root);
      // Vitest 3.1 and later: in `configureVitest`.
      if (configures(version)) {
        return;
      }
      if (test.watch === true) {
        keepEverything(WATCHES);
        return;
      }
      if (active.version >= 3) {
        keepEverything(
          `vitest ${version?.join(".")} does not show a plugin its resolved configuration (3.1 and later do)`
        );
        return;
      }
      // Before the files are collected, a run that finds no test file by
      // itself cannot be told from one in which every file is dropped.
      test.passWithNoTests = true;
      try {
        // Setting `exclude` replaces vitest's defaults, and they differ
        // between versions: they are taken from the vitest of this project.
        test.exclude ??= [
          ...createRequire(join(root, "package.json"))("vitest/config")
            .configDefaults.exclude
        ];
      } catch {
        return;
      }
      drop(active, resolve(root, test.dir ?? ""), test.exclude);
    },
    // Vitest 3.1 and later: the resolved configuration, with the defaults.
    async configureVitest(context: {
      project: Project;
      vitest: Vitest & { config: TestConfig };
    }) {
      const active = selection();
      if (!active) {
        return;
      }
      if (context.vitest.config.watch === true) {
        keepEverything(WATCHES);
        return;
      }
      const why =
        active.version >= 3
          ? await verdict(active, context.vitest, options.preloads ?? [])
          : thresholdsChecked(context.vitest.config);
      if (why !== undefined) {
        if (active.version < 3) {
          keepEverything(why);
        }
        return;
      }
      if (active.version >= 3) {
        // What this project's configuration names, against what the
        // selection read of the run's.
        let unread: string | undefined;
        try {
          unread = projectReadingDiffers(
            active,
            context.project.config as unknown as Record<string, unknown>,
            context.project.vite?.config
          );
        } catch (error) {
          unread = `the configuration cannot be looked at (${error})`;
        }
        if (unread !== undefined) {
          keepEverything(unread);
          return;
        }
      }
      if (dropCollected(active, context.project, context.vitest)) {
        return;
      }
      // A vitest whose projects do not collect in the known way: the
      // dropped files are excluded, before anything is collected.
      context.vitest.config.passWithNoTests = true;
      const { dir, exclude, root } = context.project.config;
      drop(active, dir || root, exclude);
    }
  };
}
