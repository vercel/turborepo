import { spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "@jest/globals";

// `turbo run` with the real runners, end to end: which test files run when
// a script starts its runner in a way that is not the run the selection was
// made for, and when it starts that run with words of its own.
//
// `TURBO_TRACE_TEST_TURBO` names the `turbo` binary; without it these tests
// are skipped. The runners are those of `runners.test.ts`
// (`TURBO_TRACE_TEST_RUNNERS`, or this package's own).
const turbo = process.env.TURBO_TRACE_TEST_TURBO;
const runners =
  process.env.TURBO_TRACE_TEST_RUNNERS ?? resolve(__dirname, "..");
const version = (runner: string): number[] | undefined => {
  const manifest = join(runners, "node_modules", runner, "package.json");
  return existsSync(manifest)
    ? JSON.parse(readFileSync(manifest, "utf8")).version.split(".").map(Number)
    : undefined;
};
const jestVersion = version("jest");
const vitestVersion = version("vitest");
// `configureVitest`, where a plugin sees the resolved configuration, came
// with vitest 3.1.
const vitestSees =
  vitestVersion !== undefined &&
  (vitestVersion[0] > 3 || (vitestVersion[0] === 3 && vitestVersion[1] >= 1));

const spawn =
  "#!/usr/bin/env node\nconst { spawnSync } = require('node:child_process');\n";
const exit = "{ stdio: 'inherit' }).status ?? 1);\n";

/** The binaries of the workspace package `tools`. */
const tools: Record<string, string> = {
  // Hands jest another configuration.
  "jest-other": `${spawn}process.exit(spawnSync('jest', ['--config', 'jest.alt.config.js', ...process.argv.slice(2)], ${exit}`,
  // Preloads a module into jest, named through a template string.
  "jest-preload": `${spawn}process.env.NODE_OPTIONS = \`--require \${__dirname}/pre.js\`;\nprocess.exit(spawnSync('jest', process.argv.slice(2), ${exit}`,
  // Preloads a module of an installed package, named the same way.
  "jest-observed": `${spawn}const observe = "observe";\nprocess.env.NODE_OPTIONS = \`--require \${observe}/register\`;\nprocess.exit(spawnSync('jest', process.argv.slice(2), ${exit}`,
  // Preloads a module of an installed package by the absolute path that
  // the binary's own package resolves it to.
  "jest-wrapped": `${spawn}process.env.NODE_OPTIONS = \`--require \${require.resolve("observe/register")}\`;\nprocess.exit(spawnSync('jest', process.argv.slice(2), ${exit}`,
  // Adds a reporter of its own package to every run, by a path it joins
  // to its own location; and one whose name it computes.
  "jest-reported": `${spawn}const path = require('node:path');\nconst reporter = path.join(__dirname, '..', 'reporters', 'summary.js');\nprocess.exit(spawnSync('jest', ['--reporters=default', \`--reporters=\${reporter}\`, ...process.argv.slice(2)], ${exit}`,
  "jest-unreported": `${spawn}const path = require('node:path');\nconst reporter = path.join(__dirname, '..', 'reporters', ['other', 'js'].join('.'));\nprocess.exit(spawnSync('jest', ['--reporters=default', \`--reporters=\${reporter}\`, ...process.argv.slice(2)], ${exit}`,
  // Hands vitest its words as they are.
  "vitest-forward": `${spawn}process.exit(spawnSync('vitest', process.argv.slice(2), ${exit}`,
  // Starts vitest, with options of its own that vitest never sees.
  "vitest-tool": `${spawn}const own = process.argv.slice(2).filter((word) => word.startsWith('--type=') || word === '--service');\nif (own.length === 0) { process.exit(2); }\nprocess.exit(spawnSync('vitest', ['run'], ${exit}`
};

const jestConfig = (more = "") =>
  `const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ testEnvironment: 'node', testMatch: ['<rootDir>/test/**/*.test.js']${more} });\n`;
const vitestConfig = (test = "", imports = "") =>
  `${imports}import { turboTrace } from '@turbo/trace/vitest';\nexport default { plugins: [turboTrace()], test: { include: ['test/**/*.test.mjs']${test} } };\n`;
// A jest configuration that computes values with `path` and `fs`.
const jestComputed = (more: string, options = "") =>
  `const { withTurboTrace } = require('@turbo/trace/jest');\nconst path = require('node:path');\nconst fs = require('node:fs');\nmodule.exports = withTurboTrace({ testEnvironment: 'node', testMatch: ['<rootDir>/test/**/*.test.js'], ${more} }${options});\n`;
// The coverage provider of vitest, where the runners are installed with one.
const coverageProvider = existsSync(
  join(runners, "node_modules/@vitest/coverage-v8/package.json")
);

interface Package {
  script: string;
  runner: "jest" | "vitest";
  files?: Record<string, string>;
  /** The configuration file, when it is not the plain one. */
  config?: string;
  /** Whether `turbo run` hands the task a document (it does by default). */
  document?: boolean;
  /** What the manifest declares besides the plugin and the tools. */
  dependencies?: Record<string, string>;
  /**
   * Files of the repository that change with the code of `a`, by their
   * paths from the root.
   */
  changes?: string[];
}

// A transformer that reads every file of the directory its options name,
// and puts what it read into the code it is handed.
const reads =
  "const fs = require('node:fs');\nconst path = require('node:path');\nmodule.exports = {\n  process(source, file, options) {\n    const dir = options.transformerConfig.dir;\n    let read = '';\n    for (const name of fs.readdirSync(dir)) {\n      read += fs.readFileSync(path.join(dir, name), 'utf8').trim();\n    }\n    return { code: source.replace(/__READ__/g, read) };\n  }\n};\n";
// The same for a directory that its options name from `<rootDir>`: the
// transformer puts the root directory of the project in its place.
const readsFromRoot = reads.replace(
  "options.transformerConfig.dir;",
  "options.transformerConfig.dir.replace('<rootDir>', options.config.rootDir);"
);
const reading = (dir: string, transformer = "support/reads.js") =>
  jestComputed(
    `transform: { '\\\\.js$': ['<rootDir>/${transformer}', { dir: path.resolve(__dirname, '${dir}') }] }`
  );

const setup = { "support/setup.js": "global.SETUP = true;\n" };

const alt = {
  "jest.alt.config.js": jestConfig(
    ", setupFilesAfterEnv: ['<rootDir>/alt-setup.js']"
  ),
  "alt-setup.js": "global.ALT = true;\n"
};

/** The packages: each with `src/a` (changed) and `src/b`, and a test of each. */
const packages: Record<string, Package> = {
  plain: { script: "jest", runner: "jest", files: { "setup.js": "\n" } },
  env: {
    script: "TS_NODE_PROJECT=tsconfig.test.json DEBUG=1 jest",
    runner: "jest"
  },
  named: { script: "jest --config jest.config.js --ci", runner: "jest" },
  short: { script: "jest -c=jest.alt.config.js", runner: "jest", files: alt },
  other: { script: "jest-other", runner: "jest", files: alt },
  preload: { script: "jest-preload", runner: "jest" },
  observed: { script: "jest-observed", runner: "jest" },
  // The same preloaded package, which the configuration vouches for and
  // the manifest takes from a registry.
  vouched: {
    script: "jest-observed",
    runner: "jest",
    config: jestComputed("", ", { preloads: ['observe'] }"),
    dependencies: { observe: "^1.0.0" }
  },
  // Vouched for, and a directory of the repository by the manifest.
  copied: {
    script: "jest-observed",
    runner: "jest",
    config: jestComputed("", ", { preloads: ['observe'] }"),
    dependencies: { observe: "file:../../vendor/observe" }
  },
  // The same package, preloaded by a binary of another package that
  // resolves it to an absolute path. This package does not declare it.
  wrapped: {
    script: "jest-wrapped",
    runner: "jest",
    config: jestComputed("", ", { preloads: ['observe'] }")
  },
  // A directory of the package that node finds modules in by their names.
  nodepath: { script: "NODE_PATH=src jest", runner: "jest" },
  // A reporter of the package: it can fail the run for a result, and the
  // selection reads it from the configuration.
  reporter: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "reporters: ['default', '<rootDir>/support/reporter.js']"
    ),
    files: { "support/reporter.js": "module.exports = class {};\n" }
  },
  // A reporter that the binary of another package adds to the run: the
  // selection reads it from the binary's source, or cannot.
  reported: { script: "jest-reported", runner: "jest" },
  unreported: { script: "jest-unreported", runner: "jest" },
  // A transformer of the package that is handed directories of the
  // project in its options, as a framework's configuration does; and one
  // whose options name a file.
  transformed: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "transform: { '\\\\.js$': ['<rootDir>/support/transformer.js', { pagesDir: path.join(__dirname, 'pages'), jsConfig: { compilerOptions: { paths: { '@/*': ['./pages/*'] } } } }] }"
    ),
    files: {
      "support/transformer.js":
        "module.exports = { process: (source) => ({ code: source }) };\n",
      "pages/index.js": "module.exports = 1;\n"
    }
  },
  // A transformer that reads the files of a directory which only its
  // options name. In the package, with a change of a file there; at the
  // root of the repository; in another package; and behind a file of the
  // package that wraps the transformer.
  macros: {
    script: "jest",
    runner: "jest",
    config: reading("macros"),
    files: { "support/reads.js": reads, "macros/m.js": "// one\n" },
    changes: ["packages/macros/macros/m.js"]
  },
  // The same directory without a change in it.
  macrosheld: {
    script: "jest",
    runner: "jest",
    config: reading("macros"),
    files: { "support/reads.js": reads, "macros/m.js": "// one\n" }
  },
  // The directory written with jest's word for the root directory, which
  // jest hands to the transformer as it is: with a change in it, and
  // without one.
  tokened: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "transform: { '\\\\.js$': ['<rootDir>/support/reads.js', { dir: '<rootDir>/macros' }] }"
    ),
    files: { "support/reads.js": readsFromRoot, "macros/m.js": "// one\n" },
    changes: ["packages/tokened/macros/m.js"]
  },
  tokenedheld: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "transform: { '\\\\.js$': ['<rootDir>/support/reads.js', { dir: '<rootDir>/macros' }] }"
    ),
    files: { "support/reads.js": readsFromRoot, "macros/m.js": "// one\n" }
  },
  rootschema: {
    script: "jest",
    runner: "jest",
    config: reading("../../schema"),
    files: { "support/reads.js": reads },
    changes: ["schema/a.graphql"]
  },
  sharedschema: {
    script: "jest",
    runner: "jest",
    config: reading("../shared/defs"),
    files: { "support/reads.js": reads },
    changes: ["packages/shared/defs/a.graphql"]
  },
  wrapping: {
    script: "jest",
    runner: "jest",
    config: reading("../shared/defs", "support/wraps.js"),
    files: {
      "support/reads.js": reads,
      "support/wraps.js":
        "const inner = require('./reads.js');\nmodule.exports = { process: (...args) => inner.process(...args) };\n"
    },
    changes: ["packages/shared/defs/a.graphql"]
  },
  optioned: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "transform: { '\\\\.js$': ['<rootDir>/support/transformer.js', { plugin: path.join(__dirname, 'support/plugin.js') }] }"
    ),
    files: {
      "support/transformer.js":
        "module.exports = { process: (source) => ({ code: source }) };\n",
      "support/plugin.js": "module.exports = 1;\n"
    }
  },
  // The root of the repository in the options of the test environment,
  // where a program that reports on runs puts it.
  rooted: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "testEnvironmentOptions: { repositoryRoot: path.resolve(__dirname, '../..') }"
    )
  },
  // An alias to the entry of a package of the workspace, which is build
  // output that git ignores: the selection reads it.
  mapped: {
    script: "jest",
    runner: "jest",
    config: jestComputed("moduleNameMapper: { '^ui$': require.resolve('ui') }")
  },
  // A condition of \`exports\` that a manifest of the repository names and
  // only this run resolves with: the selection follows every branch.
  condition: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "testEnvironmentOptions: { customExportConditions: ['special'] }"
    )
  },
  // The word with which vitest runs once, through a binary that hands its
  // words on.
  forwarded: { script: "vitest-forward run", runner: "vitest" },
  // Code in a string of the configuration that imports a file.
  injected: {
    script: "vitest run",
    runner: "vitest",
    config:
      "import { turboTrace } from '@turbo/trace/vitest';\nexport default { plugins: [turboTrace()], esbuild: { jsxInject: 'import \"../src/b.mjs\"' }, test: { include: ['test/**/*.test.mjs'] } };\n"
  },
  // Setup files that the configuration computes: the files of a directory,
  // and a file named by an environment variable. The selection cannot say
  // which they are, and selects every test of the package.
  listed: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "setupFiles: fs.readdirSync(path.join(__dirname, 'support')).map((name) => '<rootDir>/support/' + name)"
    ),
    files: setup,
    document: false
  },
  variable: {
    script: "SETUP_FILE=./support/setup.js jest",
    runner: "jest",
    config: jestComputed(
      "setupFiles: process.env.SETUP_FILE ? [path.resolve(__dirname, process.env.SETUP_FILE)] : []"
    ),
    files: setup,
    document: false
  },
  // A setup file whose path is joined from the parts of an array, which
  // the selection reads.
  spread: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "setupFiles: [path.join(__dirname, ...['config', '..', 'support'], 'setup.js')]"
    ),
    files: setup
  },
  // Directories that jest finds modules in, which the selection does not
  // follow.
  paths: {
    script: "jest",
    runner: "jest",
    config: jestComputed("modulePaths: ['<rootDir>/support']"),
    files: setup
  },
  directories: {
    script: "jest",
    runner: "jest",
    config: jestComputed("moduleDirectories: ['node_modules', 'support']"),
    files: setup
  },
  serializer: {
    script: "jest",
    runner: "jest",
    config: jestComputed(
      "snapshotSerializers: ['<rootDir>/support/serializer.js']"
    ),
    files: {
      "support/serializer.js":
        "module.exports = { test: () => false, print: () => '' };\n"
    }
  },
  // Coverage that is checked against a threshold, and coverage alone.
  threshold: {
    script: "jest --coverage",
    runner: "jest",
    config: jestComputed("coverageThreshold: { global: { statements: 1 } }")
  },
  measured: { script: "jest --coverage", runner: "jest" },
  tool: { script: "vitest-tool --type=unit --service", runner: "vitest" },
  // A setup file of vitest, which the selection reads.
  vsetup: {
    script: "vitest run",
    runner: "vitest",
    config: vitestConfig(", setupFiles: ['./support/setup.mjs']"),
    files: { "support/setup.mjs": "globalThis.SETUP = true;\n" }
  },
  // The setup files of a directory.
  vlisted: {
    script: "vitest run",
    runner: "vitest",
    config: vitestConfig(
      ", setupFiles: readdirSync('support').map((name) => './support/' + name)",
      "import { readdirSync } from 'node:fs';\n"
    ),
    files: { "support/setup.mjs": "globalThis.SETUP = true;\n" },
    document: false
  },
  ...(coverageProvider && {
    vthreshold: {
      script: "vitest run --coverage.enabled --coverage.provider=v8",
      runner: "vitest" as const,
      config: vitestConfig(", coverage: { thresholds: { lines: 1 } }")
    }
  })
};

const present = Object.entries(packages).filter(([, { runner }]) =>
  runner === "jest" ? jestVersion : vitestVersion
);

let repo: string;

function write(file: string, content: string): void {
  mkdirSync(dirname(join(repo, file)), { recursive: true });
  writeFileSync(join(repo, file), content);
}

function git(...args: string[]): void {
  const result = spawnSync("git", args, { cwd: repo, encoding: "utf8" });
  if (result.status !== 0) {
    throw new Error(`git ${args.join(" ")}: ${result.stderr}`);
  }
}

/** `turbo run test <args>`: its output, and the test files that ran, by package. */
function run(args: string[] = []) {
  rmSync(join(repo, "ran"), { force: true });
  const result = spawnSync(
    turbo ?? "turbo",
    ["run", "test", "--force", "--output-logs=full", ...args],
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
  const lines = existsSync(join(repo, "ran"))
    ? readFileSync(join(repo, "ran"), "utf8").trim().split("\n")
    : [];
  const ran: Record<string, string[]> = {};
  for (const line of lines) {
    const [, name, file] =
      /packages\/([^/]+)\/test\/([ab])\.test/.exec(line) ?? [];
    (ran[name] ??= []).push(file);
    ran[name].sort();
  }
  return { output: result.stdout + result.stderr, ran, status: result.status };
}

/** The lines the task of `name` printed. */
const logOf = (output: string, name: string): string =>
  output
    .split("\n")
    .filter((line) => line.startsWith(`${name}:test:`))
    .join("\n");

(turbo ? describe : describe.skip)("turbo run with the real runners", () => {
  beforeAll(() => {
    repo = mkdtempSync(join(runners, ".trace-fixture-"));
    const lock: Record<string, unknown> = {
      "": {
        name: "e2e",
        workspaces: ["packages/*"],
        devDependencies: { "@turbo/trace": "1.0.0" }
      },
      "node_modules/@turbo/trace": { version: "1.0.0", dev: true },
      "node_modules/observe": {
        version: "1.0.0",
        resolved: "https://registry.npmjs.org/observe/-/observe-1.0.0.tgz",
        integrity: "sha512-0",
        dev: true
      },
      // A copy of a directory of the repository, in the package that asks
      // for one.
      "packages/copied/node_modules/observe": {
        version: "1.0.0",
        resolved: "file:../../vendor/observe"
      },
      "node_modules/tools": { resolved: "packages/tools", link: true },
      "node_modules/ui": { resolved: "packages/ui", link: true },
      "packages/ui": { name: "ui", version: "1.0.0" },
      "packages/tools": {
        name: "tools",
        version: "1.0.0",
        bin: Object.fromEntries(
          Object.keys(tools).map((name) => [name, `bin/${name}.js`])
        )
      }
    };
    write(
      "package.json",
      JSON.stringify({
        name: "e2e",
        private: true,
        packageManager: "npm@10.5.0",
        workspaces: ["packages/*"],
        devDependencies: { "@turbo/trace": "1.0.0" }
      })
    );
    write("turbo.json", JSON.stringify({ tasks: { test: {} } }));
    write(".gitignore", "node_modules/\n.turbo\nran\ncoverage/\ndist/\n");
    // A package whose entry is build output, with a condition of its own.
    write(
      "packages/ui/package.json",
      JSON.stringify({
        name: "ui",
        version: "1.0.0",
        private: true,
        main: "dist/index.js",
        exports: {
          ".": { special: "./src/special.js", default: "./dist/index.js" }
        }
      })
    );
    write("packages/ui/src/index.js", "module.exports = 1;\n");
    write("packages/ui/src/special.js", "module.exports = 2;\n");
    write("packages/ui/dist/index.js", "module.exports = 1;\n");
    mkdirSync(join(repo, "node_modules"), { recursive: true });
    symlinkSync(join(repo, "packages/ui"), join(repo, "node_modules/ui"));
    write(
      "packages/tools/package.json",
      JSON.stringify({
        name: "tools",
        version: "1.0.0",
        private: true,
        bin: (lock["packages/tools"] as { bin: unknown }).bin
      })
    );
    // Data that transformers read: at the root, and in a package.
    write("schema/a.graphql", "type A\n");
    write(
      "packages/shared/package.json",
      JSON.stringify({ name: "shared", version: "1.0.0", private: true })
    );
    write("packages/shared/defs/a.graphql", "type A\n");
    lock["packages/shared"] = { name: "shared", version: "1.0.0" };
    lock["node_modules/shared"] = { resolved: "packages/shared", link: true };
    write("packages/tools/bin/pre.js", "process.env.PRELOADED = '1';\n");
    for (const name of ["summary", "other"]) {
      write(
        `packages/tools/reporters/${name}.js`,
        "module.exports = class {\n  onRunComplete() {}\n};\n"
      );
    }
    // An installed package: `node_modules` is no part of the repository.
    write("node_modules/observe/register.js", "process.env.OBSERVED = '1';\n");
    const observe = JSON.stringify({ name: "observe", version: "1.0.0" });
    write("node_modules/observe/package.json", observe);
    write("packages/copied/node_modules/observe/register.js", "\n");
    write("packages/copied/node_modules/observe/package.json", observe);
    mkdirSync(join(repo, "node_modules/.bin"), { recursive: true });
    mkdirSync(join(repo, "node_modules/@turbo"), { recursive: true });
    const linked = join(runners, "node_modules/@turbo/trace");
    symlinkSync(
      existsSync(linked) ? linked : resolve(__dirname, ".."),
      join(repo, "node_modules/@turbo/trace")
    );
    for (const [name, source] of Object.entries(tools)) {
      write(`packages/tools/bin/${name}.js`, source);
      chmodSync(join(repo, `packages/tools/bin/${name}.js`), 0o755);
      symlinkSync(
        join(repo, `packages/tools/bin/${name}.js`),
        join(repo, "node_modules/.bin", name)
      );
    }
    for (const [
      name,
      { script, runner, files, config, dependencies }
    ] of present) {
      const dir = `packages/${name}`;
      const manifest = {
        name,
        version: "1.0.0",
        private: true,
        scripts: { test: script },
        devDependencies: {
          "@turbo/trace": "1.0.0",
          tools: "*",
          ...dependencies
        }
      };
      write(`${dir}/package.json`, JSON.stringify(manifest));
      lock[dir] = {
        name,
        version: "1.0.0",
        devDependencies: manifest.devDependencies
      };
      lock[`node_modules/${name}`] = { resolved: dir, link: true };
      for (const [file, content] of Object.entries(files ?? {})) {
        write(`${dir}/${file}`, content);
      }
      for (const unit of ["a", "b"]) {
        if (runner === "jest") {
          write(`${dir}/jest.config.js`, config ?? jestConfig());
          write(
            `${dir}/src/${unit}.js`,
            `exports.${unit} = function ${unit}(x) {\n  return x + 1;\n};\n`
          );
          write(
            `${dir}/test/${unit}.test.js`,
            `const { ${unit} } = require('../src/${unit}');\ntest('${unit}', () => {\n  require('node:fs').appendFileSync(require('node:path').join(__dirname, '../../../ran'), __filename + '\\n');\n  expect(${unit}(1)).toBe(2);\n});\n`
          );
        } else {
          write(`${dir}/vitest.config.mjs`, config ?? vitestConfig());
          write(
            `${dir}/src/${unit}.mjs`,
            `export function ${unit}(x) {\n  return x + 1;\n}\n`
          );
          write(
            `${dir}/test/${unit}.test.mjs`,
            `import { appendFileSync } from 'node:fs';\nimport { fileURLToPath } from 'node:url';\nimport { expect, test } from 'vitest';\nimport { ${unit} } from '../src/${unit}.mjs';\ntest('${unit}', () => {\n  appendFileSync(new URL('../../../ran', import.meta.url), fileURLToPath(import.meta.url) + '\\n');\n  expect(${unit}(1)).toBe(2);\n});\n`
          );
        }
      }
    }
    write(
      "package-lock.json",
      JSON.stringify({
        name: "e2e",
        lockfileVersion: 3,
        requires: true,
        packages: lock
      })
    );
    git("init", "--quiet", "--initial-branch=main");
    git("config", "user.email", "turbo@example.com");
    git("config", "user.name", "turbo");
    git("config", "commit.gpgsign", "false");
    git("add", ".");
    git("commit", "--quiet", "-m", "Initial");
    // The change: the code of `a` in every package, and what a package
    // names besides.
    for (const [name, { runner, changes }] of present) {
      const file = join(
        repo,
        `packages/${name}/src/a.${runner === "jest" ? "js" : "mjs"}`
      );
      writeFileSync(
        file,
        readFileSync(file, "utf8").replace("return x + 1", "return 1 + x")
      );
      for (const other of changes ?? []) {
        const text = readFileSync(join(repo, other), "utf8");
        writeFileSync(join(repo, other), text.replace(/one|A/, "two"));
      }
    }
  });

  afterAll(() => rmSync(repo, { recursive: true, force: true }));

  const narrowed = ["a"];
  const every = ["a", "b"];

  it("narrows the run of the selection, and keeps every file in another run", () => {
    const { output, ran, status } = run();
    expect({ status, output: status === 0 ? "" : output }).toEqual({
      status: 0,
      output: ""
    });
    const expected: Record<string, string[]> = {
      plain: narrowed,
      // Variables in front of the runner, and the package's own
      // configuration by name: the run of the selection.
      env: narrowed,
      named: narrowed,
      // Another configuration: in the script, and in a binary.
      short: every,
      other: every,
      // A module of the workspace that the binary preloads, and one of an
      // installed package that nobody vouches for.
      preload: every,
      observed: every,
      vouched: narrowed,
      copied: every,
      // Preloaded by the path another package resolves it to.
      wrapped: narrowed,
      nodepath: every,
      reporter: narrowed,
      reported: narrowed,
      unreported: every,
      transformed: narrowed,
      // A directory in the options of a transformer: one of the package
      // with a change in it, and one outside the package.
      macros: every,
      macrosheld: narrowed,
      tokened: every,
      tokenedheld: narrowed,
      rootschema: every,
      sharedschema: every,
      wrapping: every,
      optioned: every,
      rooted: narrowed,
      mapped: narrowed,
      condition: narrowed,
      forwarded: vitestSees ? narrowed : every,
      injected: every,
      // Computed setup files: the selection selects every test.
      listed: every,
      variable: every,
      vlisted: every,
      // A path the selection reads, also through a spread array.
      spread: narrowed,
      serializer: narrowed,
      // Directories of modules that the selection does not follow.
      paths: every,
      directories: every,
      // Coverage with a threshold, and without one.
      threshold: every,
      measured: narrowed,
      vthreshold: every,
      // A binary with options of its own around the run of the selection.
      tool: vitestSees ? narrowed : every,
      // A setup file of the configuration, which vitest 3.2 lists twice.
      vsetup: vitestSees ? narrowed : every
    };
    expect(ran).toEqual(
      Object.fromEntries(present.map(([name]) => [name, expected[name]]))
    );
    // `turbo run` hands every one of them a document, but those whose
    // tests the selection selects for any change in their package.
    for (const [name, { document }] of present) {
      const line = `affected tests: ${name}#test runs 1 of 2 test files`;
      if (document === false) {
        expect(output).not.toContain(line);
      } else {
        expect(output).toContain(line);
      }
    }
    if (jestVersion) {
      expect(logOf(output, "plain")).toContain(
        "turbo trace: running 1 of 2 test files"
      );
      expect(logOf(output, "short")).toMatch(
        /turbo trace: jest runs a project in packages\/short that packages\/short\/jest\.config\.js alone does not give: running every test/
      );
      expect(logOf(output, "other")).toMatch(
        /turbo trace: .*packages\/other\/jest\.config\.js alone does not give: running every test/
      );
      expect(logOf(output, "preload")).toMatch(
        /turbo trace: node preloads .*pre\.js, which the selection does not account for: running every test/
      );
      expect(logOf(output, "observed")).toMatch(
        /turbo trace: node preloads observe\/register, which the selection does not account for.*: running every test/
      );
      expect(logOf(output, "copied")).toMatch(
        /turbo trace: node preloads observe\/register, which is not a package installed from a registry: running every test/
      );
      expect(logOf(output, "vouched")).not.toContain("running every test");
      expect(logOf(output, "spread")).not.toContain("running every test");
      expect(logOf(output, "serializer")).not.toContain("running every test");
      expect(logOf(output, "paths")).toContain(
        "turbo trace: jest finds modules in packages/paths/support (`modulePaths`), which the selection does not follow: running every test"
      );
      expect(logOf(output, "wrapped")).not.toContain("running every test");
      expect(logOf(output, "mapped")).not.toContain("running every test");
      expect(logOf(output, "nodepath")).toContain(
        "turbo trace: NODE_PATH names packages/nodepath/src, a directory of the repository that the selection does not look for modules in: running every test"
      );
      expect(logOf(output, "reporter")).not.toContain("running every test");
      expect(logOf(output, "reported")).not.toContain("running every test");
      expect(logOf(output, "unreported")).toContain(
        "turbo trace: `reporters` names packages/tools/reporters/other.js, which the selection did not read from the configuration: running every test"
      );
      expect(logOf(output, "transformed")).not.toContain("running every test");
      expect(logOf(output, "macros")).toContain(
        "turbo trace: the options of the transformer packages/macros/support/reads.js name the directory packages/macros/macros, and packages/macros/macros/m.js below it changed: running every test"
      );
      expect(logOf(output, "macrosheld")).not.toContain("running every test");
      expect(logOf(output, "tokened")).toContain(
        "turbo trace: the options of the transformer packages/tokened/support/reads.js name the directory packages/tokened/macros, and packages/tokened/macros/m.js below it changed: running every test"
      );
      expect(logOf(output, "tokenedheld")).not.toContain("running every test");
      expect(logOf(output, "rootschema")).toContain(
        "turbo trace: `transform` names schema, which the selection did not read from the configuration (the `transformers` option of the plugin can vouch for the transformer packages/rootschema/support/reads.js): running every test"
      );
      for (const [name, transformer] of [
        ["sharedschema", "reads.js"],
        ["wrapping", "wraps.js"]
      ]) {
        expect(logOf(output, name)).toContain(
          `turbo trace: \`transform\` names packages/shared/defs, which the selection did not read from the configuration (the \`transformers\` option of the plugin can vouch for the transformer packages/${name}/support/${transformer}): running every test`
        );
      }
      expect(logOf(output, "optioned")).toContain(
        "turbo trace: `transform` names packages/optioned/support/plugin.js, which the selection did not read from the configuration (the `transformers` option of the plugin can vouch for the transformer packages/optioned/support/transformer.js): running every test"
      );
      expect(logOf(output, "rooted")).not.toContain("running every test");
      expect(logOf(output, "condition")).not.toContain("running every test");
      expect(logOf(output, "directories")).toMatch(
        /turbo trace: jest finds modules in directories named support .*: running every test/
      );
      expect(logOf(output, "threshold")).toContain(
        "turbo trace: coverage is measured against a threshold, which fewer test files would change: running every test"
      );
    }
    if (vitestSees) {
      expect(logOf(output, "vsetup")).not.toContain("running every test");
      expect(logOf(output, "forwarded")).not.toContain("running every test");
      expect(logOf(output, "injected")).toContain(
        "holds code that imports ../src/b.mjs, which the selection does not follow: running every test"
      );
      if (coverageProvider) {
        expect(logOf(output, "vthreshold")).toContain(
          "turbo trace: coverage is measured against a threshold"
        );
      }
    }
    if (vitestVersion && !vitestSees) {
      expect(logOf(output, "tool")).toContain(
        "does not show a plugin its resolved configuration"
      );
    }
  });

  it("keeps every file with a setup file after --", () => {
    if (!jestVersion) {
      return;
    }
    const { output, ran, status } = run([
      "--filter=plain",
      "--",
      "--setupFilesAfterEnv",
      "./setup.js"
    ]);
    expect({ ran, status }).toEqual({ ran: { plain: every }, status: 0 });
    expect(output).toContain(
      "affected tests: plain#test runs 1 of 2 test files"
    );
    expect(logOf(output, "plain")).toContain(
      "turbo trace: jest resolved another `setupFilesAfterEnv` than packages/plain/jest.config.js alone gives: running every test"
    );
    // The same arguments without a difference for the tests.
    expect(run(["--filter=plain", "--", "--ci", "--silent"])).toMatchObject({
      ran: { plain: narrowed },
      status: 0
    });
  });

  it("fails a task whose run finds no test file by itself", () => {
    if (!jestVersion) {
      return;
    }
    // A pattern that matches no test file: jest fails, with the plugin too.
    const none = run(["--filter=plain", "--", "no-such-directory"]);
    expect(none.status).not.toBe(0);
    expect(none.ran).toEqual({});
    // A pattern that matches only a file the selection leaves out: that
    // is the plugin's doing, and the task passes.
    expect(run(["--filter=plain", "--", "b.test"])).toMatchObject({
      ran: {},
      status: 0
    });
  });

  it("runs every test for a change of a file that a computed value names", () => {
    if (!jestVersion) {
      return;
    }
    // The setup file of `listed`, which only the listing of its directory
    // names, and nothing else.
    git("stash", "--quiet");
    try {
      writeFileSync(
        join(repo, "packages/listed/support/setup.js"),
        "global.SETUP = false;\n"
      );
      const { ran, status } = run(["--filter=listed"]);
      expect({ ran, status }).toEqual({ ran: { listed: every }, status: 0 });
    } finally {
      git("checkout", "--quiet", ".");
      git("stash", "pop", "--quiet");
    }
  });
});
