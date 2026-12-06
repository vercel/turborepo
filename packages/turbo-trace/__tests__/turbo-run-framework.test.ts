import { spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, relative, resolve } from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "@jest/globals";

// `turbo run` with the real jest, end to end, on an application that puts
// together what each makes the plugin look closer at a run:
//
// - a configuration built through a framework's factory (`next/jest`, here
//   a stand-in of a few lines installed under that name: the selection
//   reads the factory by its name);
// - a transformer of the repository that wraps the framework's and is
//   handed the framework's options, which name directories of the project;
// - the jsdom environment (a stand-in installed under its name), in a
//   repository whose package has a `browser` condition in its `exports`;
// - a binary of a workspace package that starts jest with a reporter of its
//   own package and preloads an installed package by its absolute path;
// - a store of packages as pnpm lays it out, and a `pnpm-lock.yaml` of two
//   documents.
//
// That run is narrowed. Each application next to it differs in one thing
// that the selection does not account for, and keeps every test file.
//
// Two more applications have an alias of their `jsconfig.json` that leads
// into another package of the workspace, which the framework hands the
// transformer in its options: one keeps every test file, the other vouches
// for its transformer and is narrowed.
//
// `TURBO_TRACE_TEST_TURBO` names the `turbo` binary; without it these tests
// are skipped.
const turbo = process.env.TURBO_TRACE_TEST_TURBO;
const runners =
  process.env.TURBO_TRACE_TEST_RUNNERS ?? resolve(__dirname, "..");
const jestInstalled = existsSync(
  join(runners, "node_modules/jest/package.json")
);

let repo: string;

function write(file: string, content: string): void {
  mkdirSync(dirname(join(repo, file)), { recursive: true });
  writeFileSync(join(repo, file), content);
}

/** A link at `from` (in the repository) to `to` (in the repository). */
function link(from: string, to: string): void {
  mkdirSync(dirname(join(repo, from)), { recursive: true });
  symlinkSync(
    relative(dirname(join(repo, from)), join(repo, to)),
    join(repo, from)
  );
}

function git(...args: string[]): void {
  const result = spawnSync("git", args, { cwd: repo, encoding: "utf8" });
  if (result.status !== 0) {
    throw new Error(`git ${args.join(" ")}: ${result.stderr}`);
  }
}

/** An installed package in the store, as pnpm names its directories. */
function store(
  directory: string,
  name: string,
  files: Record<string, string>
): string {
  const dir = `node_modules/.pnpm/${directory}/node_modules/${name}`;
  write(
    `${dir}/package.json`,
    JSON.stringify({ name, version: "1.0.0", main: "index.js" })
  );
  for (const [file, content] of Object.entries(files)) {
    write(`${dir}/${file}`, content);
  }
  return dir;
}

/** The jest environment of node that the installed jest uses. */
function nodeEnvironment(): string {
  const from = (manifest: string, request: string) =>
    createRequire(manifest).resolve(request);
  const cli = from(
    realpathSync(join(runners, "node_modules/jest/package.json")),
    "jest-cli/package.json"
  );
  return from(from(cli, "jest-config/package.json"), "jest-environment-node");
}

const spawn =
  "#!/usr/bin/env node\nconst { spawnSync } = require('node:child_process');\nconst path = require('node:path');\n";
const start = (reporter: string, more = "") =>
  `process.exit(spawnSync('jest', ['--reporters=default', \`--reporters=\${${reporter}}\`, ${more}...process.argv.slice(2)], { stdio: 'inherit' }).status ?? 1);\n`;
const preload = (name: string) =>
  `process.env.NODE_OPTIONS = \`--require \${require.resolve('${name}/register')}\`;\n`;
const summary = "path.join(__dirname, '..', 'reporters', 'summary.js')";

/** The binaries of the workspace package `wrap`. */
const binaries: Record<string, string> = {
  "wrap-jest": `${spawn}${preload("observe")}${start(summary)}`,
  // A reporter whose path the selection cannot read from the source.
  "wrap-jest-computed": `${spawn}${preload("observe")}${start("path.join(__dirname, '..', 'reporters', ['other', 'js'].join('.'))")}`,
  // A preloaded package that is a copy of a directory of the repository.
  "wrap-jest-copied": `${spawn}${preload("copied")}${start(summary)}`,
  // Another transformer than the configuration's, on the command line.
  "wrap-jest-transform": `${spawn}${preload("observe")}${start(summary, "'--transform', JSON.stringify({ '\\\\.js$': path.join(process.cwd(), 'tools/other-transformer.js') }), ")}`
};

/** The applications, by the binary their `test` script runs. */
const apps: Record<string, string> = {
  web: "wrap-jest",
  computed: "wrap-jest-computed",
  copied: "wrap-jest-copied",
  transform: "wrap-jest-transform",
  aliased: "wrap-jest",
  vouching: "wrap-jest"
};

/** The applications with an alias into the package `ui`. */
const aliased = ["aliased", "vouching"];

const config = (more = "") => `const nextJest = require('next/jest');
const { withTurboTrace } = require('@turbo/trace/jest');

const createJestConfig = nextJest({ dir: __dirname });

module.exports = withTurboTrace(
  async () => {
    const config = await createJestConfig({
      testEnvironment: 'jsdom',
      testMatch: ['<rootDir>/test/**/*.test.js']
    })();
    const [, options] = Object.values(config.transform)[0];
    return {
      ...config,
      transform: {
        '^.+\\\\.(t|j)sx?$': ['<rootDir>/tools/jest-transformer.js', options]
      }
    };
  },
  { preloads: ['observe', 'copied']${more} }
);
`;

const lockfile = (importers: string) => `---
lockfileVersion: '9.0'

importers:

  .:
    configDependencies: {}
    packageManagerDependencies:
      pnpm:
        specifier: 12.0.0
        version: 12.0.0

packages:

  pnpm@12.0.0:
    resolution: {integrity: sha512-0}

snapshots:

  pnpm@12.0.0: {}

---
lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .: {}
${importers}
packages:

  copied@file:vendor/copied:
    resolution: {directory: vendor/copied, type: directory}

  jest-environment-jsdom@1.0.0:
    resolution: {integrity: sha512-1}

  next@1.0.0:
    resolution: {integrity: sha512-2}

  observe@1.0.0:
    resolution: {integrity: sha512-3}

snapshots:

  copied@file:vendor/copied: {}

  jest-environment-jsdom@1.0.0: {}

  next@1.0.0: {}

  observe@1.0.0: {}
`;

(turbo && jestInstalled ? describe : describe.skip)(
  "turbo run on an application of a framework, in a pnpm workspace",
  () => {
    beforeAll(() => {
      repo = mkdtempSync(join(runners, ".trace-framework-"));
      write(
        "package.json",
        JSON.stringify({
          name: "framework-e2e",
          private: true,
          packageManager: "npm@10.5.0",
          workspaces: ["apps/*", "packages/*"],
          devDependencies: { "@turbo/trace": "1.0.0" }
        })
      );
      write("pnpm-workspace.yaml", "packages:\n  - apps/*\n  - packages/*\n");
      write("turbo.json", JSON.stringify({ tasks: { test: {} } }));
      write(".gitignore", "node_modules/\n.turbo\nran\n");

      // The installed packages.
      const register = { "register.js": "process.env.OBSERVED = '1';\n" };
      const observe = store("observe@1.0.0", "observe", register);
      write("vendor/copied/register.js", register["register.js"]);
      const copied = store("copied@file+vendor+copied", "copied", register);
      const jsdom = store(
        "jest-environment-jsdom@1.0.0",
        "jest-environment-jsdom",
        {
          "index.js": `module.exports = require(${JSON.stringify(nodeEnvironment())});\n`
        }
      );
      // The framework: a factory of jest configurations that adds its
      // transformer with options that name directories of the project.
      const next = store("next@1.0.0", "next", {
        "jest.js": `const fs = require('node:fs');
const path = require('node:path');
// The paths of the project's jsconfig.json, as they are written there.
const paths = (dir) => {
  const file = path.join(dir, 'jsconfig.json');
  return fs.existsSync(file)
    ? JSON.parse(fs.readFileSync(file, 'utf8')).compilerOptions.paths
    : { '@/*': ['./pages/*'] };
};
module.exports = ({ dir }) => (custom) => async () => ({
  ...custom,
  testPathIgnorePatterns: ['/node_modules/', '/.next/', ...(custom.testPathIgnorePatterns ?? [])],
  transform: {
    '^.+\\\\.(js|jsx|ts|tsx|mjs)$': [
      require.resolve('./dist/build/swc/jest-transformer'),
      {
        pagesDir: path.join(dir, 'pages'),
        resolvedBaseUrl: { baseUrl: dir, isImplicit: true },
        jsConfig: { compilerOptions: { paths: paths(dir) } }
      }
    ],
    ...custom.transform
  }
});
`,
        "dist/build/swc/jest-transformer.js":
          "module.exports = { createTransformer: () => ({ process: (source) => ({ code: source }) }) };\n"
      });
      mkdirSync(join(repo, "node_modules/@turbo"), { recursive: true });
      const linked = join(runners, "node_modules/@turbo/trace");
      symlinkSync(
        existsSync(linked) ? linked : resolve(__dirname, ".."),
        join(repo, "node_modules/@turbo/trace")
      );

      // The package of the binaries, with its reporters.
      write(
        "packages/wrap/package.json",
        JSON.stringify({
          name: "wrap",
          version: "1.0.0",
          private: true,
          bin: Object.fromEntries(
            Object.keys(binaries).map((name) => [name, `bin/${name}.js`])
          ),
          dependencies: {
            observe: "^1.0.0",
            copied: "file:../../vendor/copied"
          }
        })
      );
      for (const name of ["summary", "other"]) {
        write(
          `packages/wrap/reporters/${name}.js`,
          "module.exports = class {\n  onRunComplete() {}\n};\n"
        );
      }
      link("packages/wrap/node_modules/observe", observe);
      link("packages/wrap/node_modules/copied", copied);
      for (const [name, source] of Object.entries(binaries)) {
        write(`packages/wrap/bin/${name}.js`, source);
        chmodSync(join(repo, `packages/wrap/bin/${name}.js`), 0o755);
        link(`node_modules/.bin/${name}`, `packages/wrap/bin/${name}.js`);
      }
      link("node_modules/wrap", "packages/wrap");
      // A package with a file for browsers.
      write(
        "packages/ui/package.json",
        JSON.stringify({
          name: "ui",
          version: "1.0.0",
          private: true,
          exports: { ".": { browser: "./browser.js", default: "./index.js" } }
        })
      );
      write("packages/ui/index.js", "module.exports = 1;\n");
      write("packages/ui/browser.js", "module.exports = 1;\n");
      write("packages/ui/src/theme.js", "module.exports = 1;\n");
      link("node_modules/ui", "packages/ui");

      let importers = "";
      for (const [name, binary] of Object.entries(apps)) {
        const dir = `apps/${name}`;
        write(
          `${dir}/package.json`,
          JSON.stringify({
            name,
            version: "1.0.0",
            private: true,
            scripts: { test: binary },
            devDependencies: {
              "@turbo/trace": "1.0.0",
              "jest-environment-jsdom": "^1.0.0",
              next: "^1.0.0",
              ui: "workspace:*",
              wrap: "workspace:*"
            }
          })
        );
        importers += `\n  ${dir}:\n    devDependencies:\n      jest-environment-jsdom:\n        specifier: ^1.0.0\n        version: 1.0.0\n      next:\n        specifier: ^1.0.0\n        version: 1.0.0\n      ui:\n        specifier: workspace:*\n        version: link:../../packages/ui\n      wrap:\n        specifier: workspace:*\n        version: link:../../packages/wrap\n`;
        link(`${dir}/node_modules/next`, next);
        link(`${dir}/node_modules/jest-environment-jsdom`, jsdom);
        link(`${dir}/node_modules/ui`, "packages/ui");
        link(`${dir}/node_modules/wrap`, "packages/wrap");
        write(
          `${dir}/jest.config.js`,
          config(
            name === "vouching"
              ? ", transformers: ['<rootDir>/tools/jest-transformer.js']"
              : ""
          )
        );
        if (aliased.includes(name)) {
          write(
            `${dir}/jsconfig.json`,
            JSON.stringify({
              compilerOptions: {
                baseUrl: ".",
                paths: {
                  "@/*": ["./pages/*"],
                  "@ui/*": ["../../packages/ui/src/*"]
                }
              }
            })
          );
        }
        write(
          `${dir}/tools/jest-transformer.js`,
          "const inner = require('next/dist/build/swc/jest-transformer');\nmodule.exports = {\n  createTransformer: (options) => inner.createTransformer(options)\n};\n"
        );
        write(
          `${dir}/tools/other-transformer.js`,
          "module.exports = { process: (source) => ({ code: source }) };\n"
        );
        write(`${dir}/pages/index.js`, "module.exports = 1;\n");
        for (const unit of ["a", "b"]) {
          write(
            `${dir}/src/${unit}.js`,
            `const ui = require('ui');\nexports.${unit} = function ${unit}(x) {\n  return x + ui;\n};\n`
          );
          write(
            `${dir}/test/${unit}.test.js`,
            `const { ${unit} } = require('../src/${unit}');\ntest('${unit}', () => {\n  require('node:fs').appendFileSync(require('node:path').join(__dirname, '../../../ran'), __filename + '\\n');\n  expect(${unit}(1)).toBe(2);\n});\n`
          );
        }
      }
      importers += `\n  packages/ui: {}\n\n  packages/wrap:\n    dependencies:\n      copied:\n        specifier: file:../../vendor/copied\n        version: file:vendor/copied\n      observe:\n        specifier: ^1.0.0\n        version: 1.0.0\n`;
      write("pnpm-lock.yaml", lockfile(importers));
      git("init", "--quiet", "--initial-branch=main");
      git("config", "user.email", "turbo@example.com");
      git("config", "user.name", "turbo");
      git("config", "commit.gpgsign", "false");
      git("add", ".");
      git("commit", "--quiet", "-m", "Initial");
      // The change: the code of `a` in every application.
      for (const name of Object.keys(apps)) {
        const file = join(repo, `apps/${name}/src/a.js`);
        writeFileSync(
          file,
          readFileSync(file, "utf8").replace("return x + ui", "return ui + x")
        );
      }
    });

    afterAll(() => rmSync(repo, { recursive: true, force: true }));

    it("narrows the run, and keeps every file when one part is not accounted for", () => {
      const result = spawnSync(
        turbo ?? "turbo",
        ["run", "test", "--force", "--output-logs=full"],
        {
          cwd: repo,
          encoding: "utf8",
          env: {
            PATH: process.env.PATH,
            HOME: process.env.HOME,
            CI: "1",
            TURBO_SCM_BASE: "HEAD",
            TURBO_TELEMETRY_DISABLED: "1",
            DO_NOT_TRACK: "1"
          },
          timeout: 300_000
        }
      );
      const output = result.stdout + result.stderr;
      const ran: Record<string, string[]> = {};
      const lines = existsSync(join(repo, "ran"))
        ? readFileSync(join(repo, "ran"), "utf8").trim().split("\n")
        : [];
      for (const line of lines) {
        const [, name, file] =
          /apps\/([^/]+)\/test\/([ab])\.test/.exec(line) ?? [];
        (ran[name] ??= []).push(file);
        ran[name].sort();
      }
      const logOf = (name: string): string =>
        output
          .split("\n")
          .filter((line) => line.startsWith(`${name}:test:`))
          .join("\n");
      expect({
        status: result.status,
        ran,
        output: result.status === 0 ? "" : output
      }).toEqual({
        status: 0,
        output: "",
        ran: {
          web: ["a"],
          computed: ["a", "b"],
          copied: ["a", "b"],
          transform: ["a", "b"],
          aliased: ["a", "b"],
          vouching: ["a"]
        }
      });
      for (const name of Object.keys(apps)) {
        expect(output).toContain(
          `affected tests: ${name}#test runs 1 of 2 test files`
        );
      }
      expect(logOf("web")).toContain("turbo trace: running 1 of 2 test files");
      expect(logOf("computed")).toContain(
        "turbo trace: `reporters` names packages/wrap/reporters/other.js, which the selection did not read from the configuration: running every test"
      );
      expect(logOf("copied")).toMatch(
        /turbo trace: node preloads .*copied@file\+vendor\+copied.*register\.js, which is not a package installed from a registry: running every test/
      );
      expect(logOf("transform")).toMatch(
        /turbo trace: jest resolved another `transform` than apps\/transform\/jest\.config\.js alone gives: running every test/
      );
      // The alias into another package, in the options of the transformer.
      expect(logOf("aliased")).toContain(
        "turbo trace: `transform` names packages/ui/src, which the selection did not read from the configuration (the `transformers` option of the plugin can vouch for the transformer apps/aliased/tools/jest-transformer.js): running every test"
      );
      expect(logOf("vouching")).toContain(
        "turbo trace: running 1 of 2 test files"
      );
      expect(logOf("vouching")).not.toContain("running every test");
    });

    it("keeps every file when a file of the directory of pages changes, unless the transformer is vouched for", () => {
      // The options that the framework hands the transformer name the
      // directory of the pages. A change outside it narrows the run (the
      // test above); with a change of a page, what the transformer reads
      // there is not what it read before. The application that vouches
      // for its transformer says that it reads nothing there: no test
      // file imports the page, and none runs.
      git("stash", "--quiet");
      try {
        for (const name of ["web", "vouching"]) {
          writeFileSync(
            join(repo, `apps/${name}/pages/index.js`),
            "module.exports = 2;\n"
          );
        }
        rmSync(join(repo, "ran"), { force: true });
        const result = spawnSync(
          turbo ?? "turbo",
          [
            "run",
            "test",
            "--filter=web",
            "--filter=vouching",
            "--force",
            "--output-logs=full"
          ],
          {
            cwd: repo,
            encoding: "utf8",
            env: {
              PATH: process.env.PATH,
              HOME: process.env.HOME,
              CI: "1",
              TURBO_SCM_BASE: "HEAD",
              TURBO_TELEMETRY_DISABLED: "1",
              DO_NOT_TRACK: "1"
            },
            timeout: 300_000
          }
        );
        const output = result.stdout + result.stderr;
        const ran = existsSync(join(repo, "ran"))
          ? readFileSync(join(repo, "ran"), "utf8")
              .trim()
              .split("\n")
              .map((line) =>
                /apps\/([^/]+)\/test\/([ab])\.test/
                  .exec(line)
                  ?.slice(1)
                  .join(" ")
              )
              .sort()
          : [];
        expect({ status: result.status, ran }).toEqual({
          status: 0,
          ran: ["web a", "web b"]
        });
        for (const name of ["web", "vouching"]) {
          expect(output).toContain(
            `affected tests: ${name}#test runs 0 of 2 test files`
          );
        }
        expect(output).toContain("turbo trace: running 0 of 2 test files");
        expect(output).toContain(
          "turbo trace: the options of the transformer apps/web/tools/jest-transformer.js name the directory apps/web/pages, and apps/web/pages/index.js below it changed: running every test"
        );
      } finally {
        git("checkout", "--quiet", ".");
        git("stash", "pop", "--quiet");
        rmSync(join(repo, "ran"), { force: true });
      }
    });

    it("runs every test of the applications for a change of the reporter, of the file for browsers and of a transformer that is vouched for", () => {
      git("stash", "--quiet");
      const narrowed: Record<string, string | undefined> = {};
      try {
        for (const [file, name] of [
          ["packages/wrap/reporters/summary.js", "web"],
          ["packages/ui/browser.js", "web"],
          // The transformer is an input of every test of the run.
          ["apps/vouching/tools/jest-transformer.js", "vouching"]
        ]) {
          // A change of the code: one of a comment changes no module.
          writeFileSync(
            join(repo, file),
            `${readFileSync(join(repo, file), "utf8")}module.exports.changed = true;\n`
          );
          const result = spawnSync(
            turbo ?? "turbo",
            ["run", "test", `--filter=${name}`, "--dry=json"],
            {
              cwd: repo,
              encoding: "utf8",
              env: {
                PATH: process.env.PATH,
                HOME: process.env.HOME,
                TURBO_SCM_BASE: "HEAD",
                TURBO_TELEMETRY_DISABLED: "1",
                DO_NOT_TRACK: "1"
              }
            }
          );
          narrowed[file] = /\w+#test runs \d of 2 test files/.exec(
            result.stderr
          )?.[0];
          git("checkout", "--quiet", ".");
        }
        // No test file can be left out: the task runs as it is.
        expect(narrowed).toEqual({});
      } finally {
        git("checkout", "--quiet", ".");
        git("stash", "pop", "--quiet");
      }
    });
  }
);
