import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "@jest/globals";

// The real runners on a small repository. By default they are this package's
// own (one major each). `TURBO_TRACE_TEST_RUNNERS` names a directory whose
// `node_modules` holds another major and a link to this package
// (`scripts/test-runners.sh` makes one for every supported major).
const runners =
  process.env.TURBO_TRACE_TEST_RUNNERS ?? resolve(__dirname, "..");
const version = (runner: string): number[] | undefined => {
  const manifest = join(runners, "node_modules", runner, "package.json");
  return existsSync(manifest)
    ? JSON.parse(readFileSync(manifest, "utf8")).version.split(".").map(Number)
    : undefined;
};
const jestVersion = version("jest");
// The coverage provider of vitest, where the runners are installed with one.
const coverageProvider = existsSync(
  join(runners, "node_modules/@vitest/coverage-v8/package.json")
);
const vitestVersion = version("vitest");

const selection = {
  version: 1,
  runAll: false,
  runWhole: ["jest/whole/", "vitest/whole/"],
  files: ["jest/a.test.js", "vitest/a.test.mjs"],
  unselected: [
    "jest/b.test.js",
    "jest/idle/i.test.js",
    "jest/projects/two/b.test.js",
    "jest/spread/t.test.js",
    "jest/whole/c.test.js",
    "vitest/(group)/[id]/d.test.mjs",
    "vitest/b.test.mjs",
    "vitest/projects/two/b.test.mjs",
    "vitest/src/b.test.mjs",
    "vitest/whole/c.test.mjs"
  ],
  total: 12
};

// A document of `turbo run`: made for the run of jest in `jest` with
// `jest/jest.config.js`, and for the run of vitest in `vitest` with
// `vitest/vitest.config.mjs`. No directory runs whole.
const run3 = (
  jest: string | null = "jest/jest.config.js",
  vitest: string | null = "vitest/vitest.config.mjs",
  more: {
    inputs?: string[];
    directories?: string[];
    preloads?: string[];
    mainFields?: string[];
  } = {}
) => ({
  ...selection,
  version: 3,
  runWhole: { jest: [], vitest: [] },
  assumptions: {
    ...(jest && {
      jest: {
        cwd: "jest",
        config: jest,
        preloads: more.preloads ?? [],
        inputs: [jest, ...(more.inputs ?? [])],
        // The roots of jest: its root directory.
        directories: ["jest", ...(more.directories ?? [])],
        conditions: ["node", "import", "require", "default"],
        conditionNames: []
      }
    }),
    ...(vitest && {
      vitest: {
        cwd: "vitest",
        config: vitest,
        preloads: more.preloads ?? [],
        inputs: [vitest, ...(more.inputs ?? [])],
        directories: more.directories ?? [],
        conditions: ["node", "import", "require", "default"],
        conditionNames: [],
        mainFields: more.mainFields ?? [
          "browser",
          "module",
          "jsnext:main",
          "jsnext",
          "main"
        ]
      }
    })
  }
});

const jestTest =
  "test('runs', () => require('node:fs').appendFileSync(process.env.RAN, __filename + '\\n'));\n";
const vitestTest =
  "import { appendFileSync } from 'node:fs';\nimport { fileURLToPath } from 'node:url';\nimport { test } from 'vitest';\ntest('runs', () => appendFileSync(process.env.RAN, fileURLToPath(import.meta.url) + '\\n'));\n";
const jestConfig =
  "testEnvironment: 'node', testMatch: ['<rootDir>/**/*.test.js'], testPathIgnorePatterns: ['/projects/']";
const files: Record<string, string> = {
  "selection.json": JSON.stringify(selection),
  "run.json": JSON.stringify(run3()),
  "run-projects.json": JSON.stringify(
    run3("jest/projects.config.js", "vitest/projects.config.mjs", {
      directories: ["jest/projects/one", "jest/projects/two"]
    })
  ),
  "run-sequencer.json": JSON.stringify(
    run3("jest/sequencer.config.js", null, {
      inputs: ["jest/own-sequencer.js"]
    })
  ),
  "run-other.json": JSON.stringify(run3(null, null)),
  "jest/setup.js": "global.SETUP = true;\n",
  "jest/support/setup.js": "global.SETUP = true;\n",
  "jest/support/flagmod.js": "module.exports = 1;\n",
  "jest/support/serializer.js":
    "module.exports = { test: () => false, print: () => '' };\n",
  "vitest/support/setup.mjs": "globalThis.SETUP = true;\n",
  "vitest/custom-pool.mjs": "export default () => ({ name: 'custom' });\n",
  // The manifests say where a preloaded package comes from.
  "jest/package.json": JSON.stringify({
    name: "jest-fixture",
    devDependencies: { observe: "^1.0.0", copied: "file:../vendor/copied" }
  }),
  "vitest/package.json": JSON.stringify({
    name: "vitest-fixture",
    devDependencies: { observe: "^1.0.0", copied: "file:../vendor/copied" }
  }),
  "jest/node_modules/copied/index.js": "process.env.COPIED = '1';\n",
  "vitest/node_modules/copied/index.js": "process.env.COPIED = '1';\n",
  "jest/global.js": "module.exports = async () => {};\n",
  "jest/pre.js": "process.env.PRELOADED = '1';\n",
  "jest/node_modules/observe/register.js": "process.env.OBSERVED = '1';\n",
  "vitest/node_modules/observe/register.js": "process.env.OBSERVED = '1';\n",
  // What a package manager leaves of the two: their manifests, and a
  // lockfile that says where each came from.
  ...Object.fromEntries(
    ["jest", "vitest"].flatMap((dir) => [
      ...["observe", "copied"].map((name) => [
        `${dir}/node_modules/${name}/package.json`,
        JSON.stringify({ name, version: "1.0.0" })
      ]),
      [
        `${dir}/package-lock.json`,
        JSON.stringify({
          lockfileVersion: 3,
          packages: {
            "node_modules/observe": {
              version: "1.0.0",
              resolved:
                "https://registry.npmjs.org/observe/-/observe-1.0.0.tgz",
              integrity: "sha512-0"
            },
            "node_modules/copied": {
              version: "1.0.0",
              resolved: "file:../vendor/copied"
            }
          }
        })
      ]
    ])
  ),
  "jest/sequencer.config.js": `const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ ${jestConfig}, testSequencer: '<rootDir>/own-sequencer.js' });\n`,
  "jest/own-sequencer.js":
    "module.exports = class { sort(tests) { require('node:fs').appendFileSync(process.env.RAN + '.sorted', tests.length + '\\n'); return [...tests].reverse(); } cacheResults() {} allFailedTests(tests) { return tests; } };\n",
  "vitest/pre.cjs": "process.env.PRELOADED = '1';\n",
  "jest/jest.config.js": `const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ ${jestConfig} });\n`,
  // A package's configuration that spreads the root's.
  "jest/spread/jest.config.js":
    "module.exports = { ...require('../jest.config.js'), rootDir: __dirname };\n",
  // A package in which nothing is selected.
  "jest/idle/jest.config.js":
    "module.exports = { ...require('../jest.config.js'), rootDir: __dirname };\n",
  "jest/esm.config.mjs": `import { withTurboTrace } from '@turbo/trace/jest';\nexport default withTurboTrace(async () => ({ ${jestConfig} }));\n`,
  "jest/own.config.js": `const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ ${jestConfig}, filter: '<rootDir>/own-filter.js' });\n`,
  "jest/own-filter.js":
    "module.exports = async (tests) => ({ filtered: tests.filter((test) => !test.includes('unknown')).flatMap((test) => [test, { test }]) });\n",
  "jest/projects.config.js":
    "const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ projects: ['one', 'two'].map((name) => ({ displayName: name, testEnvironment: 'node', rootDir: __dirname + '/projects/' + name })) });\n",
  "jest/handle.config.js":
    "const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ testEnvironment: 'node', testMatch: ['<rootDir>/open.handle.js'] });\n",
  "jest/open.handle.js":
    "test('leaves a timer', () => { setInterval(() => {}, 1000); });\n",
  "vitest/vitest.config.mjs":
    "import { turboTrace } from '@turbo/trace/vitest';\nconst test = {};\nif (process.env.EXCLUDE) test.exclude = [process.env.EXCLUDE];\nif (process.env.DIR) test.dir = process.env.DIR;\nexport default { plugins: [turboTrace()], test };\n",
  "vitest/required.config.cjs":
    "const { turboTrace } = require('@turbo/trace/vitest');\nmodule.exports = { plugins: [turboTrace()] };\n",
  "vitest/projects.config.mjs":
    "import { turboTrace } from '@turbo/trace/vitest';\nexport default { test: { projects: ['one', 'two'].map((name) => ({ plugins: [turboTrace()], test: { name, root: 'projects/' + name } })) } };\n",
  ...Object.fromEntries(
    [
      "a",
      "b",
      "idle/i",
      "whole/c",
      "unknown",
      "spread/s",
      "spread/t",
      "projects/one/a",
      "projects/two/b"
    ].map((name) => [`jest/${name}.test.js`, jestTest])
  ),
  ...Object.fromEntries(
    [
      "a",
      "b",
      "whole/c",
      "unknown",
      "(group)/[id]/d",
      "(group)/i/d",
      "src/b",
      "node_modules/dep/e",
      "projects/one/a",
      "projects/two/b"
    ].map((name) => [`vitest/${name}.test.mjs`, vitestTest])
  )
};

let repo: string;

beforeEach(() => {
  repo = mkdtempSync(join(runners, ".trace-fixture-"));
  for (const [file, content] of Object.entries(files)) {
    mkdirSync(dirname(join(repo, file)), { recursive: true });
    writeFileSync(join(repo, file), content);
  }
  // The fixture's packages have manifests of their own, so the plugin is
  // not found as the package the fixture is in: it is installed, as a link.
  mkdirSync(join(repo, "node_modules/@turbo"), { recursive: true });
  symlinkSync(join(__dirname, ".."), join(repo, "node_modules/@turbo/trace"));
});

afterEach(() => rmSync(repo, { recursive: true, force: true }));

/** Runs a runner in its directory of the repository: the test files that ran, and more. */
function run(
  runner: "jest" | "vitest",
  args: string[],
  env: Record<string, string> = { TURBO_TRACE_SELECTION: "selection.json" }
) {
  const set = Object.fromEntries(
    Object.entries(env).map(([key, value]) => [
      key,
      key.startsWith("TURBO_") ? join(repo, value) : value
    ])
  );
  const cwd = join(repo, runner);
  rmSync(join(repo, "ran"), { force: true });
  const result = spawnSync(join(runners, "node_modules/.bin", runner), args, {
    cwd,
    encoding: "utf8",
    env: {
      PATH: process.env.PATH,
      HOME: process.env.HOME,
      CI: "1",
      RAN: join(repo, "ran"),
      ...set
    },
    timeout: 60_000
  });
  const read = (file: string) =>
    existsSync(join(repo, file))
      ? readFileSync(join(repo, file), "utf8").trim().split("\n")
      : [];
  return {
    output: result.stdout + result.stderr,
    ran: read("ran")
      .map((file) => file.slice(cwd.length + 1))
      .sort(),
    report: read("report").map((line) => JSON.parse(line)),
    status: result.status
  };
}

/** The directories among `dirs` that `turbo-trace-has-work` prints. */
function planned(dirs: string[], stdin = false, env = {}): string[] {
  const linked = join(runners, "node_modules/@turbo/trace/dist/bin.js");
  const bin = existsSync(linked)
    ? linked
    : resolve(__dirname, "../dist/bin.js");
  const result = spawnSync(process.execPath, [bin, ...(stdin ? [] : dirs)], {
    cwd: repo,
    encoding: "utf8",
    env: { TURBO_TRACE_SELECTION: join(repo, "selection.json"), ...env },
    input: stdin ? dirs.join("\n") : ""
  });
  expect(result.status).toBe(0);
  return result.stdout.split("\n").filter(Boolean);
}

describe("turbo-trace-has-work", () => {
  const dirs = [
    "jest",
    "jest/idle",
    "jest/projects/two",
    "vitest/src",
    "vitest/whole",
    "docs"
  ];
  // A selected file, a directory that runs whole, and one without known tests.
  const busy = ["jest", "vitest/whole", "docs"];

  it("prints the directories in which a test file would run", () => {
    expect(planned(dirs)).toEqual(busy);
    expect(planned(dirs, true)).toEqual(busy);
  });

  it("prints every directory without a selection, and with one it cannot read", () => {
    expect(planned(dirs, false, { TURBO_TRACE_SELECTION: "" })).toEqual(dirs);
    const unreadable = { TURBO_TRACE_SELECTION: join(repo, "jest/a.test.js") };
    expect(planned(dirs, true, unreadable)).toEqual(dirs);
  });
});

(jestVersion ? describe : describe.skip)(
  `jest ${jestVersion?.join(".")}`,
  () => {
    const selected = [
      "a.test.js",
      "spread/s.test.js",
      "unknown.test.js",
      "whole/c.test.js"
    ];
    const every = [
      "a.test.js",
      "b.test.js",
      "idle/i.test.js",
      "spread/s.test.js",
      "spread/t.test.js",
      "unknown.test.js",
      "whole/c.test.js"
    ];

    it("runs the selected, the whole-directory and the unknown test files", () => {
      const { output, ran, report, status } = run("jest", [], {
        TURBO_TRACE_SELECTION: "selection.json",
        TURBO_TRACE_REPORT: "report"
      });
      expect({ ran, status }).toEqual({ ran: selected, status: 0 });
      expect(report).toEqual([
        { runner: "jest", root: "jest", ran: 4, total: 7 }
      ]);
      expect(output).toContain("turbo trace: running 4 of 7 test files");
    });

    it("runs everything without a selection, and says nothing", () => {
      const { output, ran, status } = run("jest", [], {});
      expect({ ran, status }).toEqual({ ran: every, status: 0 });
      expect(output).not.toContain("turbo trace");
      expect(output).not.toContain("Force exiting");
    });

    it("runs everything, with a warning, on a selection it cannot read", () => {
      const { output, ran, status } = run("jest", [], {
        TURBO_TRACE_SELECTION: "jest/a.test.js"
      });
      expect({ ran, status }).toEqual({ ran: every, status: 0 });
      expect(output).toContain(": running every test");
    });

    it("passes when the files that were asked for are all dropped", () => {
      expect(run("jest", ["b.test.js"])).toMatchObject({ ran: [], status: 0 });
      expect(run("jest", ["--listTests"]).output).not.toContain("b.test.js");
    });

    it("runs nothing in a package that is planned as having no work", () => {
      expect(planned(["jest/idle"])).toEqual([]);
      expect(run("jest", ["-c", "idle/jest.config.js"])).toMatchObject({
        ran: [],
        status: 0
      });
    });

    it("filters a configuration that spreads the wrapped one", () => {
      expect(run("jest", ["-c", "spread/jest.config.js"])).toMatchObject({
        ran: ["spread/s.test.js"],
        status: 0
      });
    });

    it("wraps an ES module configuration that is an async function", () => {
      expect(run("jest", ["-c", "esm.config.mjs"])).toMatchObject({
        ran: selected,
        status: 0
      });
    });

    it("drops after a filter of the configuration", () => {
      const { output, ran, status } = run("jest", ["-c", "own.config.js"]);
      expect({ ran, status }).toEqual({
        ran: selected.filter((file) => !file.includes("unknown")),
        status: 0
      });
      expect(output).not.toContain("running every test");
    });

    it("filters every project of a wrapped configuration", () => {
      const { ran, report, status } = run(
        "jest",
        ["-c", "projects.config.js"],
        {
          TURBO_TRACE_SELECTION: "selection.json",
          TURBO_TRACE_REPORT: "report"
        }
      );
      expect({ ran, status }).toEqual({
        ran: ["projects/one/a.test.js"],
        status: 0
      });
      expect(report.map((line) => [line.ran, line.total]).sort()).toEqual([
        [0, 1],
        [1, 1]
      ]);
    });

    it("is the filter module itself with --filter", () => {
      const filter = join(
        runners,
        "node_modules/@turbo/trace/dist/jest/filter.js"
      );
      const args = [
        "--rootDir",
        ".",
        "--testMatch",
        "**/b.test.js",
        "--passWithNoTests",
        "--filter",
        existsSync(filter)
          ? filter
          : resolve(__dirname, "../dist/jest/filter.js")
      ];
      expect(run("jest", ["-c", "{}", ...args.slice(0, 5)], {})).toMatchObject({
        ran: ["b.test.js", "projects/two/b.test.js"]
      });
      expect(run("jest", ["-c", "{}", ...args])).toMatchObject({
        ran: [],
        status: 0
      });
    });

    // A watching jest runs again in the same process for a changed file,
    // with a new sequencer: a file the selection dropped can be the one
    // that changed. A program that runs jest twice stands for it.
    it("keeps every file in a second run of the same process", () => {
      const cwd = join(repo, "jest");
      const program = join(repo, "run-twice.js");
      writeFileSync(
        program,
        `const { runCLI } = require(${JSON.stringify(
          join(runners, "node_modules/jest")
        )});
const fs = require("node:fs");
(async () => {
  const argv = { $0: "jest", _: [], ci: true };
  const first = await runCLI(argv, [process.cwd()]);
  fs.renameSync(process.env.RAN, process.env.RAN + ".first");
  const second = await runCLI(argv, [process.cwd()]);
  process.exit(first.results.success && second.results.success ? 0 : 1);
})();
`
      );
      for (const file of ["ran", "ran.first"]) {
        rmSync(join(repo, file), { force: true });
      }
      const result = spawnSync(process.execPath, [program], {
        cwd,
        encoding: "utf8",
        env: {
          PATH: process.env.PATH,
          HOME: process.env.HOME,
          CI: "1",
          RAN: join(repo, "ran"),
          TURBO_TRACE_SELECTION: join(repo, "selection.json")
        },
        timeout: 120_000
      });
      const ran = (file: string) =>
        readFileSync(join(repo, file), "utf8")
          .trim()
          .split("\n")
          .map((path) => path.slice(cwd.length + 1))
          .sort();
      expect(result.status).toBe(0);
      expect(ran("ran.first")).toEqual(selected);
      expect(ran("ran")).toEqual(every);
      expect(result.stdout + result.stderr).toMatch(
        /turbo trace: jest runs again in the same process .*: running every test/
      );
    });

    describe("with a document that turbo run made for one run", () => {
      const env = { TURBO_TRACE_SELECTION: "run.json" };
      const narrowed = ["a.test.js", "spread/s.test.js", "unknown.test.js"];
      const kept = (why: string) => ({
        ran: every,
        status: 0,
        output: expect.stringMatching(
          new RegExp(`turbo trace: .*${why}.*: running every test`)
        )
      });

      it("drops the unselected files in that run", () => {
        const result = run("jest", [], env);
        expect(result).toMatchObject({ ran: narrowed, status: 0 });
        expect(result.output).toContain(
          "turbo trace: running 3 of 7 test files"
        );
        expect(result.output).not.toContain("running every test");
      });

      it("drops them with arguments that change nothing a test loads", () => {
        const args = [
          "--ci",
          "--coverage",
          "--maxWorkers=2",
          "--silent",
          "--bail",
          "--forceExit",
          "--detectOpenHandles",
          "--testTimeout=10000",
          "--no-cache",
          "--logHeapUsage",
          "--reporters=default"
        ];
        expect(run("jest", args, env)).toMatchObject({
          ran: narrowed,
          status: 0
        });
        expect(run("jest", ["b.test.js", "a.test.js"], env)).toMatchObject({
          ran: ["a.test.js"],
          status: 0
        });
      });

      it("drops them when the command names the configuration of the document", () => {
        for (const args of [
          ["--config", "jest.config.js"],
          ["-c", "./jest.config.js"],
          ["--rootDir", "."]
        ]) {
          expect(run("jest", args, env)).toMatchObject({
            ran: narrowed,
            status: 0
          });
        }
      });

      it("drops them in a shard", () => {
        // `--shard` came with jest 28.
        if ((jestVersion?.[0] ?? 0) < 28) {
          return;
        }
        expect(run("jest", ["--shard=1/1"], env)).toMatchObject({
          ran: narrowed,
          status: 0
        });
      });

      it("keeps every file with another configuration, however it is named", () => {
        expect(run("jest", ["-c", "spread/jest.config.js"], env)).toMatchObject(
          {
            ...kept("alone does not give"),
            ran: ["spread/s.test.js", "spread/t.test.js"]
          }
        );
        expect(run("jest", ["-c=handle.config.js"], env).output).toMatch(
          /turbo trace: .*alone does not give.*: running every test/
        );
        expect(run("jest", ["-ic", "sequencer.config.js"], env)).toMatchObject(
          kept("alone does not give")
        );
      });

      it("keeps every file with a setup file, a global setup or roots of the command", () => {
        expect(
          run("jest", ["--setupFilesAfterEnv", "./setup.js"], env)
        ).toMatchObject(kept("another `setupFilesAfterEnv`"));
        expect(run("jest", ["--setupFiles=./setup.js"], env)).toMatchObject(
          kept("another `setupFiles`")
        );
        expect(
          run("jest", ["--globalSetup", "./global.js"], env)
        ).toMatchObject(kept("another `globalSetup`"));
        expect(run("jest", ["--roots", ".", "../vitest"], env)).toMatchObject(
          kept("another `roots`")
        );
        // Other patterns can make jest take a file that the selection
        // lists as the test of another runner.
        expect(
          run(
            "jest",
            [
              "--testPathIgnorePatterns=/projects/",
              "--testPathIgnorePatterns=/x/"
            ],
            env
          )
        ).toMatchObject(kept("another `testPathIgnorePatterns`"));
      });

      /**
       * Jest with the configuration `body` (the keys of the object, or with
       * `options` the whole call of the plugin), for a document that lists
       * `more` besides the configuration file and the root directory.
       */
      const configured = (
        name: string,
        body: string,
        more: Parameters<typeof run3>[2] = {},
        args: string[] = [],
        environment: Record<string, string> = {}
      ) => {
        writeFileSync(
          join(repo, `jest/${name}.config.js`),
          `const { withTurboTrace } = require('@turbo/trace/jest');\nconst path = require('node:path');\nconst fs = require('node:fs');\nmodule.exports = withTurboTrace(${
            body.startsWith("{") ? body : `{ ${jestConfig}, ${body} }`
          });\n`
        );
        writeFileSync(
          join(repo, `run-${name}.json`),
          JSON.stringify(run3(`jest/${name}.config.js`, null, more))
        );
        return run("jest", ["--config", `${name}.config.js`, ...args], {
          TURBO_TRACE_SELECTION: `run-${name}.json`,
          ...environment
        });
      };

      it("keeps every file with a module that is preloaded into node", () => {
        expect(
          run("jest", [], { ...env, NODE_OPTIONS: "--require ./pre.js" })
        ).toMatchObject(kept("node preloads ./pre.js"));
        expect(
          run("jest", [], { ...env, NODE_OPTIONS: "--max-old-space-size=2048" })
        ).toMatchObject({ ran: narrowed, status: 0 });
        // A module of an installed package can read any file of the
        // repository: nobody vouches for this one.
        expect(
          run("jest", [], {
            ...env,
            NODE_OPTIONS: "--require observe/register"
          })
        ).toMatchObject(kept("node preloads observe/register"));
        // A loader, and conditions, change how every module is found.
        expect(
          run("jest", [], { ...env, NODE_OPTIONS: "--conditions=development" })
        ).toMatchObject(kept("node runs with --conditions=development"));
      });

      it("drops with a preloaded file that the document lists", () => {
        writeFileSync(
          join(repo, "run-preload.json"),
          JSON.stringify(
            run3("jest/jest.config.js", null, {
              preloads: ["jest/pre.js"],
              inputs: ["jest/pre.js"]
            })
          )
        );
        expect(
          run("jest", [], {
            TURBO_TRACE_SELECTION: "run-preload.json",
            NODE_OPTIONS: "--require ./pre.js"
          })
        ).toMatchObject({ ran: narrowed, status: 0 });
      });

      it("drops with a preloaded package that the configuration vouches for", () => {
        const options = `{ ${jestConfig} }, { preloads: ['observe', 'copied'] }`;
        const preload = (module: string) =>
          configured("vouch", options, {}, [], {
            NODE_OPTIONS: `--require ${module}`
          });
        expect(preload("observe/register")).toMatchObject({
          ran: narrowed,
          status: 0
        });
        // A directory of the repository that the package manager copied.
        expect(preload("copied")).toMatchObject(
          kept(
            "node preloads copied, which is not a package installed from a registry"
          )
        );
      });

      it("keeps every file when the configuration names a file the selection did not read", () => {
        const setup =
          "setupFiles: [path.join(__dirname, ...['support'], 'setup.js')]";
        expect(configured("computed", setup)).toMatchObject(
          kept(
            "`setupFiles` names jest/support/setup.js, which the selection did not read"
          )
        );
        expect(
          configured("computed", setup, { inputs: ["jest/support/setup.js"] })
        ).toMatchObject({ ran: narrowed, status: 0 });
        // The files of a directory, listed when the configuration is read.
        expect(
          configured(
            "listed",
            "setupFilesAfterEnv: fs.readdirSync(path.join(__dirname, 'support')).filter((name) => name === 'setup.js').map((name) => '<rootDir>/support/' + name)"
          )
        ).toMatchObject(
          kept("`setupFilesAfterEnv` names jest/support/setup.js")
        );
        // A file named by the environment.
        expect(
          configured(
            "named",
            "setupFiles: process.env.SETUP_FILE ? [process.env.SETUP_FILE] : []",
            {},
            [],
            { SETUP_FILE: "<rootDir>/support/setup.js" }
          )
        ).toMatchObject(kept("`setupFiles` names jest/support/setup.js"));
        const serializer =
          "snapshotSerializers: ['<rootDir>/support/serializer.js']";
        expect(configured("serializer", serializer)).toMatchObject(
          kept("`snapshotSerializers` names jest/support/serializer.js")
        );
        expect(
          configured("serializer", serializer, {
            inputs: ["jest/support/serializer.js"]
          })
        ).toMatchObject({ ran: narrowed, status: 0 });
      });

      it("keeps every file when the configuration names a directory of modules the selection did not read", () => {
        expect(
          configured("paths", "modulePaths: ['<rootDir>/support']")
        ).toMatchObject(
          kept("jest finds modules in jest/support \\(`modulePaths`\\)")
        );
        // A file of the directory in the document does not stand for it.
        expect(
          configured("paths", "modulePaths: ['<rootDir>/support']", {
            inputs: ["jest/support/flagmod.js"]
          })
        ).toMatchObject(
          kept("jest finds modules in jest/support \\(`modulePaths`\\)")
        );
        expect(
          configured(
            "directories",
            "moduleDirectories: ['node_modules', 'support']"
          )
        ).toMatchObject(kept("directories named support"));
        const mapper =
          "moduleNameMapper: { '^@/(.*)$': '<rootDir>/support/$1' }";
        expect(configured("mapper", mapper)).toMatchObject(
          kept("`moduleNameMapper` names jest/support")
        );
        expect(
          configured("mapper", mapper, { directories: ["jest/support"] })
        ).toMatchObject({ ran: narrowed, status: 0 });
      });

      it("keeps every file when coverage is measured against a threshold", () => {
        const threshold = "coverageThreshold: { global: { statements: 1 } }";
        expect(
          configured("threshold", threshold, {}, ["--coverage"])
        ).toMatchObject(kept("coverage is measured against a threshold"));
        expect(
          configured("threshold", `${threshold}, collectCoverage: true`)
        ).toMatchObject(kept("coverage is measured against a threshold"));
        // A threshold that nothing is measured against, and coverage that
        // nothing is checked for.
        expect(configured("threshold", threshold)).toMatchObject({
          ran: narrowed,
          status: 0
        });
        expect(run("jest", ["--coverage"], env)).toMatchObject({
          ran: narrowed,
          status: 0
        });
      });

      // A run fails for having no test file exactly when it does without
      // the plugin: each row with the selection, and as jest does alone.
      it("ends a run without test files as jest does", () => {
        const same = (args: string[], status: number) => {
          expect(run("jest", args, {}).status).toBe(status);
          expect(run("jest", args, env).status).toBe(status);
        };
        // Jest's own collection is empty.
        same(["no-such-directory"], 1);
        same(["no-such-directory", "--passWithNoTests"], 0);
        same(["no-such-directory", "--listTests"], 0);
        // A sequencer on the command line replaces the plugin's.
        same(
          [
            "no-such-directory",
            "--testSequencer",
            "<rootDir>/own-sequencer.js"
          ],
          1
        );
        expect(
          configured("passes", "passWithNoTests: true", {}, [
            "no-such-directory"
          ]).status
        ).toBe(0);
        if ((jestVersion?.[0] ?? 0) >= 28) {
          // A shard that holds no test file, and one that holds them all.
          same(["--shard=9/9"], 1);
          same(["--shard=9/9", "--passWithNoTests"], 0);
          expect(run("jest", ["--shard=1/1"], env)).toMatchObject({
            ran: narrowed,
            status: 0
          });
          expect(run("jest", ["b.test", "--shard=1/1"], env)).toMatchObject({
            ran: [],
            status: 0
          });
        }
        // Every file that was asked for is dropped: the plugin's file runs
        // in their place, and passes.
        const dropped = run("jest", ["b.test"], env);
        expect(dropped).toMatchObject({ ran: [], status: 0 });
        expect(dropped.output).toContain(
          "no test file of this run is affected by the change"
        );
        expect(dropped.output).not.toContain("No tests found");
        // Listed, such a run has no file.
        const listed = run("jest", ["b.test", "--listTests"], env);
        expect(listed.status).toBe(0);
        expect(listed.output).not.toContain("placeholder");
        // No test failed before: jest finds none to run again.
        const before = run("jest", ["--onlyFailures"], {}).status;
        expect(run("jest", ["--onlyFailures"], env).status).toBe(before);
        expect(run("jest", ["b.test", "--onlyFailures"], env).status).toBe(
          before
        );
      });

      // The file that stands for a run without affected tests runs with the
      // project's setup files. One that wants an assertion in every test, or
      // a number of them, must not fail it: the run passes without the
      // plugin.
      it.each([
        ["an assertion", "expect.hasAssertions()"],
        ["a number of assertions", "expect.assertions(2)"]
      ])(
        "passes a run it emptied when a setup file wants %s in every test",
        (_, wanted) => {
          writeFileSync(
            join(repo, "jest/assertions.js"),
            `beforeEach(() => { ${wanted}; });\n`
          );
          const result = configured(
            "assertions",
            "setupFilesAfterEnv: ['<rootDir>/assertions.js']",
            { inputs: ["jest/assertions.js"] },
            ["b.test"]
          );
          expect(result.output).toContain(
            "no test file of this run is affected by the change"
          );
          expect(result).toMatchObject({ ran: [], status: 0 });
        }
      );

      /** Jest, started by a program of its own with `args`. */
      const started = (args: string[], set: Record<string, string>) => {
        const cwd = join(repo, "jest");
        rmSync(join(repo, "ran"), { force: true });
        // A file, not `node -e`: jest's workers inherit the options of node.
        const program = join(repo, "start-jest.js");
        writeFileSync(
          program,
          `require(${JSON.stringify(
            join(runners, "node_modules/jest")
          )}).run(${JSON.stringify(args)});\n`
        );
        const result = spawnSync(process.execPath, [program], {
          cwd,
          encoding: "utf8",
          env: {
            PATH: process.env.PATH,
            HOME: process.env.HOME,
            CI: "1",
            RAN: join(repo, "ran"),
            ...Object.fromEntries(
              Object.entries(set).map(([key, value]) => [
                key,
                join(repo, value)
              ])
            )
          },
          timeout: 60_000
        });
        const ran = existsSync(join(repo, "ran"))
          ? readFileSync(join(repo, "ran"), "utf8").trim().split("\n")
          : [];
        return {
          output: result.stdout + result.stderr,
          ran: ran.map((file) => file.slice(cwd.length + 1)).sort(),
          status: result.status
        };
      };

      // A program that starts jest itself (`require("jest").run([...])`)
      // hands it options that are not on the command line of the process.
      // Jest 30 shows the plugin what they come to; before, the plugin
      // drops nothing in such a run.
      it("keeps every file when a program starts jest with coverage and a threshold", () => {
        const args = [
          "--coverage",
          "--coverageThreshold",
          JSON.stringify({ global: { statements: 1 } })
        ];
        expect(started(args, env)).toMatchObject({ ran: every, status: 0 });
        const plain = started([], env);
        if ((jestVersion?.[0] ?? 0) >= 30) {
          expect(plain).toMatchObject({ ran: narrowed, status: 0 });
        } else {
          expect(plain).toMatchObject({ ran: every, status: 0 });
          expect(plain.output).toContain(
            "does not show a plugin the options of a run that a program starts"
          );
        }
      });

      it("ends a run without test files that a program starts as jest does", () => {
        for (const [args, status] of [
          [["no-such-directory", "--passWithNoTests"], 0],
          [["no-such-directory"], 1]
        ] as const) {
          expect(started([...args], {}).status).toBe(status);
          expect(started([...args], env).status).toBe(status);
        }
      });

      it("keeps every file when the document says nothing of a run of jest", () => {
        expect(
          run("jest", [], { TURBO_TRACE_SELECTION: "run-other.json" })
        ).toMatchObject(kept("says nothing of a run of jest"));
      });

      it("extends a sequencer of the configuration", () => {
        const result = run("jest", ["-c", "sequencer.config.js"], {
          TURBO_TRACE_SELECTION: "run-sequencer.json"
        });
        expect(result).toMatchObject({ ran: narrowed, status: 0 });
        // The configuration's sequencer sorted the files that were kept.
        expect(readFileSync(join(repo, "ran.sorted"), "utf8")).toBe("3\n");
      });

      it("drops in every project where jest shows its global configuration", () => {
        const result = run("jest", ["-c", "projects.config.js"], {
          TURBO_TRACE_SELECTION: "run-projects.json"
        });
        if ((jestVersion?.[0] ?? 0) >= 30) {
          expect(result).toMatchObject({
            ran: ["projects/one/a.test.js"],
            status: 0
          });
        } else {
          expect(result).toMatchObject({
            ran: ["projects/one/a.test.js", "projects/two/b.test.js"],
            status: 0
          });
          expect(result.output).toContain("a run with projects");
        }
      });

      it("keeps every file as the filter module, which cannot see the run", () => {
        const filter = join(
          runners,
          "node_modules/@turbo/trace/dist/jest/filter.js"
        );
        const path = existsSync(filter)
          ? filter
          : resolve(__dirname, "../dist/jest/filter.js");
        const result = run("jest", ["-c", "{}", "--filter", path], env);
        expect(result.ran).toContain("b.test.js");
        expect(result.output).toContain("the filter module cannot check");
      });
    });

    it("exits with a test that leaves a handle open, which jest runs in its own process", () => {
      const { output, status } = run("jest", ["-c", "handle.config.js"]);
      expect(status).toBe(0);
      expect(output).toContain("Force exiting Jest");
    });
  }
);

(vitestVersion ? describe : describe.skip)(
  `vitest ${vitestVersion?.join(".")}`,
  () => {
    const [major, minor] = vitestVersion ?? [0, 0];
    const selected = [
      "(group)/i/d.test.mjs",
      "a.test.mjs",
      "unknown.test.mjs",
      "whole/c.test.mjs"
    ];
    const every = [
      "(group)/[id]/d.test.mjs",
      "(group)/i/d.test.mjs",
      "a.test.mjs",
      "b.test.mjs",
      "projects/one/a.test.mjs",
      "projects/two/b.test.mjs",
      "src/b.test.mjs",
      "unknown.test.mjs",
      "whole/c.test.mjs"
    ];
    const withProjects = [...selected, "projects/one/a.test.mjs"].sort();

    it("runs the selected, the whole-directory and the unknown test files", () => {
      const { output, ran, report, status } = run("vitest", ["run"], {
        TURBO_TRACE_SELECTION: "selection.json",
        TURBO_TRACE_REPORT: "report"
      });
      expect({ ran, status }).toEqual({ ran: withProjects, status: 0 });
      // Vitest 3.1 and later count the files the run collected; before, the
      // files of the selection below the root.
      const counts =
        major > 3 || (major === 3 && minor >= 1)
          ? { ran: 5, total: 9 }
          : { ran: 2, total: 6 };
      expect(report).toEqual([{ runner: "vitest", root: "vitest", ...counts }]);
      expect(output).toContain(
        `turbo trace: running ${counts.ran} of ${counts.total} test files`
      );
    });

    it("runs everything without a selection, and says nothing", () => {
      const { output, ran, status } = run("vitest", ["run"], {});
      expect({ ran, status }).toEqual({ ran: every, status: 0 });
      expect(output).not.toContain("turbo trace");
    });

    it("runs everything, with a warning, on a selection it cannot read", () => {
      const { output, ran, status } = run("vitest", ["run"], {
        TURBO_TRACE_SELECTION: "vitest/a.test.mjs"
      });
      expect({ ran, status }).toEqual({ ran: every, status: 0 });
      expect(output).toContain(": running every test");
    });

    it("passes when the files that were asked for are all dropped", () => {
      expect(run("vitest", ["run", "b.test"])).toMatchObject({
        ran: [],
        status: 0
      });
    });

    it("adds to the excludes of the configuration", () => {
      const env = {
        TURBO_TRACE_SELECTION: "selection.json",
        EXCLUDE: "**/unknown.test.mjs"
      };
      expect(run("vitest", ["run"], env)).toMatchObject({
        ran: [
          ...withProjects.filter((file) => !file.includes("unknown")),
          "node_modules/dep/e.test.mjs"
        ].sort(),
        status: 0
      });
    });

    it("drops below the directory the tests are looked for in", () => {
      const env = { TURBO_TRACE_SELECTION: "selection.json", DIR: "src" };
      expect(run("vitest", ["run"], env)).toMatchObject({ ran: [], status: 0 });
      expect(planned(["vitest/src"])).toEqual([]);
      expect(run("vitest", ["run"], { DIR: "src" })).toMatchObject({
        ran: ["src/b.test.mjs"],
        status: 0
      });
    });

    it("works in a configuration that is loaded with require", () => {
      expect(
        run("vitest", ["run", "--config", "required.config.cjs"])
      ).toMatchObject({ ran: withProjects, status: 0 });
    });

    describe("with a document that turbo run made for one run", () => {
      const env = { TURBO_TRACE_SELECTION: "run.json" };
      // `configureVitest`, where a plugin sees the resolved configuration,
      // came with vitest 3.1.
      const sees = major > 3 || (major === 3 && minor >= 1);
      const narrowed = sees
        ? [
            "(group)/i/d.test.mjs",
            "a.test.mjs",
            "projects/one/a.test.mjs",
            "unknown.test.mjs"
          ]
        : every;
      const kept = (why: string) => ({
        ran: every,
        status: 0,
        output: expect.stringMatching(
          new RegExp(
            `turbo trace: .*${sees ? why : "does not show a plugin its resolved configuration"}.*: running every test`
          )
        )
      });

      it("drops the unselected files in that run, where vitest shows the plugin the run", () => {
        const result = run("vitest", ["run"], env);
        expect(result).toMatchObject({ ran: narrowed, status: 0 });
        if (sees) {
          expect(result.output).toContain(
            "turbo trace: running 4 of 9 test files"
          );
          expect(result.output).not.toContain("running every test");
        } else {
          expect(result).toMatchObject(kept(""));
        }
      });

      it("drops them with arguments that change nothing a test loads", () => {
        const args = [
          "run",
          "--reporter=dot",
          "--silent",
          "--bail=1",
          "--testTimeout=10000",
          // Pools by name came with vitest 1.
          ...(major >= 1 ? ["--pool=forks"] : [])
        ];
        expect(run("vitest", args, env)).toMatchObject({
          ran: narrowed,
          status: 0
        });
        expect(
          run("vitest", ["run", "--config", "vitest.config.mjs"], env)
        ).toMatchObject({ ran: narrowed, status: 0 });
        expect(run("vitest", ["run", "--dir", "src"], env)).toMatchObject({
          ran: sees ? [] : ["src/b.test.mjs"],
          status: 0
        });
      });

      it("keeps every file with another configuration", () => {
        expect(
          run("vitest", ["run", "--config", "required.config.cjs"], env)
        ).toMatchObject(kept("another `configFile`"));
      });

      it("keeps every file with options that change what a test runs with", () => {
        expect(run("vitest", ["run", "--globals"], env)).toMatchObject(
          kept("another `globals`")
        );
        expect(run("vitest", ["run", "--mode", "staging"], env)).toMatchObject(
          kept("another `mode`")
        );
      });

      /**
       * Vitest with a configuration whose `test` is `test` (and `rest` for
       * other keys, `options` for the plugin), for a document that lists
       * `more` besides the configuration file.
       */
      const configured = (
        name: string,
        test: string,
        more: Parameters<typeof run3>[2] = {},
        args: string[] = [],
        environment: Record<string, string> = {},
        rest = "",
        options = ""
      ) => {
        writeFileSync(
          join(repo, `vitest/${name}.config.mjs`),
          `import { readdirSync } from 'node:fs';\nimport { fileURLToPath } from 'node:url';\nimport { turboTrace } from '@turbo/trace/vitest';\nexport default { plugins: [turboTrace(${options})], ${rest} test: { ${test} } };\n`
        );
        writeFileSync(
          join(repo, `run-${name}.json`),
          JSON.stringify(run3(null, `vitest/${name}.config.mjs`, more))
        );
        return run(
          "vitest",
          ["run", "--config", `${name}.config.mjs`, ...args],
          { TURBO_TRACE_SELECTION: `run-${name}.json`, ...environment }
        );
      };

      it("keeps every file when vite enters packages through a field the selection does not follow", () => {
        // The fields vite goes by without a word of the configuration are
        // followed: the run is narrowed.
        expect(configured("fields", "")).toMatchObject({
          ran: narrowed,
          status: 0
        });
        const fields = "resolve: { mainFields: ['source', 'main'] },";
        expect(configured("source", "", {}, [], {}, fields)).toMatchObject(
          kept(
            "vite enters packages through the field `source` of their manifests"
          )
        );
        // A document of a selection that went by `main` alone.
        expect(
          configured(
            "main",
            "",
            { mainFields: ["main"] },
            [],
            {},
            "resolve: { mainFields: ['module', 'main'] },"
          )
        ).toMatchObject(
          kept("vite enters packages through the field `module`")
        );
      });

      it("keeps every file with a module that is preloaded into node", () => {
        expect(
          run("vitest", ["run"], {
            ...env,
            NODE_OPTIONS: "--require ./pre.cjs"
          })
        ).toMatchObject(kept("node preloads ./pre.cjs"));
        // A module of an installed package can read any file of the
        // repository: nobody vouches for this one.
        expect(
          run("vitest", ["run"], {
            ...env,
            NODE_OPTIONS: "--require observe/register"
          })
        ).toMatchObject(kept("node preloads observe/register"));
        expect(
          run("vitest", ["run"], {
            ...env,
            NODE_OPTIONS: "--conditions=development"
          })
        ).toMatchObject(kept("node runs with --conditions=development"));
      });

      it("drops with a preloaded package that the plugin vouches for", () => {
        if (!sees) {
          return;
        }
        const preload = (module: string) =>
          configured(
            "vouch",
            "",
            {},
            [],
            { NODE_OPTIONS: `--require ${module}` },
            "",
            "{ preloads: ['observe', 'copied'] }"
          );
        expect(preload("observe/register")).toMatchObject({
          ran: narrowed,
          status: 0
        });
        expect(preload("copied")).toMatchObject(
          kept(
            "node preloads copied, which is not a package installed from a registry"
          )
        );
      });

      it("keeps every file when the configuration names a file the selection did not read", () => {
        if (!sees) {
          return;
        }
        const setup =
          "setupFiles: readdirSync('support').map((name) => './support/' + name)";
        expect(configured("listed", setup)).toMatchObject(
          kept(
            "names vitest/support/setup.mjs, which the selection did not read"
          )
        );
        // With the file in the document, also on vitest 3.2, which lists
        // a setup file twice in the run and once when it only resolves.
        const result = configured("listed", setup, {
          inputs: ["vitest/support/setup.mjs"]
        });
        expect(result.output).not.toMatch(/running every test/);
        expect(result).toMatchObject({ ran: narrowed, status: 0 });
        expect(
          configured(
            "named",
            "setupFiles: process.env.SETUP_FILE ? [process.env.SETUP_FILE] : []",
            {},
            [],
            { SETUP_FILE: "./support/setup.mjs" }
          )
        ).toMatchObject(kept("names vitest/support/setup.mjs"));
        const alias =
          "resolve: { alias: { '@': fileURLToPath(new URL('./support', import.meta.url)) } },";
        expect(configured("alias", "", {}, [], {}, alias)).toMatchObject(
          kept("`resolve.alias` names vitest/support")
        );
        expect(
          configured(
            "alias",
            "",
            { directories: ["vitest/support"] },
            [],
            {},
            alias
          )
        ).toMatchObject({ ran: narrowed, status: 0 });
        // A pool that is a file of the repository.
        expect(
          configured("pool", "", {}, ["--pool", "./custom-pool.mjs"]).output
        ).toMatch(/turbo trace: `\w+` names vitest\/custom-pool\.mjs/);
      });

      it("says which option of another command is not the run's", () => {
        if (!sees) {
          return;
        }
        const { output } = run("vitest", ["list", "--filesOnly"], env);
        expect(output).toMatch(
          /turbo trace: vitest resolved another .*`filesOnly`.*: running every test/
        );
      });

      // A run fails for having no test file exactly when it does without
      // the plugin: each row with the selection, and as vitest does alone.
      it("ends a run without test files as vitest does", () => {
        if (!sees) {
          return;
        }
        const same = (args: string[]) => {
          const alone = run("vitest", ["run", ...args], {}).status;
          expect(run("vitest", ["run", ...args], env).status).toBe(alone);
          return alone;
        };
        expect(same(["no-such-directory"])).toBe(1);
        expect(same(["no-such-directory", "--passWithNoTests"])).toBe(0);
        // More shards than test files: vitest fails the run.
        expect(same(["--shard=30/30"])).toBe(1);
        expect(same(["--shard=30/30", "--passWithNoTests"])).toBe(0);
        // No more shards than files, some of them dropped: each shard
        // passes.
        expect(same(["--shard=1/5"])).toBe(0);
        expect(same(["--shard=5/5"])).toBe(0);
        // Every file that was asked for is dropped.
        expect(run("vitest", ["run", "b.test"], env)).toMatchObject({
          ran: [],
          status: 0
        });
      });

      it("keeps every file when coverage is measured against a threshold", () => {
        if (!(sees && coverageProvider)) {
          return;
        }
        const args = ["--coverage.enabled", "--coverage.provider=v8"];
        for (const thresholds of [
          "{ lines: 1 }",
          "{ perFile: true, lines: 1 }",
          "{ 100: true }"
        ]) {
          expect(
            configured(
              "threshold",
              `coverage: { thresholds: ${thresholds} }`,
              {},
              args
            )
          ).toMatchObject({
            ran: every,
            output: expect.stringMatching(
              /turbo trace: coverage is measured against a threshold.*: running every test/
            )
          });
        }
        // A threshold that nothing is measured against, and coverage that
        // nothing is checked for.
        expect(
          configured("threshold", "coverage: { thresholds: { lines: 1 } }")
        ).toMatchObject({ ran: narrowed, status: 0 });
        expect(configured("measured", "", {}, args)).toMatchObject({
          ran: narrowed,
          status: 0
        });
      });

      it("keeps every file when the document says nothing of a run of vitest", () => {
        expect(
          run("vitest", ["run"], { TURBO_TRACE_SELECTION: "run-other.json" })
        ).toMatchObject(kept("says nothing of a run of vitest"));
      });

      it("drops in each project that has the plugin", () => {
        // `test.projects` came with vitest 3.2.
        if (major < 3 || (major === 3 && minor < 2)) {
          return;
        }
        const args = ["run", "--config", "projects.config.mjs"];
        expect(
          run("vitest", args, { TURBO_TRACE_SELECTION: "run-projects.json" })
        ).toMatchObject({ ran: ["projects/one/a.test.mjs"], status: 0 });
      });
    });

    it("filters each project that has the plugin", () => {
      // `test.projects` came with vitest 3.2.
      if (major < 3 || (major === 3 && minor < 2)) {
        return;
      }
      const args = ["run", "--config", "projects.config.mjs"];
      expect(run("vitest", args)).toMatchObject({
        ran: ["projects/one/a.test.mjs"],
        status: 0
      });
      // The plugin is in the projects only, and nothing is left to run.
      expect(run("vitest", [...args, "b.test"])).toMatchObject({
        ran: [],
        status: 0
      });
    });
  }
);

// Runs in which dropping test files would give another result than the run
// as it is: the plugin leaves each of them as it is.

(jestVersion ? describe : describe.skip)(
  "jest, a result that differs from the run as it is",
  () => {
    // The plugin leaves a run that finds no test file by itself to jest.
    it("fails as jest does when the command's pattern matches no test file", () => {
      const { status } = run("jest", ["no-such-directory"], {
        TURBO_TRACE_SELECTION: "run.json"
      });
      expect(status).toBe(1);
    });

    // Coverage is measured over the files that ran: with fewer of them a
    // threshold is met or missed differently.
    it("keeps every file when a coverage threshold is checked", () => {
      const { ran } = run(
        "jest",
        ["--coverage", '--coverageThreshold={"global":{"statements":1}}'],
        { TURBO_TRACE_SELECTION: "run.json" }
      );
      expect(ran).toContain("b.test.js");
    });
  }
);

(vitestVersion ? describe : describe.skip)(
  "vitest, a result that differs from the run as it is",
  () => {
    // `passWithNoTests` is set only when a collected file is dropped.
    it("fails as vitest does when the command's filter matches no test file", () => {
      const { status } = run("vitest", ["run", "no-such-directory"], {
        TURBO_TRACE_SELECTION: "run.json"
      });
      expect(status).toBe(1);
    });

    // Vitest 3.2 lists a setup file twice in `server.deps.inlineFiles` of
    // the run (as a path and as a file URL), and once in the configuration
    // that is resolved to compare.
    it("drops the unselected files with a setup file of the configuration", () => {
      // Where vitest shows a plugin the run (3.1 and later).
      const [major, minor] = vitestVersion ?? [0, 0];
      if (major < 3 || (major === 3 && minor < 1)) {
        return;
      }
      writeFileSync(
        join(repo, "vitest/setup.config.mjs"),
        "import { turboTrace } from '@turbo/trace/vitest';\nexport default { plugins: [turboTrace()], test: { setupFiles: ['./setup.mjs'] } };\n"
      );
      writeFileSync(
        join(repo, "vitest/setup.mjs"),
        "globalThis.SETUP = true;\n"
      );
      writeFileSync(
        join(repo, "run-setup.json"),
        JSON.stringify(
          run3(null, "vitest/setup.config.mjs", {
            inputs: ["vitest/setup.mjs"]
          })
        )
      );
      const { ran, output } = run(
        "vitest",
        ["run", "--config", "setup.config.mjs"],
        { TURBO_TRACE_SELECTION: "run-setup.json" }
      );
      expect(output).not.toMatch(/running every test/);
      expect(ran).not.toContain("b.test.mjs");
    });
  }
);
