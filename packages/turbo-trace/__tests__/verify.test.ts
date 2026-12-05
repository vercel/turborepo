import {
  mkdirSync,
  mkdtempSync,
  realpathSync,
  symlinkSync,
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
import { loadedJestConfig } from "../src/jest/host";
import { HARMLESS_PROJECT_KEYS, runDiffers } from "../src/jest/verify";
import type { JestTest } from "../src/jest/verify";
import { loadSelection } from "../src/selection";
import type { Selection } from "../src/selection";
import {
  canonical,
  differingKeys,
  installed,
  named,
  nodeOptions,
  processDiffers,
  same,
  words
} from "../src/verify";
import { turboTrace } from "../src/vitest";
import { configDiffers, HARMLESS_KEYS } from "../src/vitest/verify";

// What a document of `turbo run` says of the run it was made for, and what
// the plugins do when the run they are in is another one: every test file
// is kept, and one line says which assumption does not hold.

jest.mock("../src/jest/host", () => ({
  ...jest.requireActual<object>("../src/jest/host"),
  defaultSequencer: () => join(__dirname, "..", "src", "jest", "host.ts"),
  loadedJestConfig: jest.fn()
}));

const reader = jest.mocked(loadedJestConfig);

let repo: string;
let stderr: jest.SpiedFunction<typeof process.stderr.write>;
let count = 0;

const document = (over: Record<string, unknown> = {}) => ({
  version: 3,
  runAll: false,
  runWhole: { jest: [], vitest: [] },
  files: ["packages/a/a.test.js"],
  unselected: ["packages/a/b.test.js"],
  total: 2,
  assumptions: {
    jest: {
      cwd: "packages/a",
      config: "packages/a/jest.config.js",
      preloads: []
    },
    vitest: {
      cwd: "packages/a",
      config: "packages/a/vitest.config.ts",
      preloads: []
    }
  },
  ...over
});

function select(runner: string, over: Record<string, unknown> = {}): Selection {
  count += 1;
  const path = join(repo, `selection-${count}.json`);
  writeFileSync(path, JSON.stringify(document(over)));
  process.env.TURBO_TRACE_SELECTION = path;
  const selection = loadSelection(runner);
  if (!selection) {
    throw new Error("no selection");
  }
  return selection;
}

const said = () =>
  stderr.mock.calls
    .map(([line]) => String(line))
    .filter((line) => line.includes("running every test"));

beforeEach(() => {
  repo = realpathSync(mkdtempSync(join(tmpdir(), "turbo-trace-")));
  mkdirSync(join(repo, "packages/a"), { recursive: true });
  for (const file of ["a.test.js", "b.test.js"]) {
    writeFileSync(join(repo, "packages/a", file), "");
  }
  jest.spyOn(process, "cwd").mockReturnValue(join(repo, "packages/a"));
  stderr = jest.spyOn(process.stderr, "write").mockReturnValue(true);
  delete process.env.NODE_OPTIONS;
  delete process.env.NODE_PATH;
});

afterEach(() => {
  delete process.env.TURBO_TRACE_SELECTION;
  delete process.env.NODE_OPTIONS;
  delete process.env.VITEST;
  jest.restoreAllMocks();
  reader.mockReset();
});

describe("the options node runs with", () => {
  const check = (options: string[], preloads: string[] = []) =>
    nodeOptions(options, preloads, "/repo", "/repo/packages/a");

  it.each([
    [[]],
    [["--max-old-space-size=4096"]],
    [["--experimental-vm-modules", "--no-warnings"]],
    [["--stack-trace-limit", "100", "--enable-source-maps"]]
  ])("are those of the run for %j", (options) => {
    expect(check(options)).toBeUndefined();
  });

  it.each([
    [["--require", "./pre.js"], "node preloads ./pre.js"],
    [["--require=./pre.js"], "node preloads ./pre.js"],
    [["-r", "ts-node/register"], "node preloads ts-node/register"],
    [["--import", "tsx"], "node preloads tsx"],
    [["--import=/repo/tools/hook.mjs"], "node preloads /repo/tools/hook.mjs"],
    [["--loader", "ts-node/esm"], "node preloads ts-node/esm"],
    [["--experimental-loader=./l.mjs"], "node preloads ./l.mjs"],
    [["--require"], "node runs with --require and no module"],
    [["--conditions=development"], "node runs with --conditions=development"],
    [["-C", "development"], "node runs with -C"],
    [["--preserve-symlinks"], "node runs with --preserve-symlinks"],
    [["-r./pre.js"], "node runs with -r./pre.js"],
    [["--no-warnings", "extra"], "node runs with extra"]
  ])("are not for %j", (options, why) => {
    expect(check(options)).toContain(why);
  });

  it("are those of the run with the preloads the document lists", () => {
    const listed = ["packages/a/pre.js", "tsx", "tools/hook.mjs"];
    expect(check(["--require", "./pre.js"], listed)).toBeUndefined();
    expect(
      check(["--import=tsx", "-r", "../a/pre.js"], listed)
    ).toBeUndefined();
    expect(check(["--import", "/repo/tools/hook.mjs"], listed)).toBeUndefined();
    expect(check(["--require", "./other.js"], listed)).toContain("./other.js");
  });

  it("are read from NODE_OPTIONS only when its words can be told apart", () => {
    expect(words(undefined)).toEqual([]);
    expect(words("  ")).toEqual([]);
    expect(words("--require ./pre.js  --no-warnings")).toEqual([
      "--require",
      "./pre.js",
      "--no-warnings"
    ]);
    expect(words('--require "./my pre.js"')).toBeUndefined();
    expect(words("--require ./my\\ pre.js")).toBeUndefined();
  });
});

describe("a preloaded module of an installed package", () => {
  const cwd = () => join(repo, "packages/a");
  const file = (path: string) => {
    mkdirSync(join(repo, path, ".."), { recursive: true });
    writeFileSync(join(repo, path), "");
  };

  it("is one whose real path is inside node_modules", () => {
    file("node_modules/observe/register.js");
    file("node_modules/@scope/observe/index.js");
    // As pnpm installs: a link to the package in its store.
    file("node_modules/.pnpm/linked@1.0.0/node_modules/linked/index.js");
    symlinkSync(
      join(repo, "node_modules/.pnpm/linked@1.0.0/node_modules/linked"),
      join(repo, "node_modules/linked")
    );
    for (const value of [
      "observe/register",
      "observe",
      "@scope/observe",
      "linked",
      join(repo, "node_modules/observe/register.js"),
      "../../node_modules/observe/register.js"
    ]) {
      expect(installed(value, cwd())).toBe(true);
    }
    expect(
      nodeOptions(
        ["--import", "observe/register", "-r", "linked"],
        [],
        repo,
        cwd()
      )
    ).toBeUndefined();
  });

  it("is not a package of the workspace, a file of it, or one that is not found", () => {
    file("packages/tools/pre.js");
    mkdirSync(join(repo, "node_modules"), { recursive: true });
    symlinkSync(join(repo, "packages/tools"), join(repo, "node_modules/tools"));
    file("packages/a/pre.js");
    for (const value of [
      "tools/pre.js",
      "tools",
      "./pre.js",
      join(repo, "packages/tools/pre.js"),
      "missing",
      "file:///x.mjs",
      "data:text/javascript,1"
    ]) {
      expect(installed(value, cwd())).toBe(false);
    }
    expect(nodeOptions(["-r", "tools/pre.js"], [], repo, cwd())).toContain(
      "node preloads tools/pre.js"
    );
  });

  it("is not one when another directory of its name on node's way is of the workspace", () => {
    file("node_modules/observe/register.js");
    file("packages/observe/register.js");
    mkdirSync(join(repo, "packages/a/node_modules"), { recursive: true });
    symlinkSync(
      join(repo, "packages/observe"),
      join(repo, "packages/a/node_modules/observe")
    );
    expect(installed("observe/register", cwd())).toBe(false);
    expect(installed("observe/register", repo)).toBe(true);
    // Where node looks last: a directory of installed packages, and one
    // of the workspace.
    process.env.NODE_PATH = join(repo, "node_modules/.pnpm/node_modules");
    expect(installed("observe/register", repo)).toBe(true);
    process.env.NODE_PATH = join(repo, "packages");
    expect(installed("observe/register", repo)).toBe(false);
    delete process.env.NODE_PATH;
  });
});

describe("the process of a run", () => {
  it("is the one the selection was made for", () => {
    expect(processDiffers(select("jest"), "jest")).toEqual({
      assumptions: {
        cwd: "packages/a",
        config: "packages/a/jest.config.js",
        preloads: []
      }
    });
  });

  it("is another one without an entry for the runner", () => {
    const only = { assumptions: { vitest: document().assumptions.vitest } };
    expect(processDiffers(select("jest", only), "jest").why).toBe(
      "the selection says nothing of a run of jest"
    );
  });

  it("is another one in another directory", () => {
    const selection = select("jest");
    mkdirSync(join(repo, "packages/a/sub"));
    jest.spyOn(process, "cwd").mockReturnValue(join(repo, "packages/a/sub"));
    expect(processDiffers(selection, "jest").why).toBe(
      "the selection was made for a run in packages/a, and this one is in packages/a/sub"
    );
    jest.spyOn(process, "cwd").mockReturnValue(repo);
    expect(processDiffers(selection, "jest").why).toContain(
      "and this one is in ."
    );
  });

  it("is another one with a preloaded module, and with options that cannot be read", () => {
    const selection = select("jest");
    process.env.NODE_OPTIONS = "--require ./pre.js";
    expect(processDiffers(selection, "jest").why).toBe(
      "node preloads ./pre.js, which the selection does not account for"
    );
    process.env.NODE_OPTIONS = "--require './pre.js'";
    expect(processDiffers(selection, "jest").why).toBe(
      "NODE_OPTIONS cannot be read"
    );
    process.env.NODE_OPTIONS = "--max-old-space-size=8192";
    expect(processDiffers(selection, "jest").why).toBeUndefined();
  });

  it("is the one with the preload the document lists", () => {
    const listed = {
      assumptions: {
        jest: {
          ...document().assumptions.jest,
          preloads: ["packages/a/pre.js"]
        }
      }
    };
    const selection = select("jest", listed);
    process.env.NODE_OPTIONS = "--require ./pre.js";
    expect(processDiffers(selection, "jest").why).toBeUndefined();
  });
});

describe("the comparison of two configurations", () => {
  it("is by content: key order, functions by source, patterns by text", () => {
    expect(
      same({ a: 1, b: [/x/g, () => 1] }, { b: [/x/g, () => 1], a: 1 })
    ).toBe(true);
    expect(same({ a: undefined }, {})).toBe(true);
    expect(same([/x/], [/x/i])).toBe(false);
    expect(same([() => 1], [() => 2])).toBe(false);
    expect(same(new Map([["a", 1]]), new Map([["a", 2]]))).toBe(false);
    expect(same({ a: [1, 2] }, { a: [2, 1] })).toBe(false);
  });

  it("ends at a value that holds itself, and fails for one that is too deep", () => {
    const loop: Record<string, unknown> = { a: 1 };
    loop.self = loop;
    expect(canonical(loop)).toEqual({ a: 1, self: "[circular]" });
    let deep: unknown = 1;
    for (let level = 0; level < 20; level += 1) {
      deep = [deep];
    }
    expect(() => canonical(deep)).toThrow("nested too deep");
  });

  it("names the keys that differ and are not ignored", () => {
    const ignored = new Set(["cache"]);
    const expected = { cache: true, roots: ["/a"], setupFiles: [] };
    expect(
      differingKeys(expected, { ...expected, cache: false }, ignored)
    ).toEqual([]);
    expect(
      differingKeys(expected, { ...expected, setupFiles: ["/x.js"] }, ignored)
    ).toEqual(["setupFiles"]);
    // A key only one side has, also one this never heard of.
    expect(differingKeys(expected, { ...expected, later: 1 }, ignored)).toEqual(
      ["later"]
    );
    expect(
      differingKeys(expected, { cache: true, setupFiles: ["/x.js"] }, ignored)
    ).toEqual(["roots", "setupFiles"]);
    expect(named(["a"])).toBe("`a`");
    expect(named(["a", "b", "c", "d", "e"])).toBe("`a`, `b`, `c` and 2 more");
  });
});

describe("a run of jest", () => {
  const project = (over: Record<string, unknown> = {}) => ({
    id: "one",
    rootDir: join(repo, "packages/a"),
    roots: [join(repo, "packages/a")],
    setupFiles: [],
    setupFilesAfterEnv: [],
    globalSetup: null,
    testEnvironment: "/jest/node.js",
    transform: [["\\.[jt]sx?$", "/jest/babel-jest.js", {}]],
    moduleNameMapper: [],
    cache: true,
    testMatch: ["**/*.test.js"],
    ...over
  });
  const tests = (config: Record<string, unknown>): JestTest[] =>
    ["a.test.js", "b.test.js"].map((file) => ({
      path: join(repo, "packages/a", file),
      context: { config }
    }));
  const global = { globalSetup: null, globalTeardown: null, rootDir: "/r" };

  /** The configuration reader answers with `configs` for the document's file. */
  function reads(configs: object[], globalConfig: object = global) {
    const readConfigs = jest.fn(
      async (_argv: Record<string, unknown>, _projects: string[]) => ({
        configs,
        globalConfig
      })
    );
    reader.mockReturnValue({
      filename: "/jest/jest-config/build/index.js",
      exports: { readConfigs } as never
    });
    return readConfigs;
  }

  it("is the run of the selection when its projects resolve as the file alone", async () => {
    const readConfigs = reads([project()]);
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toBeUndefined();
    expect(readConfigs).toHaveBeenCalledWith(
      { $0: "jest", _: [], config: join(repo, "packages/a/jest.config.js") },
      [join(repo, "packages/a")]
    );
  });

  it.each([...HARMLESS_PROJECT_KEYS])(
    "is the run of the selection with another `%s`",
    async (key) => {
      reads([project()]);
      await expect(
        runDiffers(
          select("jest"),
          tests(project({ [key]: "other" })),
          undefined
        )
      ).resolves.toBeUndefined();
    }
  );

  it.each([
    ["setupFiles", ["/repo/x.js"]],
    ["setupFilesAfterEnv", ["/repo/x.js"]],
    ["globalSetup", "/repo/global.js"],
    ["globalTeardown", "/repo/global.js"],
    ["roots", ["/elsewhere"]],
    ["testMatch", ["**/*.spec.js"]],
    ["testRegex", [/spec/]],
    ["testPathIgnorePatterns", []],
    ["testEnvironment", "/jest/jsdom.js"],
    ["transform", []],
    ["moduleNameMapper", [["^@/(.*)$", "/src/$1"]]],
    ["moduleDirectories", ["node_modules", "vendor"]],
    ["resolver", "/repo/resolver.js"],
    ["snapshotResolver", "/repo/snapshots.js"],
    ["runner", "/repo/runner.js"],
    ["automock", true],
    ["globals", { FLAG: true }],
    ["anOptionOfALaterJest", 1]
  ])("is another run with another `%s`", async (key, value) => {
    reads([project()]);
    await expect(
      runDiffers(select("jest"), tests(project({ [key]: value })), undefined)
    ).resolves.toBe(
      `jest resolved another \`${key}\` than packages/a/jest.config.js alone gives`
    );
  });

  it("is another run with a project the file alone does not give", async () => {
    reads([project()]);
    // Another configuration file, or `--rootDir`: another id.
    await expect(
      runDiffers(select("jest"), tests(project({ id: "two" })), undefined)
    ).resolves.toBe(
      "jest runs a project in packages/a that packages/a/jest.config.js alone does not give"
    );
    reads([project({ id: undefined, name: "one" })]);
    await expect(
      runDiffers(
        select("jest"),
        tests(project({ id: undefined, name: "two" })),
        undefined
      )
    ).resolves.toContain("jest runs a project in packages/a");
  });

  it("is another run with another global setup, where jest shows it", async () => {
    reads([project()]);
    await expect(
      runDiffers(select("jest"), tests(project()), global)
    ).resolves.toBeUndefined();
    await expect(
      runDiffers(select("jest"), tests(project()), {
        ...global,
        globalSetup: "/repo/global.js"
      })
    ).resolves.toBe(
      "jest resolved another `globalSetup` than packages/a/jest.config.js alone gives"
    );
  });

  it("cannot be told with projects where jest does not show its global configuration", async () => {
    const two = [project(), project({ id: "two" })];
    reads(two);
    await expect(
      runDiffers(select("jest"), tests(two[0]), undefined)
    ).resolves.toContain(
      "does not show a plugin the configuration of a run with projects"
    );
    await expect(
      runDiffers(select("jest"), tests(two[0]), global)
    ).resolves.toBeUndefined();
    reads([project()], { ...global, projects: ["<rootDir>"] });
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toContain("a run with projects");
  });

  it("cannot be told without the configuration reader, or when it fails", async () => {
    reader.mockReturnValue(undefined);
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toBe("the configuration reader of this jest was not found");
    reader.mockReturnValue({
      filename: "/jest/jest-config/build/index.js",
      exports: {
        readConfigs: async () => {
          throw new Error("no such file");
        }
      }
    });
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toBe(
      "the configuration packages/a/jest.config.js cannot be read as the selection assumes (Error: no such file)"
    );
  });

  it("is checked for the process first", async () => {
    const readConfigs = reads([project()]);
    process.env.NODE_OPTIONS = "--require ./pre.js";
    await expect(
      runDiffers(select("jest"), tests(project()), undefined)
    ).resolves.toContain("node preloads ./pre.js");
    expect(readConfigs).not.toHaveBeenCalled();
  });
});

describe("a run of vitest", () => {
  const resolved = (
    test: Record<string, unknown> = {},
    vite: Record<string, unknown> = {}
  ) => ({
    vitestConfig: {
      root: "/repo/packages/a",
      setupFiles: [],
      globalSetup: [],
      environment: "node",
      globals: false,
      alias: [],
      server: { deps: { inline: [] } },
      poolOptions: {},
      reporters: ["default"],
      exclude: ["**/node_modules/**"],
      ...test
    },
    viteConfig: {
      configFile: "/repo/packages/a/vitest.config.ts",
      root: "/repo/packages/a",
      mode: "test",
      resolve: { alias: [], conditions: [] },
      define: {},
      plugins: [{ name: "vitest" }, { name: "turbo-trace" }],
      ...vite
    }
  });
  const config = "packages/a/vitest.config.ts";

  it("is the run of the selection when it resolves as the file alone", () => {
    expect(configDiffers(resolved(), resolved(), config)).toBeUndefined();
  });

  it.each([...HARMLESS_KEYS].filter((key) => key !== "resolvedProjects"))(
    "is the run of the selection with another `%s`",
    (key) => {
      expect(
        configDiffers(resolved(), resolved({ [key]: "other" }), config)
      ).toBeUndefined();
    }
  );

  it("is the run of the selection with harmless values below a compared key", () => {
    const real = resolved({
      server: { deps: { inline: [], cacheDir: "node_modules/.vite/vitest/x" } },
      poolOptions: { forks: { isolate: false, maxForks: 2 }, threads: {} },
      browser: { fileParallelism: false }
    });
    const expected = resolved({
      poolOptions: { forks: {}, threads: {} },
      browser: { fileParallelism: true }
    });
    expect(configDiffers(expected, real, config)).toBeUndefined();
  });

  it("compares each project where vitest resolves them with the root", () => {
    const projects = (setupFiles: string[]) => ({
      resolvedProjects: [
        {
          viteConfig: resolved().viteConfig,
          projectConfig: { ...resolved({ setupFiles }).vitestConfig }
        }
      ]
    });
    expect(
      configDiffers(resolved(projects([])), resolved(projects([])), config)
    ).toBeUndefined();
    expect(
      configDiffers(
        resolved(projects([])),
        resolved(projects(["/x.ts"])),
        config
      )
    ).toBe(`vitest resolved another \`setupFiles\` than ${config} alone gives`);
    expect(
      configDiffers(
        resolved(projects([])),
        resolved({ resolvedProjects: [] }),
        config
      )
    ).toBe(`vitest resolved other projects than ${config} alone gives`);
    expect(configDiffers(resolved(projects([])), resolved(), config)).toBe(
      `vitest resolved other projects than ${config} alone gives`
    );
  });

  it.each([
    ["setupFiles", ["/repo/x.ts"]],
    ["include", ["**/*.spec.ts"]],
    ["globalSetup", ["/repo/global.ts"]],
    ["environment", "jsdom"],
    ["globals", true],
    ["alias", [{ find: "@", replacement: "/src" }]],
    ["server", { deps: { inline: ["x"] } }],
    ["poolOptions", { forks: { execArgv: ["--require", "./pre.js"] } }],
    ["execArgv", ["--require", "./pre.js"]],
    ["root", "/repo/packages/b"],
    ["mode", "benchmark"],
    ["anOptionOfALaterVitest", 1]
  ])("is another run with another `%s`", (key, value) => {
    expect(configDiffers(resolved(), resolved({ [key]: value }), config)).toBe(
      `vitest resolved another \`${key}\` than ${config} alone gives`
    );
  });

  it.each([
    ["configFile", { configFile: "/repo/packages/a/vitest.ci.config.ts" }],
    ["root", { root: "/repo" }],
    ["mode", { mode: "staging" }],
    [
      "resolve.alias",
      { resolve: { alias: [{ find: "@", replacement: "/x" }], conditions: [] } }
    ],
    ["resolve.conditions", { resolve: { alias: [], conditions: ["dev"] } }],
    ["define", { define: { FLAG: "true" } }]
  ])("is another run with another `%s` of vite", (path, vite) => {
    expect(configDiffers(resolved(), resolved({}, vite), config)).toBe(
      `vitest resolved another \`${path}\` than ${config} alone gives`
    );
  });

  it("is another run with other plugins", () => {
    const more = { plugins: [{ name: "vitest" }, { name: "extra" }] };
    expect(configDiffers(resolved(), resolved({}, more), config)).toBe(
      `vitest runs with other plugins than ${config} alone gives`
    );
  });

  it("keeps every file where the plugin cannot compare, and says so once", async () => {
    process.env.VITEST = "true";
    select("vitest");
    const plugin = turboTrace();
    const project = {
      config: {
        dir: "",
        exclude: ["**/node_modules/**"],
        passWithNoTests: false,
        root: join(repo, "packages/a")
      }
    };
    // No vite server to read a configuration from.
    const vitest = { config: {} as Record<string, unknown> };
    await plugin.configureVitest({ project, vitest });
    await plugin.configureVitest({ project, vitest });
    expect(project.config.exclude).toEqual(["**/node_modules/**"]);
    expect(vitest.config).toEqual({});
    expect(said()).toEqual([
      "turbo trace: this vitest does not show a plugin its resolved configuration: running every test\n"
    ]);
  });

  it("leaves the configuration alone before it is resolved", () => {
    process.env.VITEST = "true";
    select("vitest");
    const config = { root: join(repo, "packages/a"), test: {} };
    turboTrace().config(config);
    expect(config.test).toEqual({});
  });
});
