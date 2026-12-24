// Compare Jest failures in the full and trace-selected suites for each edit.
// Run `node scripts/check-trace-jest.mjs [path-to-turbo]` after pnpm install.
// The default binary is target/debug/turbo. Only committed files are copied.
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync
} from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join, relative, resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const turbo = resolve(process.argv[2] ?? join(root, "target/debug/turbo"));
const rev = execFileSync("git", ["rev-parse", "HEAD"], {
  cwd: root,
  encoding: "utf8"
}).trim();
const scratch = realpathSync(mkdtempSync(join(tmpdir(), "trace-jest-")));
const dir = join(scratch, "repo");
const cases = {
  "turbo-utils": [
    ["src/convert-case.ts", "group.toUpperCase()", "group.toLowerCase()"],
    ["src/search-up.ts", "return lastCwd;", "return null;"],
    ["src/is-writeable.ts", "return false;", "return true;"],
    ["src/is-folder-empty.ts", '"LICENSE"', '"BROKEN"'],
    ["src/regular-file.ts", "merged.set(chunk, offset);", "merged.fill(0);"],
    ["src/turbo-json.ts", "disallowComments: false", "disallowComments: true"],
    ["__fixtures__/common/single-package/turbo.json", "UNORDERED", "MUTATED"],
    ["__tests__/convert-case.test.ts", "hello_world", "goodbye_world"]
  ],
  "turbo-ignore": [
    ["src/get-task.ts", 'return "build";', 'return "broken";'],
    ["src/check-commit.ts", "commitMessage.includes(commit)", "false"],
    ["src/get-comparison.ts", "ref: args.fallback,", 'ref: "broken",'],
    ["../turbo-test-utils/src/validate-logs.ts", "idx + 1", "idx + 2"]
  ]
};

function jest(cwd, files = []) {
  const result = spawnSync(
    join(cwd, "node_modules/.bin/jest"),
    [
      "--ci",
      "--runInBand",
      "--coverage=false",
      "--json",
      ...(files.length
        ? ["--runTestsByPath", ...files.map((f) => join(dir, f))]
        : [])
    ],
    {
      cwd,
      env: {
        ...process.env,
        GIT_DIR: join(scratch, "history", ".git"),
        GIT_WORK_TREE: dir
      },
      encoding: "utf8",
      maxBuffer: 16 * 1024 * 1024
    }
  );
  if (![0, 1].includes(result.status) || !result.stdout) {
    throw result.error ?? new Error(result.stderr);
  }
  const report = JSON.parse(result.stdout);
  assert.equal(report.numRuntimeErrorTestSuites, 0, result.stderr);
  assert.equal(result.status, Number(report.numFailedTests > 0), result.stderr);
  const suites = report.testResults.map((s) => relative(dir, s.name)).sort();
  const failures = report.testResults
    .flatMap((s) =>
      s.assertionResults
        .filter((t) => t.status === "failed")
        .map((t) => `${relative(dir, s.name)}: ${t.fullName}`)
    )
    .sort();
  assert.equal(failures.length, report.numFailedTests);
  return { suites, failures, count: report.numTotalTests };
}

function select(path, suites) {
  const data = JSON.parse(
    execFileSync(
      turbo,
      ["trace", "affected", "--for-runners", "--tests=jest", "--changed", path],
      {
        cwd: dir,
        env: {
          ...process.env,
          CI: undefined,
          TURBO_TELEMETRY_DISABLED: "1",
          TURBO_EXPERIMENTAL_TRACE: "1"
        },
        encoding: "utf8"
      }
    )
  );
  assert.equal(data.version, 1);
  return suites.filter(
    (file) =>
      data.runAll ||
      data.runWhole.some((prefix) => file.startsWith(prefix)) ||
      !data.unselected.includes(file)
  );
}

try {
  console.log(`Checking committed snapshot ${rev} with ${turbo}`);
  mkdirSync(dir);
  const archive = join(scratch, "repo.tar");
  execFileSync("git", ["archive", "--output", archive, rev], { cwd: root });
  execFileSync("tar", ["-xf", archive], { cwd: dir });
  rmSync(archive);
  // turbo-ignore reads the commit message. A real [skip ci] would change its behavior.
  const history = join(scratch, "history");
  execFileSync("git", ["init", "--quiet", history]);
  execFileSync(
    "git",
    [
      "-c",
      "user.name=Test",
      "-c",
      "user.email=test@example.com",
      "-c",
      "commit.gpgsign=false",
      "commit",
      "--quiet",
      "--allow-empty",
      "-m",
      "Test snapshot"
    ],
    { cwd: history }
  );
  // Workspace dependencies must point into the snapshot, not the original checkout.
  execFileSync(
    "pnpm",
    ["install", "--frozen-lockfile", "--offline", "--ignore-scripts"],
    {
      cwd: dir,
      stdio: ["ignore", "ignore", "inherit"]
    }
  );
  // Only run the analyzer. The disposable snapshot has no managed setup record.
  const jsonc = createRequire(join(dir, "packages/turbo-utils/package.json"))(
    "jsonc-parser"
  );
  const config = join(dir, "turbo.json");
  const settings = jsonc.parse(readFileSync(config, "utf8"), [], {
    allowTrailingComma: true
  });
  delete settings.futureFlags.experimentalSetup;
  delete settings.setup;
  writeFileSync(config, JSON.stringify(settings));
  let skipped = 0;
  let total = 0;
  let failures = 0;
  for (const [pkg, mutations] of Object.entries(cases)) {
    const cwd = join(dir, "packages", pkg);
    const baseline = jest(cwd);
    assert.deepEqual(baseline.failures, []);
    console.log(
      `${pkg}: ${baseline.count} tests, ${baseline.suites.length} files`
    );
    const before = skipped;
    for (const [file, from, to] of mutations) {
      const path = join(cwd, file);
      const original = readFileSync(path, "utf8");
      assert.equal(original.split(from).length, 2, `Stale mutation: ${file}`);
      writeFileSync(path, original.replace(from, to));
      const selected = select(relative(dir, path), baseline.suites);
      const full = jest(cwd);
      assert.deepEqual(full.suites, baseline.suites);
      assert.equal(full.count, baseline.count);
      assert(full.failures.length, `Mutation did not fail: ${file}`);
      console.log(
        `${file}: ${selected.length}/${full.suites.length} selected, failures: ${full.failures.length}`
      );
      assert(selected.length, `Nothing selected for ${file}`);
      const subset = jest(cwd, selected);
      assert.deepEqual(subset.suites, selected);
      assert.deepEqual(
        subset.failures,
        full.failures,
        `Missed or different failures for ${file}`
      );
      total += full.suites.length;
      failures += full.failures.length;
      skipped += full.suites.length - selected.length;
      writeFileSync(path, original);
    }
    assert(skipped > before, `${pkg}: no mutation narrowed the suite`);
  }
  console.log(
    `Reproduced all ${failures} failures; skipped ${skipped}/${total} file runs.`
  );
} finally {
  rmSync(scratch, { recursive: true, force: true });
}
