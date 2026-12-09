import { createRequire } from "node:module";
import { join, resolve } from "node:path";
import {
  BASE_SEQUENCER,
  VOUCHED_PRELOADS,
  VOUCHED_TRANSFORMERS,
  defaultSequencer
} from "./jest/host";
import { keepEverything } from "./selection";

/**
 * The filter module, for `--filter` with a document of
 * `turbo trace affected --for-runners`. It cannot look at the run, so it
 * drops nothing for a document that `turbo run` made for one.
 */
export const filter: string = require.resolve("./jest/filter");

/** The sequencer module that drops the test files of the selection. */
export const sequencer: string = require.resolve("./jest/sequencer");

interface Config {
  rootDir?: string;
  testSequencer?: string;
}

/**
 * The sequencer that the plugin's sequencer extends: the configuration's
 * own, or jest's. `undefined` when it cannot be loaded here.
 */
function baseSequencer(config: Config): string | undefined {
  const user = config.testSequencer;
  if (!user || user === sequencer) {
    return defaultSequencer();
  }
  const rootDir = resolve(config.rootDir ?? "");
  try {
    const path = createRequire(join(rootDir, "package.json")).resolve(
      user.replace(/^<rootDir>/, rootDir)
    );
    require(path);
    process.env[BASE_SEQUENCER] = path;
    return path;
  } catch {
    return undefined;
  }
}

/** What the plugin can be told. */
export interface TurboTraceOptions {
  /**
   * Installed packages that the run may preload (`node --require`,
   * `--import`) without the selection knowing them. Naming one says that it
   * reads nothing of the repository that a test depends on.
   */
  preloads?: string[];
  /**
   * Transformers of the repository (`transform` of the configuration) whose
   * options are not looked at: paths of their files, from the root
   * directory of the project (`test/transformer.cjs`,
   * `<rootDir>/test/transformer.cjs`) or absolute. Naming one says that it
   * reads no file that only its options name, such as the files of a
   * directory it is handed: a transformer that hands its options on to the
   * transformer of a framework, which finds modules by them. The file must
   * be one the selection read as a transformer, so that a change of it or
   * of what it imports runs every test.
   */
  transformers?: string[];
}

function apply<T>(config: T, options: TurboTraceOptions): T {
  if (!baseSequencer(config as Config)) {
    keepEverything(
      "the test sequencer of this jest cannot be extended by the plugin"
    );
    return config;
  }
  process.env[VOUCHED_PRELOADS] = JSON.stringify(options.preloads ?? []);
  process.env[VOUCHED_TRANSFORMERS] = JSON.stringify(
    options.transformers ?? []
  );
  // With few selected files jest runs them in its own process, and an
  // open handle then keeps it alive: workers are killed, this process is not.
  return {
    ...config,
    testSequencer: sequencer,
    forceExit: true
  };
}

/**
 * Makes jest run only the test files of the selection named by
 * `TURBO_TRACE_SELECTION`. Without the variable the configuration is returned
 * as it is. An object gives an object, a function a function and a promise a
 * promise.
 */
export function withTurboTrace<T>(
  config: T,
  options: TurboTraceOptions = {}
): T {
  if (!process.env.TURBO_TRACE_SELECTION) {
    return config;
  }
  if (typeof config === "function") {
    return (async (...args: unknown[]) =>
      apply(await config(...args), options)) as T;
  }
  if (config instanceof Promise) {
    return config.then((resolved) => apply(resolved, options)) as T;
  }
  return apply(config, options);
}
