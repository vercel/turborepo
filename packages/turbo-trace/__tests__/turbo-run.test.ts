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
  // Starts vitest, with options of its own that vitest never sees.
  "vitest-tool": `${spawn}const own = process.argv.slice(2).filter((word) => word.startsWith('--type=') || word === '--service' || word === 'run');\nif (own.length === 0) { process.exit(2); }\nprocess.exit(spawnSync('vitest', ['run'], ${exit}`
};

const jestConfig = (more = "") =>
  `const { withTurboTrace } = require('@turbo/trace/jest');\nmodule.exports = withTurboTrace({ testEnvironment: 'node', testMatch: ['<rootDir>/test/**/*.test.js']${more} });\n`;
const vitestConfig =
  "import { turboTrace } from '@turbo/trace/vitest';\nexport default { plugins: [turboTrace()], test: { include: ['test/**/*.test.mjs'] } };\n";

interface Package {
  script: string;
  runner: "jest" | "vitest";
  files?: Record<string, string>;
}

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
  tool: { script: "vitest-tool --type=unit --service run", runner: "vitest" }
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
      "node_modules/tools": { resolved: "packages/tools", link: true },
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
    write(".gitignore", "node_modules/\n.turbo\nran\ncoverage/\n");
    write(
      "packages/tools/package.json",
      JSON.stringify({
        name: "tools",
        version: "1.0.0",
        private: true,
        bin: (lock["packages/tools"] as { bin: unknown }).bin
      })
    );
    write("packages/tools/bin/pre.js", "process.env.PRELOADED = '1';\n");
    // An installed package: `node_modules` is no part of the repository.
    write("node_modules/observe/register.js", "process.env.OBSERVED = '1';\n");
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
    for (const [name, { script, runner, files }] of present) {
      const dir = `packages/${name}`;
      const manifest = {
        name,
        version: "1.0.0",
        private: true,
        scripts: { test: script },
        devDependencies: { "@turbo/trace": "1.0.0", tools: "*" }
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
          write(`${dir}/jest.config.js`, jestConfig());
          write(
            `${dir}/src/${unit}.js`,
            `exports.${unit} = function ${unit}(x) {\n  return x + 1;\n};\n`
          );
          write(
            `${dir}/test/${unit}.test.js`,
            `const { ${unit} } = require('../src/${unit}');\ntest('${unit}', () => {\n  require('node:fs').appendFileSync(require('node:path').join(__dirname, '../../../ran'), __filename + '\\n');\n  expect(${unit}(1)).toBe(2);\n});\n`
          );
        } else {
          write(`${dir}/vitest.config.mjs`, vitestConfig);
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
    // The change: the code of `a` in every package.
    for (const [name, { runner }] of present) {
      const file = join(
        repo,
        `packages/${name}/src/a.${runner === "jest" ? "js" : "mjs"}`
      );
      writeFileSync(
        file,
        readFileSync(file, "utf8").replace("return x + 1", "return 1 + x")
      );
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
      // installed package.
      preload: every,
      observed: narrowed,
      // A binary with options of its own around the run of the selection.
      tool: vitestSees ? narrowed : every
    };
    expect(ran).toEqual(
      Object.fromEntries(present.map(([name]) => [name, expected[name]]))
    );
    // `turbo run` hands every one of them a document.
    for (const [name] of present) {
      expect(output).toContain(
        `affected tests: ${name}#test runs 1 of 2 test files`
      );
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
});
