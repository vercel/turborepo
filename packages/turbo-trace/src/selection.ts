import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";

/**
 * What a document of `turbo run` says of the run it was made for, for one
 * runner. The plugin of that runner drops nothing unless the real run is
 * that run.
 */
export interface Assumptions {
  /** The directory the runner starts in, relative to the repository root. */
  cwd: string;
  /** The configuration file the runner reads, relative to the repository root. */
  config: string;
  /**
   * The files of the repository that the run preloads (`node --require`,
   * `--import`) and that the selection takes as inputs of every test.
   */
  preloads: string[];
  /**
   * The files of the repository that the selection takes as inputs of every
   * test of the run because its configuration or its command names them:
   * the configuration file, setup files, a test environment, transforms.
   */
  inputs: string[];
  /**
   * The directories of the repository that the selection takes from the
   * configuration as directories: roots, and the targets of aliases.
   */
  directories: string[];
  /**
   * The conditions the selection resolves `exports` and `imports` of
   * packages with. `"all"`: the selection follows the file behind every
   * condition branch of a package of the repository, so that no run takes
   * a file of the repository that it did not follow, whatever conditions
   * the run resolves with.
   */
  conditions: string[] | "all";
  /**
   * Every condition that `exports` or `imports` of a package manifest of
   * the repository names: the only ones with which a run can resolve a
   * package of the repository to another file than the selection.
   */
  conditionNames: string[];
  /**
   * The fields of a manifest by which the selection enters a package of
   * the repository that has no `exports` (`main`, `module`, `browser`,
   * ...): it follows the file behind each of them. `undefined` in a
   * document that does not say: `main` alone.
   */
  mainFields?: string[];
  /**
   * The files of the task's own package (below `cwd`) that differ from the
   * base of the changes, deleted and new ones too, relative to the
   * repository root. `undefined` in a document that does not say.
   */
  changed?: string[];
}

/** The selection of `turbo trace affected --for-runners`, as a plugin uses it. */
export interface Selection {
  /** The version of the document. */
  version: number;
  /** The repository root: the selection's paths are relative to it. */
  root: string;
  /** The test files the trace knows. */
  known: string[];
  /** Those of them that the change cannot affect: the only files dropped. */
  dropped: Set<string>;
  /** The directory prefixes below which every test runs. */
  whole: string[];
  /**
   * Version 3: the run the document was made for. `undefined` when the
   * document has none for the runner, and then nothing may be dropped.
   */
  assumptions?: Assumptions;
}

interface Document {
  version: number;
  root: string;
  runAll: boolean;
  /** Version 1: one list. Later versions: a list for each runner. */
  runWhole: string[] | Record<string, unknown>;
  files: string[];
  unselected: string[];
  assumptions: Record<string, unknown>;
}

let loaded:
  | { path: string; document?: Document; views: Map<string, Selection> }
  | undefined;

const strings = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((item) => typeof item === "string");

const record = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

/**
 * The outermost directory around the working directory that holds `sample`,
 * a path of the selection. A wrong answer is a directory further out, and
 * then no path matches the selection: every test runs.
 */
function findRoot(sample: string): string | undefined {
  const dirs = [process.cwd()];
  while (dirname(dirs[0]) !== dirs[0]) {
    dirs.unshift(dirname(dirs[0]));
  }
  return dirs.find((dir) => existsSync(join(dir, sample)));
}

/** Says, in one line, why nothing is dropped. */
export function keepEverything(why: string): undefined {
  process.stderr.write(`turbo trace: ${why}: running every test\n`);
}

function read(path: string): Document | undefined {
  let doc: Record<string, unknown>;
  try {
    doc = JSON.parse(readFileSync(path, "utf8")) ?? {};
  } catch (error) {
    return keepEverything(`cannot read the selection ${path} (${error})`);
  }
  const { version, files, unselected, runWhole } = doc;
  const shaped =
    strings(files) &&
    strings(unselected) &&
    (version === 1
      ? strings(runWhole)
      : (version === 2 || version === 3) && record(runWhole)) &&
    (version !== 3 || record(doc.assumptions));
  if (!shaped) {
    return keepEverything(
      `the selection ${path} is not a document of version 1, 2 or 3`
    );
  }
  const root = findRoot(files[0] ?? unselected[0] ?? "");
  if (root === undefined) {
    return keepEverything(
      `the files of the selection ${path} are not around here`
    );
  }
  return {
    version: version as number,
    root,
    runAll: doc.runAll !== false,
    runWhole: runWhole as Document["runWhole"],
    files,
    unselected,
    assumptions: record(doc.assumptions) ? doc.assumptions : {}
  };
}

function assumptionsOf(value: unknown): Assumptions | undefined {
  if (
    record(value) &&
    typeof value.cwd === "string" &&
    typeof value.config === "string" &&
    strings(value.preloads) &&
    strings(value.inputs) &&
    strings(value.directories) &&
    (value.conditions === "all" || strings(value.conditions)) &&
    strings(value.conditionNames)
  ) {
    return {
      cwd: value.cwd,
      config: value.config,
      preloads: value.preloads,
      inputs: value.inputs,
      directories: value.directories,
      conditions: value.conditions,
      conditionNames: value.conditionNames,
      mainFields: strings(value.mainFields) ? value.mainFields : undefined,
      changed: strings(value.changed) ? value.changed : undefined
    };
  }
  return undefined;
}

/** The directories that run whole for `runner` (none named: for any runner). */
function wholeFor(doc: Document, runner: string | undefined): string[] {
  // An empty prefix is the root package, or `runAll`: it holds every file.
  if (doc.runAll) {
    return [""];
  }
  if (Array.isArray(doc.runWhole)) {
    return doc.runWhole;
  }
  if (runner === undefined) {
    return Object.values(doc.runWhole).flatMap((list) =>
      strings(list) ? list : [""]
    );
  }
  // A runner without a list runs everything.
  const list = doc.runWhole[runner];
  return strings(list) ? list : [""];
}

/**
 * The selection named by `TURBO_TRACE_SELECTION`, as the plugin of `runner`
 * reads it (without a runner: as a reader of every runner's part). There is
 * none without the variable, and none, with one warning, when the document
 * cannot be used.
 */
export function loadSelection(runner?: string): Selection | undefined {
  const path = process.env.TURBO_TRACE_SELECTION;
  if (!path) {
    return undefined;
  }
  if (loaded?.path !== path) {
    loaded = { path, document: read(path), views: new Map() };
  }
  const doc = loaded.document;
  if (!doc) {
    return undefined;
  }
  const key = runner ?? "";
  let view = loaded.views.get(key);
  if (!view) {
    const whole = wholeFor(doc, runner);
    view = {
      version: doc.version,
      root: doc.root,
      known: [...doc.files, ...doc.unselected],
      dropped: new Set(
        doc.unselected.filter(
          (file) => !whole.some((dir) => file.startsWith(dir))
        )
      ),
      whole,
      assumptions:
        runner === undefined
          ? undefined
          : assumptionsOf(doc.assumptions[runner])
    };
    loaded.views.set(key, view);
  }
  return view;
}

/** `file` relative to the repository root, as the selection writes paths. */
export function inRepository(selection: Selection, file: string): string {
  return relative(selection.root, file).split(sep).join("/");
}

/**
 * Whether a test file below `dir` (a directory relative to the repository
 * root, or an absolute one) would run. It is `false` only when the selection
 * knows test files below `dir` and drops each of them: without a usable
 * selection, and where it knows no test file, the answer is `true`.
 */
export function hasWork(dir: string, selection = loadSelection()): boolean {
  if (!selection) {
    return true;
  }
  const path = resolve(selection.root, dir.replace(/\\/g, "/"));
  const inside = inRepository(selection, path);
  const prefix = inside === "" ? "" : `${inside}/`;
  const below = selection.known.filter((file) => file.startsWith(prefix));
  return (
    below.length === 0 ||
    below.some((file) => !selection.dropped.has(file)) ||
    selection.whole.some((whole) => whole.startsWith(prefix))
  );
}

/**
 * Says what a runner does with the selection: one line on stderr, and one
 * record in the file named by `TURBO_TRACE_REPORT`.
 */
export function report(
  selection: Selection,
  runner: string,
  dir: string,
  ran: number,
  total: number
): void {
  process.stderr.write(`turbo trace: running ${ran} of ${total} test files\n`);
  const path = process.env.TURBO_TRACE_REPORT;
  if (!path) {
    return;
  }
  const root = inRepository(selection, dir) || ".";
  try {
    appendFileSync(path, `${JSON.stringify({ runner, root, ran, total })}\n`);
  } catch {
    // A report that cannot be written does not fail the tests.
  }
}
