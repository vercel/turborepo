import {
  inRepository,
  keepEverything,
  loadSelection,
  report
} from "../selection";
import {
  BASE_SEQUENCER,
  PASSES_WITHOUT_TESTS,
  commandLine,
  defaultSequencer,
  switchedOn
} from "./host";
import { runDiffers, thresholdsChecked } from "./verify";
import type { JestTest } from "./verify";

interface Sequencer {
  sort(tests: JestTest[]): JestTest[] | Promise<JestTest[]>;
  allFailedTests?(tests: JestTest[]): JestTest[] | Promise<JestTest[]>;
  shard?(tests: JestTest[], options: unknown): JestTest[] | Promise<JestTest[]>;
}

type SequencerClass = new (...args: unknown[]) => Sequencer;

function base(): SequencerClass {
  const path = process.env[BASE_SEQUENCER] ?? defaultSequencer();
  if (!path) {
    throw new Error(
      "@turbo/trace: the test sequencer of this jest was not found"
    );
  }
  const loaded = require(path);
  return loaded.default ?? loaded;
}

const Base = base();

/**
 * The test files of a run, without those the selection drops. Jest hands a
 * sequencer every test with the resolved configuration of its project, and
 * runs what the sequencer returns: here the plugin can see whether the run
 * is the one the selection was made for.
 */
async function narrow(
  tests: JestTest[],
  globalConfig: Record<string, unknown> | undefined
): Promise<JestTest[]> {
  const selection = loadSelection("jest");
  if (!selection) {
    return tests;
  }
  let why: string | undefined;
  try {
    why =
      selection.version >= 3
        ? await runDiffers(selection, tests, globalConfig)
        : thresholdsChecked(globalConfig, undefined);
  } catch (error) {
    why = `the run cannot be compared with the one the selection was made for (${error})`;
  }
  if (why !== undefined) {
    keepEverything(why);
    return tests;
  }
  const kept = tests.filter(
    (test) => !selection.dropped.has(inRepository(selection, test.path))
  );
  // One line for each project, as jest lists them.
  for (const project of new Set(tests.map((test) => test.context.config))) {
    const of = (list: JestTest[]) =>
      list.filter((test) => test.context.config === project).length;
    report(selection, "jest", process.cwd(), of(kept), of(tests));
  }
  return kept;
}

/**
 * Ends a run that has no test file by itself as jest ends it: with a
 * failure, unless the configuration or the command lets such a run pass.
 * `withTurboTrace` sets `passWithNoTests` for the run in which the plugin
 * drops every file, and jest reads the value only after the sequencer ran:
 * this is where the run without test files of its own gets its failure
 * back.
 */
function failWithoutTests(
  globalConfig: Record<string, unknown> | undefined
): void {
  const words = commandLine();
  const passes =
    process.env[PASSES_WITHOUT_TESTS] === "1" ||
    Boolean(globalConfig?.onlyChanged) ||
    Boolean(globalConfig?.lastCommit) ||
    // A run that only lists its test files has none to fail for.
    Boolean(globalConfig?.listTests) ||
    (words !== undefined &&
      switchedOn(
        words,
        [
          "passWithNoTests",
          "onlyChanged",
          "lastCommit",
          "changedSince",
          "listTests"
        ],
        "o"
      ));
  if (passes) {
    return;
  }
  const message =
    "No tests found, exiting with code 1\nRun with `--passWithNoTests` to exit with code 0";
  const error = new Error(message);
  error.stack = message;
  throw error;
}

/**
 * Jest's `testSequencer`: the configuration's own sequencer, or jest's, on
 * the test files the selection keeps.
 */
class TurboTraceSequencer extends Base {
  private readonly globalConfig: Record<string, unknown> | undefined;
  private narrowed = false;

  constructor(...args: unknown[]) {
    super(...args);
    // Jest 30 hands the sequencer the global configuration.
    this.globalConfig = (
      args[0] as { globalConfig?: Record<string, unknown> } | undefined
    )?.globalConfig;
  }

  private async kept(tests: JestTest[]): Promise<JestTest[]> {
    if (this.narrowed) {
      return tests;
    }
    this.narrowed = true;
    if (tests.length === 0) {
      failWithoutTests(this.globalConfig);
      return tests;
    }
    return narrow(tests, this.globalConfig);
  }

  async sort(tests: JestTest[]): Promise<JestTest[]> {
    return super.sort(await this.kept(tests));
  }
}

// Jest 28 and later split a run into shards before it sorts: a sequencer
// without `shard` cannot be asked to.
const shard = Base.prototype.shard;
if (typeof shard === "function") {
  Object.defineProperty(TurboTraceSequencer.prototype, "shard", {
    configurable: true,
    writable: true,
    async value(
      this: TurboTraceSequencer,
      tests: JestTest[],
      options: unknown
    ) {
      return shard.call(this, await this["kept"](tests), options);
    }
  });
}

// `--onlyFailures` runs the tests that failed before, after the sort: with
// none of them, jest finds no test.
const allFailedTests = Base.prototype.allFailedTests;
if (typeof allFailedTests === "function") {
  Object.defineProperty(TurboTraceSequencer.prototype, "allFailedTests", {
    configurable: true,
    writable: true,
    async value(this: TurboTraceSequencer, tests: JestTest[]) {
      const failed = await allFailedTests.call(this, tests);
      if (failed.length === 0) {
        failWithoutTests(this["globalConfig"]);
      }
      return failed;
    }
  });
}

export default TurboTraceSequencer;
