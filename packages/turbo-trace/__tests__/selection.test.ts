import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import {
  filter as filterPath,
  sequencer as sequencerPath,
  withTurboTrace
} from "../src/jest";
import filter from "../src/jest/filter";
import { hasWork } from "../src/index";
import { loadSelection } from "../src/selection";
import { turboTrace } from "../src/vitest";

// The sequencer that jest would use is found in jest's own module cache,
// which a test file does not see.
jest.mock("../src/jest/host", () => ({
  ...jest.requireActual<object>("../src/jest/host"),
  defaultSequencer: () => "/jest/test-sequencer.js"
}));

const base = {
  version: 1,
  runAll: false,
  runWhole: ["packages/whole/"],
  files: ["packages/a/a.test.js"],
  unselected: ["packages/a/b.test.js", "packages/whole/c.test.js"],
  total: 3
};

/** A document of `turbo run` for the jest task of `packages/a`. */
const v3 = (over: Record<string, unknown> = {}) => ({
  ...base,
  version: 3,
  runWhole: { jest: [] },
  assumptions: {
    jest: {
      cwd: "packages/a",
      config: "packages/a/jest.config.js",
      preloads: [],
      inputs: ["packages/a/jest.config.js"],
      directories: ["packages/a"],
      conditions: ["node", "import", "require", "default"],
      conditionNames: []
    }
  },
  ...over
});

let repo: string;
let stderr: jest.SpiedFunction<typeof process.stderr.write>;
let count = 0;

/** Writes a selection (each one in a file of its own) and points the env at it. */
function select(doc: unknown): void {
  count += 1;
  const path = join(repo, `selection-${count}.json`);
  writeFileSync(path, typeof doc === "string" ? doc : JSON.stringify(doc));
  process.env.TURBO_TRACE_SELECTION = path;
}

const paths = (...files: string[]) => files.map((file) => join(repo, file));
const all = () =>
  paths(
    "packages/a/a.test.js",
    "packages/a/b.test.js",
    "packages/whole/c.test.js",
    "packages/a/new.test.js"
  );
const kept = async (tests: string[]) =>
  (await filter(tests)).filtered.filter((entry) => typeof entry === "string");
const warnings = () =>
  stderr.mock.calls
    .map(([line]) => String(line))
    .filter((line) => line.includes("running every test"));

beforeEach(() => {
  repo = realpathSync(mkdtempSync(join(tmpdir(), "turbo-trace-")));
  for (const file of [...base.files, ...base.unselected]) {
    mkdirSync(join(repo, file, ".."), { recursive: true });
    writeFileSync(join(repo, file), "");
  }
  jest.spyOn(process, "cwd").mockReturnValue(join(repo, "packages/a"));
  stderr = jest.spyOn(process.stderr, "write").mockReturnValue(true);
});

afterEach(() => {
  delete process.env.TURBO_TRACE_SELECTION;
  delete process.env.TURBO_TRACE_REPORT;
  jest.restoreAllMocks();
});

describe("the selection", () => {
  it("is absent without the variable, and with an empty one", () => {
    expect(loadSelection()).toBeUndefined();
    process.env.TURBO_TRACE_SELECTION = "";
    expect(loadSelection()).toBeUndefined();
    expect(stderr).not.toHaveBeenCalled();
  });

  it("drops the unselected files only: not a whole directory's, not an unknown one", async () => {
    select(base);
    await expect(kept(all())).resolves.toEqual(
      paths(
        "packages/a/a.test.js",
        "packages/whole/c.test.js",
        "packages/a/new.test.js"
      )
    );
    expect(warnings()).toEqual([]);
  });

  it("keeps a file outside the repository", async () => {
    select(base);
    const outside = [join(repo, "..", "packages/a/b.test.js")];
    await expect(kept(outside)).resolves.toEqual(outside);
  });

  it.each([
    ["not JSON", "{"],
    ["null", "null"],
    ["another version", { ...base, version: 4 }],
    ["a version 2 document with one list", { ...base, version: 2 }],
    [
      "a version 3 document without assumptions",
      v3({ assumptions: undefined })
    ],
    ["no unselected list", { ...base, unselected: undefined }],
    ["a list that holds no strings", { ...base, runWhole: [1] }]
  ])(
    "runs everything, with one warning, for a document that is %s",
    async (_, doc) => {
      select(doc);
      await expect(kept(all())).resolves.toEqual(all());
      await expect(kept(all())).resolves.toEqual(all());
      expect(warnings()).toHaveLength(1);
    }
  );

  it("runs everything, with a warning, for a file that is missing", async () => {
    process.env.TURBO_TRACE_SELECTION = join(repo, "missing.json");
    await expect(kept(all())).resolves.toEqual(all());
    expect(warnings()).toHaveLength(1);
  });

  it.each([true, "false", undefined])(
    "runs everything when runAll is %p",
    async (runAll) => {
      select({ ...base, runAll });
      await expect(kept(all())).resolves.toEqual(all());
      expect(warnings()).toEqual([]);
    }
  );

  it("runs everything below the root package's whole directory", async () => {
    select({ ...base, runWhole: [""] });
    await expect(kept(all())).resolves.toEqual(all());
  });

  it("runs everything, with a warning, when its files are not around the working directory", async () => {
    select(base);
    jest.spyOn(process, "cwd").mockReturnValue(tmpdir());
    await expect(kept(all())).resolves.toEqual(all());
    expect(warnings()).toHaveLength(1);
  });

  it("takes the outermost directory that holds its files as the root", async () => {
    // A copy of the repository inside it: its paths are not the selection's.
    const copy = join(repo, "copy/packages/a");
    mkdirSync(copy, { recursive: true });
    writeFileSync(join(copy, "b.test.js"), "");
    jest.spyOn(process, "cwd").mockReturnValue(copy);
    select(base);
    const tests = [join(copy, "b.test.js"), join(repo, "packages/a/b.test.js")];
    await expect(kept(tests)).resolves.toEqual(tests.slice(0, 1));
  });

  it("appends one record to the report for each call", async () => {
    process.env.TURBO_TRACE_REPORT = join(repo, "report.jsonl");
    select(base);
    await filter(all());
    await filter(all().slice(0, 1));
    const lines = readFileSync(join(repo, "report.jsonl"), "utf8")
      .trim()
      .split("\n");
    expect(lines.map((line) => JSON.parse(line))).toEqual([
      { runner: "jest", root: "packages/a", ran: 3, total: 4 },
      { runner: "jest", root: "packages/a", ran: 1, total: 1 }
    ]);
    expect(stderr).toHaveBeenCalledWith(
      "turbo trace: running 3 of 4 test files\n"
    );
  });
});

describe("a document with a list of whole directories for each runner", () => {
  const doc = {
    ...base,
    version: 2,
    runWhole: { jest: ["packages/whole/"], vitest: [] }
  };

  it("drops for a runner what is below none of its directories", () => {
    select(doc);
    expect([...(loadSelection("jest")?.dropped ?? [])]).toEqual([
      "packages/a/b.test.js"
    ]);
    expect([...(loadSelection("vitest")?.dropped ?? [])]).toEqual(
      base.unselected
    );
    expect(warnings()).toEqual([]);
  });

  it("drops nothing for a runner it has no list for", () => {
    select(doc);
    expect(loadSelection("node-test")?.dropped.size).toBe(0);
    select({ ...doc, runWhole: { jest: "packages/whole/" } });
    expect(loadSelection("jest")?.dropped.size).toBe(0);
  });

  it("has work below a directory that is whole for any runner", () => {
    select({ ...doc, files: [] });
    expect(hasWork("packages/whole")).toBe(true);
    expect(hasWork("packages/a")).toBe(false);
  });

  it("carries the run it was made for, for the runner that has one", () => {
    select(v3());
    expect(loadSelection("jest")).toMatchObject({
      version: 3,
      assumptions: {
        cwd: "packages/a",
        config: "packages/a/jest.config.js",
        preloads: []
      }
    });
    expect(loadSelection("vitest")?.assumptions).toBeUndefined();
    select(v3({ assumptions: { jest: { cwd: "packages/a" } } }));
    expect(loadSelection("jest")?.assumptions).toBeUndefined();
    // Without what the selection read of the configuration, the plugin
    // cannot check that reading: nothing is dropped.
    select(
      v3({
        assumptions: {
          jest: {
            cwd: "packages/a",
            config: "packages/a/jest.config.js",
            preloads: []
          }
        }
      })
    );
    expect(loadSelection("jest")?.assumptions).toBeUndefined();
  });
});

describe("hasWork", () => {
  // `idle` has known tests and none is selected; `idle-two` and `idle-whole`
  // share its name as a prefix, not as a directory.
  const plan = {
    ...base,
    runWhole: ["packages/whole/", "packages/idle-whole/", "packages/deep/x/"],
    files: ["packages/a/a.test.js", "packages/idle-two/e.test.js"],
    unselected: [
      "packages/a/b.test.js",
      "packages/deep/f.test.js",
      "packages/idle/d.test.js",
      "packages/idle/sub/g.test.js",
      "packages/whole/c.test.js"
    ]
  };

  it("is true without a selection, and with one that cannot be used", () => {
    expect(hasWork("packages/idle")).toBe(true);
    select("{");
    expect(hasWork("packages/idle")).toBe(true);
    expect(warnings()).toHaveLength(1);
  });

  it("is false only where every known test file is dropped", () => {
    select(plan);
    expect(hasWork("packages/idle")).toBe(false);
    expect(hasWork("packages/idle/sub")).toBe(false);
    // A selected file below it.
    expect(hasWork("packages/a")).toBe(true);
    expect(hasWork("packages/idle-two")).toBe(true);
    // No known test file: a test the selection does not know would run.
    expect(hasWork("packages/none")).toBe(true);
    expect(hasWork("../elsewhere")).toBe(true);
    // A directory that runs whole: around it, below it and above it.
    expect(hasWork("packages/whole")).toBe(true);
    expect(hasWork("packages/whole/src")).toBe(true);
    expect(hasWork("packages/deep")).toBe(true);
  });

  it.each([
    "packages/idle/",
    "./packages/idle",
    "packages\\idle",
    "packages/a/../idle"
  ])("reads %p as packages/idle", (dir) => {
    select(plan);
    expect(hasWork(dir)).toBe(false);
    expect(hasWork(join(repo, dir.replace(/\\/g, "/")))).toBe(false);
  });

  it.each(["", ".", "./"])("takes %p as the repository root", (dir) => {
    select(plan);
    expect(hasWork(dir)).toBe(true);
    select({ ...plan, runWhole: [], files: [] });
    expect(hasWork(dir)).toBe(false);
    select({ ...plan, runWhole: [""], files: [] });
    expect(hasWork(dir)).toBe(true);
  });

  it("is true everywhere when every test runs", () => {
    select({ ...plan, runAll: true });
    expect(hasWork("packages/idle")).toBe(true);
  });

  it("takes a selection that was loaded before", () => {
    select(plan);
    const selection = loadSelection();
    delete process.env.TURBO_TRACE_SELECTION;
    expect(hasWork("packages/idle", selection)).toBe(false);
  });
});

describe("the jest filter", () => {
  it("answers in the forms of jest 27 to 29 and of jest 30", async () => {
    select(base);
    const [a] = all();
    await expect(filter([a])).resolves.toEqual({ filtered: [a, { test: a }] });
  });

  it("keeps everything for a document that was made for one run, and says why", async () => {
    select(v3());
    await expect(kept(all())).resolves.toEqual(all());
    expect(warnings()).toEqual([
      expect.stringContaining("the filter module cannot check")
    ]);
  });
});

describe("withTurboTrace", () => {
  const config = { testEnvironment: "node" };
  const wrapped = {
    ...config,
    testSequencer: sequencerPath,
    forceExit: true
  };

  it("returns what it is given without a selection", () => {
    const fn = () => config;
    const promise = Promise.resolve(config);
    expect(withTurboTrace(config)).toBe(config);
    expect(withTurboTrace(fn)).toBe(fn);
    expect(withTurboTrace(promise)).toBe(promise);
  });

  it("gives an object for an object, with the sequencer as an absolute path", () => {
    select(base);
    expect(withTurboTrace(config)).toEqual(wrapped);
    expect(Object.getPrototypeOf(withTurboTrace(config))).toBe(
      Object.prototype
    );
    expect(require(filterPath).default ?? require(filterPath)).toBe(filter);
  });

  it("gives a function for a function and a promise for a promise", async () => {
    select(base);
    await expect(withTurboTrace(() => config)()).resolves.toEqual(wrapped);
    await expect(withTurboTrace(async () => config)()).resolves.toEqual(
      wrapped
    );
    await expect(withTurboTrace(Promise.resolve(config))).resolves.toEqual(
      wrapped
    );
  });

  it("keeps a filter of the configuration: it runs before the sequencer", () => {
    select(base);
    const own = { ...config, filter: "<rootDir>/own-filter.js" };
    expect(withTurboTrace(own)).toEqual({ ...wrapped, filter: own.filter });
    // A configuration that spreads a wrapped one.
    expect(withTurboTrace(wrapped)).toEqual(wrapped);
    expect(warnings()).toEqual([]);
  });

  it("extends a sequencer of the configuration, and leaves one it cannot load", () => {
    select(base);
    writeFileSync(
      join(repo, "own-sequencer.js"),
      "module.exports = class { sort(tests) { return tests; } };\n"
    );
    const own = {
      ...config,
      rootDir: repo,
      testSequencer: "<rootDir>/own-sequencer.js"
    };
    expect(withTurboTrace(own)).toEqual({ ...own, ...wrapped });
    expect(process.env.TURBO_TRACE_JEST_SEQUENCER).toBe(
      join(repo, "own-sequencer.js")
    );
    delete process.env.TURBO_TRACE_JEST_SEQUENCER;
    const missing = { ...own, testSequencer: "<rootDir>/missing.js" };
    expect(withTurboTrace(missing)).toBe(missing);
    expect(warnings()).toEqual([
      expect.stringContaining("test sequencer of this jest cannot be extended")
    ]);
  });
});

describe("the vitest plugin", () => {
  it("does nothing outside vitest, and nothing without a selection", () => {
    const config = { root: join(repo, "packages/a"), test: {} };
    select(base);
    turboTrace().config(config);
    delete process.env.TURBO_TRACE_SELECTION;
    process.env.VITEST = "true";
    turboTrace().config(config);
    delete process.env.VITEST;
    expect(config).toEqual({ root: join(repo, "packages/a"), test: {} });
    expect(stderr).not.toHaveBeenCalled();
  });

  it("drops through the resolved configuration when the project has no vitest of its own", async () => {
    process.env.VITEST = "true";
    process.env.TURBO_TRACE_REPORT = join(repo, "report.jsonl");
    select({
      ...base,
      unselected: [...base.unselected, "packages/a/[id]/(x).test.js"]
    });
    const plugin = turboTrace();
    const config: { root: string; test: Record<string, unknown> } = {
      root: join(repo, "packages/a"),
      test: {}
    };
    plugin.config(config);
    // Nothing before the files are collected: a run that finds no test
    // file by itself must fail as it does without the plugin.
    expect(config.test).toEqual({});
    const resolved = {
      dir: "",
      exclude: ["**/node_modules/**"],
      passWithNoTests: true,
      root: join(repo, "packages/a")
    };
    const run: { passWithNoTests?: boolean } = {};
    await plugin.configureVitest({
      project: { config: resolved },
      vitest: { config: run }
    });
    delete process.env.VITEST;
    // The run passes without tests, whichever project the plugin is in.
    expect(run).toEqual({ passWithNoTests: true });
    expect(resolved.exclude).toEqual([
      "**/node_modules/**",
      "b.test.js",
      "\\[id\\]/\\(x\\).test.js"
    ]);
    expect(
      JSON.parse(readFileSync(join(repo, "report.jsonl"), "utf8"))
    ).toEqual({ runner: "vitest", root: "packages/a", ran: 1, total: 3 });
  });

  it("drops nothing in a run that watches the files", async () => {
    process.env.VITEST = "true";
    select(base);
    const stderr = jest.spyOn(process.stderr, "write").mockReturnValue(true);
    const resolved = {
      dir: "",
      exclude: ["**/node_modules/**"],
      root: join(repo, "packages/a")
    };
    const run: { passWithNoTests?: boolean; watch: boolean } = { watch: true };
    await turboTrace().configureVitest({
      project: { config: resolved } as never,
      vitest: { config: run } as never
    });
    delete process.env.VITEST;
    const said = stderr.mock.calls.map(([line]) => String(line));
    stderr.mockRestore();
    expect(run).toEqual({ watch: true });
    expect(resolved.exclude).toEqual(["**/node_modules/**"]);
    expect(said).toEqual([
      "turbo trace: vitest watches the files, and the selection was made for the files as they were before the run: running every test\n"
    ]);
  });

  it("drops from what a project collects, and lets a run pass only when it dropped a file", async () => {
    process.env.VITEST = "true";
    select(base);
    const file = (name: string) => join(repo, "packages/a", name);
    const collect = async (found: string[]) => {
      const run: { passWithNoTests?: boolean } = {};
      const project = {
        config: { dir: "", exclude: [], root: join(repo, "packages/a") },
        globTestFiles: async (_filters?: string[]) => ({
          testFiles: found,
          typecheckTestFiles: [file("b.test.js")]
        })
      };
      await turboTrace().configureVitest({
        project: project as never,
        vitest: { config: run } as never
      });
      return { run, files: await project.globTestFiles(["x"]), project };
    };
    // A dropped file among the collected ones.
    let result = await collect([file("a.test.js"), file("b.test.js")]);
    expect(result.files).toEqual({
      testFiles: [file("a.test.js")],
      typecheckTestFiles: [file("b.test.js")]
    });
    expect(result.run).toEqual({ passWithNoTests: true });
    expect(result.project.config.exclude).toEqual([]);
    // Every collected file dropped: the run passes.
    result = await collect([file("b.test.js")]);
    expect(result.files.testFiles).toEqual([]);
    expect(result.run).toEqual({ passWithNoTests: true });
    // Nothing collected (a filter that matches no file), and nothing
    // dropped: the run is vitest's own.
    for (const found of [[], [file("a.test.js")]]) {
      result = await collect(found);
      expect(result.files.testFiles).toEqual(found);
      expect(result.run).toEqual({});
    }
    delete process.env.VITEST;
  });
});
