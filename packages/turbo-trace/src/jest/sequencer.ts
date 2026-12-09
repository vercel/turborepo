import {
  inRepository,
  keepEverything,
  loadSelection,
  report
} from "../selection";
import { join } from "node:path";
import {
  BASE_SEQUENCER,
  commandLine,
  defaultSequencer,
  switchedOn
} from "./host";
import { runDiffers, thresholdsChecked } from "./verify";
import type { JestTest } from "./verify";

/**
 * The test file that stands for a run in which the plugin drops every test
 * file jest collected: one test that passes. Jest fails a run without test
 * files, and what lets such a run pass (`passWithNoTests`) is part of a
 * configuration that is fixed before a plugin sees the run: set there, it
 * would also pass the run that finds no test file by itself.
 */
const PLACEHOLDER = join(__dirname, "placeholder.js");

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

/** Whether `project` runs its tests with jest's own runner. */
const ownRunner = (project: Record<string, unknown>): boolean =>
  project.runner === undefined ||
  /[\\/]jest-runner[\\/]build[\\/]index\.js$/.test(String(project.runner));

/**
 * The test files of `own`, without those the selection drops. Jest hands a
 * sequencer every test with the resolved configuration of its project, and
 * runs what the sequencer returns: here the plugin can see whether the run
 * is the one the selection was made for. `all` are the tests jest
 * collected, and `own` those of them that this run is to run (its shard).
 */
async function narrow(
  all: JestTest[],
  own: JestTest[],
  globalConfig: Record<string, unknown> | undefined
): Promise<JestTest[]> {
  const selection = own.length > 0 ? loadSelection("jest") : undefined;
  if (!selection) {
    return own;
  }
  let why: string | undefined;
  try {
    why = all.every((test) => ownRunner(test.context.config))
      ? selection.version >= 3
        ? await runDiffers(selection, all, globalConfig)
        : thresholdsChecked(globalConfig, undefined)
      : "a project runs its tests with a runner of its own (`runner`), which may not take the file that stands for a run without affected tests";
  } catch (error) {
    why = `the run cannot be compared with the one the selection was made for (${error})`;
  }
  if (why !== undefined) {
    keepEverything(why);
    return own;
  }
  const kept = own.filter(
    (test) => !selection.dropped.has(inRepository(selection, test.path))
  );
  // One line for each project, as jest lists them.
  for (const project of new Set(own.map((test) => test.context.config))) {
    const of = (list: JestTest[]) =>
      list.filter((test) => test.context.config === project).length;
    report(selection, "jest", process.cwd(), of(kept), of(own));
  }
  return kept;
}

/** Whether the run only lists its test files: it has none to run. */
function onlyLists(globalConfig: Record<string, unknown> | undefined): boolean {
  const words = commandLine();
  return (
    Boolean(globalConfig?.listTests) ||
    (words !== undefined && switchedOn(words, ["listTests"]))
  );
}

/** Whether a run of this process was handed to a sequencer before. */
let ranBefore = false;

/**
 * Jest's `testSequencer`: the configuration's own sequencer, or jest's, on
 * the test files the selection keeps.
 *
 * A run fails for having no test file exactly when it does without the
 * plugin. When jest's own collection is empty (no file matches, an empty
 * shard), it is handed back as it is, and jest ends the run as it always
 * does. When the collection is not empty and the plugin drops all of it,
 * jest gets one test file of the plugin that passes ([`PLACEHOLDER`]).
 */
class TurboTraceSequencer extends Base {
  private readonly globalConfig: Record<string, unknown> | undefined;
  /** The tests of this run before the drop, once it happened. */
  private own: JestTest[] | undefined;
  /** Whether a file of `own` was dropped. */
  private dropped = false;

  constructor(...args: unknown[]) {
    super(...args);
    // Jest 30 hands the sequencer the global configuration.
    this.globalConfig = (
      args[0] as { globalConfig?: Record<string, unknown> } | undefined
    )?.globalConfig;
  }

  private placeholder(): JestTest[] {
    return this.own && !onlyLists(this.globalConfig)
      ? [{ ...this.own[0], path: PLACEHOLDER }]
      : [];
  }

  private async kept(all: JestTest[], own: JestTest[]): Promise<JestTest[]> {
    this.own = own;
    // Jest makes a sequencer for every run. A second run of this process
    // is a watching jest that runs again for a changed file, or a program
    // that runs jest again: the files are no longer those the selection
    // was made for, and a dropped test file can be the one that changed.
    const again = ranBefore;
    ranBefore = true;
    if (again) {
      if (own.length > 0 && loadSelection("jest")) {
        keepEverything(
          "jest runs again in the same process (it watches the files, or a program starts it again), and the selection was made for the files as they were before the first run"
        );
      }
      return own;
    }
    const kept = await narrow(all, own, this.globalConfig);
    this.dropped = kept.length < own.length;
    return own.length > 0 && kept.length === 0 ? this.placeholder() : kept;
  }

  async sort(tests: JestTest[]): Promise<JestTest[]> {
    return super.sort(this.own ? tests : await this.kept(tests, tests));
  }
}

// Jest 28 and later split a run into shards before it sorts: a sequencer
// without `shard` cannot be asked to. The shard is that of every test file
// jest collected, as without the plugin, and the drop is made in it: an
// empty shard stays empty, and a file runs in the shard it always ran in.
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
      return this["kept"](tests, await shard.call(this, tests, options));
    }
  });
}

// `--onlyFailures` runs the tests that failed before, after the sort. When
// some of this run's tests failed before and the plugin dropped each of
// them, the run has a test file that passes; when none failed, jest finds
// no test, as without the plugin.
const allFailedTests = Base.prototype.allFailedTests;
if (typeof allFailedTests === "function") {
  Object.defineProperty(TurboTraceSequencer.prototype, "allFailedTests", {
    configurable: true,
    writable: true,
    async value(this: TurboTraceSequencer, tests: JestTest[]) {
      const failed = (await allFailedTests.call(this, tests)).filter(
        (test: JestTest) => test.path !== PLACEHOLDER
      );
      if (failed.length > 0 || !this["dropped"] || !this["own"]) {
        return failed;
      }
      const before = await allFailedTests.call(this, this["own"]);
      return before.length > 0 ? this["placeholder"]() : failed;
    }
  });
}

export default TurboTraceSequencer;
