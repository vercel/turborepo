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
import { comparing, runDiffers } from "./vitest/verify";
import type { Vitest } from "./vitest/verify";

interface TestConfig {
  dir?: string;
  exclude?: string[];
  passWithNoTests?: boolean;
  root?: string;
}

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
  vitest: Vitest
): Promise<string | undefined> {
  let known = verdicts.get(vitest);
  if (!known) {
    known = runDiffers(selection, vitest)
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

/**
 * A Vite plugin that makes vitest run only the test files of the selection
 * named by `TURBO_TRACE_SELECTION`. It does nothing without the variable, and
 * nothing outside vitest.
 *
 * A document that `turbo run` made for one run (version 3) is applied only
 * where the plugin can see that the run is that one: in `configureVitest`
 * (vitest 3.1 and later), on the resolved configuration.
 */
export function turboTrace() {
  const selection = () =>
    process.env.VITEST ? loadSelection("vitest") : undefined;
  let done = false;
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
      if (active.version >= 3) {
        const version = vitestVersion(root);
        if (
          version &&
          (version[0] < 3 || (version[0] === 3 && version[1] < 1))
        ) {
          keepEverything(
            `vitest ${version.join(".")} does not show a plugin its resolved configuration (3.1 and later do)`
          );
        }
        return;
      }
      test.passWithNoTests = true;
      try {
        // Setting `exclude` replaces vitest's defaults, and they differ
        // between versions: they are taken from the vitest of this project.
        test.exclude ??= [
          ...createRequire(join(root, "package.json"))("vitest/config")
            .configDefaults.exclude
        ];
      } catch {
        // Not found (vite-plus brings its own vitest): `configureVitest`.
        return;
      }
      drop(active, resolve(root, test.dir ?? ""), test.exclude);
      done = true;
    },
    // Vitest 3.1 and later: the resolved configuration, with the defaults.
    async configureVitest(context: {
      project: { config: Required<TestConfig> };
      vitest: Vitest & { config: TestConfig };
    }) {
      const active = selection();
      if (!active) {
        return;
      }
      if (active.version >= 3) {
        if ((await verdict(active, context.vitest)) !== undefined) {
          return;
        }
      } else if (done) {
        context.vitest.config.passWithNoTests = true;
        return;
      }
      // A project's `passWithNoTests` is not read: the run has one, and with
      // every file of every project dropped vitest would fail.
      context.vitest.config.passWithNoTests = true;
      const { dir, exclude, root } = context.project.config;
      drop(active, dir || root, exclude);
    }
  };
}
