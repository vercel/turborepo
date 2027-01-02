import assert from "node:assert/strict";
import test, { after, describe } from "node:test";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

import {
  LSP_PROBE_TIMEOUT_MS,
  findExecutableInDirectory,
  findExecutableOnPath,
  findInstalledTurboLsp,
  findLocalTurbo,
  findTurbo,
  probeInternalLsp,
  resolveTurboPath,
  resolveWindowsTurboShim
} from "./turbo-discovery";

// These tests spawn real child processes as fake turbo binaries, which
// requires a POSIX shell. The path helpers are covered platform-agnostically.
const cannotSpawn = process.platform === "win32";
const SLEEP_BIN = findExecutableOnPath("sleep") ?? "sleep";

interface RecordedInvocation {
  cwd: string;
  argv: string[];
}

function shellQuote(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`;
}

function makeFakeTurbo(
  dir: string,
  behavior: {
    name?: string;
    output?: string;
    stderr?: string;
    exitCode?: number;
    sleepSeconds?: number;
    logFile?: string;
  }
): string {
  fs.mkdirSync(dir, { recursive: true });
  const turboPath = path.join(dir, behavior.name ?? "turbo");
  const lines = ["#!/bin/sh"];
  if (behavior.logFile) {
    lines.push(
      `{ printf 'CWD=%s\\n' "$(pwd)"; for arg in "$@"; do printf 'ARG=%s\\n' "$arg"; done; printf 'END\\n'; } >> ${shellQuote(behavior.logFile)}`
    );
  }
  if (behavior.sleepSeconds) {
    lines.push(`${shellQuote(SLEEP_BIN)} ${behavior.sleepSeconds}`);
  }
  if (behavior.output !== undefined) {
    lines.push(`printf '%s' ${shellQuote(behavior.output)}`);
  }
  if (behavior.stderr !== undefined) {
    lines.push(`printf '%s' ${shellQuote(behavior.stderr)} >&2`);
  }
  if (behavior.exitCode !== undefined) {
    lines.push(`exit ${behavior.exitCode}`);
  }
  fs.writeFileSync(turboPath, `${lines.join("\n")}\n`, { mode: 0o755 });
  return turboPath;
}

function readInvocations(logFile: string): RecordedInvocation[] {
  if (!fs.existsSync(logFile)) {
    return [];
  }
  const records: RecordedInvocation[] = [];
  let current: RecordedInvocation | undefined;
  for (const line of fs.readFileSync(logFile, "utf8").split("\n")) {
    if (line.startsWith("CWD=")) {
      current = { cwd: line.slice(4), argv: [] };
    } else if (line.startsWith("ARG=") && current) {
      current.argv.push(line.slice(4));
    } else if (line === "END" && current) {
      records.push(current);
      current = undefined;
    }
  }
  return records;
}

const restoredPathTests = new WeakSet<object>();

function withIsolatedPath(
  t: { after: (fn: () => void) => void },
  entries: string[]
) {
  if (!restoredPathTests.has(t)) {
    const originalPath = process.env.PATH;
    restoredPathTests.add(t);
    t.after(() => {
      if (originalPath === undefined) {
        delete process.env.PATH;
      } else {
        process.env.PATH = originalPath;
      }
    });
  }
  process.env.PATH = entries.join(path.delimiter);
}

const createdTempDirs: string[] = [];
after(() => {
  for (const dir of createdTempDirs) {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function tmpdir() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-discovery-test-"));
  createdTempDirs.push(dir);
  return dir;
}

const noopLog = () => {};

function writeFile(filePath: string, contents = "") {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, contents);
  return filePath;
}

function makeWindowsTurboInstall(
  nodeModules: string,
  binaryPackages: Array<string>
) {
  writeFile(path.join(nodeModules, "turbo", "package.json"), "{}");
  for (const binaryPackage of binaryPackages) {
    writeFile(path.join(nodeModules, binaryPackage, "package.json"), "{}");
    writeFile(path.join(nodeModules, binaryPackage, "bin", "turbo.exe"));
  }
  return writeFile(path.join(nodeModules, ".bin", "turbo.cmd"));
}

const win32arm64 = { platform: "win32", arch: "arm64" } as const;
const win32x64 = { platform: "win32", arch: "x64" } as const;

test("findExecutableInDirectory finds plain executables only", () => {
  const dir = tmpdir();
  assert.equal(findExecutableInDirectory(dir, "turbo"), undefined);
  const turboPath = path.join(dir, "turbo");
  fs.writeFileSync(turboPath, "#!/bin/sh\n");
  assert.equal(findExecutableInDirectory(dir, "turbo"), turboPath);
  const dirOnly = tmpdir();
  fs.mkdirSync(path.join(dirOnly, "turbo"));
  assert.equal(findExecutableInDirectory(dirOnly, "turbo"), undefined);
});

test("resolveTurboPath resolves absolute, workspace-relative, directory, and missing paths", () => {
  const workspace = tmpdir();
  const toolsDir = path.join(workspace, "tools", "bin");
  const turboPath = writeFile(path.join(toolsDir, "turbo"), "#!/bin/sh\n");
  const messages: string[] = [];
  const log = (message: string) => messages.push(message);

  assert.equal(resolveTurboPath(turboPath, undefined, log), turboPath);
  assert.equal(resolveTurboPath(toolsDir, undefined, log), turboPath);
  assert.equal(
    resolveTurboPath("./tools/bin/turbo", workspace, log),
    turboPath
  );
  assert.equal(resolveTurboPath("./tools/bin", workspace, log), turboPath);
  assert.equal(resolveTurboPath("./tools/missing", workspace, log), undefined);
  assert.ok(
    messages.some((msg) => msg.includes("./tools/missing")),
    "missing path should be logged"
  );
  assert.equal(resolveTurboPath(undefined, workspace, log), undefined);
});

test("resolveWindowsTurboShim maps node_modules/.bin shims to the native binary", () => {
  const nodeModules = path.join(tmpdir(), "node_modules");
  const shim = makeWindowsTurboInstall(nodeModules, [
    "@turbo/windows-64",
    "@turbo/windows-arm64"
  ]);
  const binary = (name: string) =>
    fs.realpathSync(path.join(nodeModules, name, "bin", "turbo.exe"));

  assert.equal(
    resolveWindowsTurboShim(shim, win32arm64),
    binary("@turbo/windows-arm64")
  );
  assert.equal(
    resolveWindowsTurboShim(shim, win32x64),
    binary("@turbo/windows-64")
  );
  for (const sibling of ["turbo.ps1", "turbo"]) {
    const other = writeFile(path.join(nodeModules, ".bin", sibling));
    assert.equal(
      resolveWindowsTurboShim(other, win32x64),
      binary("@turbo/windows-64")
    );
  }
});

test("resolveWindowsTurboShim follows pnpm links, npm global installs, and legacy names", () => {
  const workspace = tmpdir();
  const store = path.join(workspace, "node_modules", ".pnpm", "turbo@2.0.0");
  makeWindowsTurboInstall(path.join(store, "node_modules"), [
    "@turbo/windows-64"
  ]);
  fs.symlinkSync(
    path.join(store, "node_modules", "turbo"),
    path.join(workspace, "node_modules", "turbo"),
    "junction"
  );
  const pnpmShim = writeFile(
    path.join(workspace, "node_modules", ".bin", "turbo.cmd")
  );
  assert.equal(
    resolveWindowsTurboShim(pnpmShim, win32x64),
    fs.realpathSync(
      path.join(
        store,
        "node_modules",
        "@turbo",
        "windows-64",
        "bin",
        "turbo.exe"
      )
    )
  );

  const prefix = tmpdir();
  const globalTurbo = path.join(prefix, "node_modules", "turbo");
  writeFile(path.join(globalTurbo, "package.json"), "{}");
  const nestedBinary = writeFile(
    path.join(
      globalTurbo,
      "node_modules",
      "@turbo",
      "windows-64",
      "bin",
      "turbo.exe"
    )
  );
  const globalShim = writeFile(path.join(prefix, "turbo.cmd"));
  assert.equal(
    resolveWindowsTurboShim(globalShim, win32x64),
    fs.realpathSync(nestedBinary)
  );

  const legacy = path.join(tmpdir(), "node_modules");
  const legacyShim = makeWindowsTurboInstall(legacy, ["turbo-windows-64"]);
  assert.equal(
    resolveWindowsTurboShim(legacyShim, win32arm64),
    fs.realpathSync(path.join(legacy, "turbo-windows-64", "bin", "turbo.exe"))
  );
});

test("resolveWindowsTurboShim leaves other paths unchanged", () => {
  const nodeModules = path.join(tmpdir(), "node_modules");
  const shim = makeWindowsTurboInstall(nodeModules, ["@turbo/windows-64"]);
  assert.equal(
    resolveWindowsTurboShim(shim, { platform: "linux", arch: "x64" }),
    shim
  );
  const exe = path.join(
    nodeModules,
    "@turbo",
    "windows-64",
    "bin",
    "turbo.exe"
  );
  assert.equal(resolveWindowsTurboShim(exe, win32x64), exe);
  assert.equal(
    resolveWindowsTurboShim(shim, { platform: "win32", arch: "ia32" }),
    shim
  );
  const stray = writeFile(path.join(tmpdir(), "bin", "turbo.cmd"));
  assert.equal(resolveWindowsTurboShim(stray, win32x64), stray);
});

test(
  "findInstalledTurboLsp probes the native binary behind a Windows .cmd shim",
  { skip: process.platform !== "win32" },
  async () => {
    // Node will not spawn the .cmd shim without a shell (spawn EINVAL), so
    // the probe must run the binary behind it. Stand in for turbo.exe with a
    // link to node.exe that runs `__internal_lsp` from the workspace root.
    const workspace = tmpdir();
    const nodeModules = path.join(workspace, "node_modules");
    const binaryPackage =
      process.arch === "arm64" ? "@turbo/windows-arm64" : "@turbo/windows-64";
    makeWindowsTurboInstall(nodeModules, []);
    const turboExe = path.join(nodeModules, binaryPackage, "bin", "turbo.exe");
    fs.mkdirSync(path.dirname(turboExe), { recursive: true });
    try {
      fs.linkSync(process.execPath, turboExe);
    } catch {
      fs.copyFileSync(process.execPath, turboExe);
    }
    writeFile(
      path.join(workspace, "__internal_lsp"),
      'process.stdout.write("turbo-lsp");'
    );

    const found = await findInstalledTurboLsp({
      workspaceRoot: workspace,
      log: noopLog
    });
    assert.equal(found, fs.realpathSync(turboExe));
  }
);

test(
  "probeInternalLsp passes __internal_lsp --probe argv and workspace cwd",
  { skip: cannotSpawn },
  async () => {
    const dir = tmpdir();
    const workspace = tmpdir();
    const logFile = path.join(dir, "probe.log");
    const turboPath = makeFakeTurbo(dir, {
      output: "turbo-lsp",
      logFile
    });

    const probe = await probeInternalLsp(turboPath, { cwd: workspace });
    assert.deepEqual(probe, { supported: true });
    assert.deepEqual(readInvocations(logFile), [
      {
        cwd: fs.realpathSync(workspace),
        argv: ["__internal_lsp", "--probe"]
      }
    ]);
  }
);

test(
  "probeInternalLsp rejects unexpected, empty, and failing probe outputs",
  { skip: cannotSpawn },
  async () => {
    const dir = tmpdir();
    const unexpected = makeFakeTurbo(path.join(dir, "unexpected"), {
      output: "turbo something-else"
    });
    const empty = makeFakeTurbo(path.join(dir, "empty"), {
      output: ""
    });
    const stderrFail = makeFakeTurbo(path.join(dir, "stderr-fail"), {
      stderr: "unknown command __internal_lsp\n",
      exitCode: 2
    });
    const stdoutFail = makeFakeTurbo(path.join(dir, "stdout-fail"), {
      output: "legacy turbo help\n",
      exitCode: 1
    });

    assert.deepEqual(await probeInternalLsp(unexpected, {}), {
      supported: false,
      reason: "unexpected probe output: turbo something-else"
    });
    assert.deepEqual(await probeInternalLsp(empty, {}), {
      supported: false,
      reason: "empty probe output"
    });
    assert.deepEqual(await probeInternalLsp(stderrFail, {}), {
      supported: false,
      reason: "unknown command __internal_lsp"
    });
    assert.deepEqual(await probeInternalLsp(stdoutFail, {}), {
      supported: false,
      reason: "probe command failed with stdout: legacy turbo help"
    });
  }
);

test(
  "findInstalledTurboLsp prefers configured path and passes workspace cwd",
  { skip: cannotSpawn },
  async (t) => {
    const dir = tmpdir();
    const workspace = tmpdir();
    const configuredLog = path.join(dir, "configured.log");
    const workspaceLog = path.join(dir, "workspace.log");
    const pathLog = path.join(dir, "path.log");

    const configured = makeFakeTurbo(path.join(dir, "configured"), {
      output: "turbo-lsp",
      logFile: configuredLog
    });
    makeFakeTurbo(path.join(workspace, "node_modules", ".bin"), {
      output: "turbo-lsp",
      logFile: workspaceLog
    });
    const pathBinDir = path.join(dir, "path-bin");
    makeFakeTurbo(pathBinDir, {
      output: "turbo-lsp",
      logFile: pathLog
    });
    withIsolatedPath(t, [pathBinDir]);

    const found = await findInstalledTurboLsp({
      workspaceRoot: workspace,
      configuredTurboPath: configured,
      log: noopLog
    });

    assert.equal(found, configured);
    assert.deepEqual(readInvocations(configuredLog), [
      {
        cwd: fs.realpathSync(workspace),
        argv: ["__internal_lsp", "--probe"]
      }
    ]);
    assert.deepEqual(readInvocations(workspaceLog), []);
    assert.deepEqual(readInvocations(pathLog), []);
  }
);

test(
  "findInstalledTurboLsp deduplicates rejected symlinked candidates and falls back to PATH",
  { skip: cannotSpawn },
  async (t) => {
    const dir = tmpdir();
    const workspace = tmpdir();
    const rejectedLog = path.join(dir, "rejected.log");
    const pathLog = path.join(dir, "path.log");

    const rejected = makeFakeTurbo(path.join(dir, "old-turbo"), {
      output: "legacy-turbo",
      logFile: rejectedLog
    });
    const workspaceBinDir = path.join(workspace, "node_modules", ".bin");
    fs.mkdirSync(workspaceBinDir, { recursive: true });
    fs.symlinkSync(rejected, path.join(workspaceBinDir, "turbo"));

    const pathBinDir = path.join(dir, "path-bin");
    const pathTurbo = makeFakeTurbo(pathBinDir, {
      output: "turbo-lsp",
      logFile: pathLog
    });
    withIsolatedPath(t, [pathBinDir]);

    const found = await findInstalledTurboLsp({
      workspaceRoot: workspace,
      configuredTurboPath: rejected,
      log: noopLog
    });

    assert.equal(found, pathTurbo);
    assert.equal(
      readInvocations(rejectedLog).length,
      1,
      "symlinked duplicate candidate should only be probed once"
    );
    assert.deepEqual(readInvocations(pathLog), [
      {
        cwd: fs.realpathSync(workspace),
        argv: ["__internal_lsp", "--probe"]
      }
    ]);
  }
);

test(
  "findInstalledTurboLsp returns undefined and stops probing when aborted",
  { skip: cannotSpawn },
  async (t) => {
    const dir = tmpdir();
    const hanging = makeFakeTurbo(path.join(dir, "hang"), {
      sleepSeconds: 30
    });
    withIsolatedPath(t, []);

    const abort = new AbortController();
    const promise = findInstalledTurboLsp({
      configuredTurboPath: hanging,
      signal: abort.signal,
      log: noopLog
    });
    abort.abort();
    const result = await promise.catch((err: unknown) => err);
    assert.ok(
      result === undefined ||
        (result instanceof Error && result.name === "AbortError"),
      `expected undefined or AbortError, got ${String(result)}`
    );
  }
);

test(
  "findLocalTurbo returns workspace node_modules/.bin/turbo without invoking package managers",
  { skip: cannotSpawn },
  async (t) => {
    const workspace = tmpdir();
    const pmDir = tmpdir();
    const pmLog = path.join(pmDir, "npm.log");
    const localTurbo = makeFakeTurbo(
      path.join(workspace, "node_modules", ".bin"),
      { output: "local" }
    );
    makeFakeTurbo(pmDir, {
      name: "npm",
      output: "{}",
      logFile: pmLog
    });
    withIsolatedPath(t, [pmDir]);

    const found = await findLocalTurbo({
      workspaceRoot: workspace,
      log: noopLog
    });

    assert.equal(found, localTurbo);
    assert.deepEqual(readInvocations(pmLog), []);
  }
);

test(
  "findLocalTurbo falls back through package managers with workspace cwd and exact argv",
  { skip: cannotSpawn },
  async (t) => {
    const cases = [
      {
        manager: "npm",
        expectedArgv: ["ls", "turbo", "--json"],
        setup: (workspace: string) => {
          const target = writeFile(
            path.join(workspace, "node_modules", "turbo", "bin", "turbo"),
            "#!/bin/sh\n"
          );
          return {
            output: JSON.stringify({
              dependencies: { turbo: { resolved: "file:turbo" } }
            }),
            expectedPath: target
          };
        }
      },
      {
        manager: "yarn",
        expectedArgv: ["bin", "turbo"],
        setup: (workspace: string) => {
          const target = writeFile(
            path.join(workspace, "vendor", "turbo"),
            "#!/bin/sh\n"
          );
          return {
            output: "./vendor/turbo\n",
            expectedPath: target
          };
        }
      },
      {
        manager: "pnpm",
        expectedArgv: ["bin"],
        setup: (workspace: string) => {
          const binDir = path.join(workspace, "custom-pnpm-bin");
          const target = writeFile(path.join(binDir, "turbo"), "#!/bin/sh\n");
          return {
            output: `${binDir}\n`,
            expectedPath: target
          };
        }
      },
      {
        manager: "bun",
        expectedArgv: ["pm", "bin"],
        setup: (workspace: string) => {
          const binDir = path.join(workspace, "custom-bun-bin");
          const target = writeFile(path.join(binDir, "turbo"), "#!/bin/sh\n");
          return {
            output: `${binDir}\n`,
            expectedPath: target
          };
        }
      }
    ];

    for (const entry of cases) {
      const workspace = tmpdir();
      const pmDir = tmpdir();
      const pmLog = path.join(pmDir, `${entry.manager}.log`);
      const { output, expectedPath } = entry.setup(workspace);
      makeFakeTurbo(pmDir, {
        name: entry.manager,
        output,
        logFile: pmLog
      });
      withIsolatedPath(t, [pmDir]);

      const found = await findLocalTurbo({
        workspaceRoot: workspace,
        log: noopLog
      });

      assert.equal(found, expectedPath, `${entry.manager} resolved path`);
      assert.deepEqual(readInvocations(pmLog), [
        {
          cwd: fs.realpathSync(workspace),
          argv: entry.expectedArgv
        }
      ]);
    }
  }
);

test(
  "findTurbo prefers PATH over workspace local turbo and falls back when PATH has none",
  { skip: cannotSpawn },
  async (t) => {
    const workspace = tmpdir();
    const pathBinDir = tmpdir();
    const localTurbo = makeFakeTurbo(
      path.join(workspace, "node_modules", ".bin"),
      { output: "local" }
    );
    const globalTurbo = makeFakeTurbo(pathBinDir, { output: "global" });

    withIsolatedPath(t, [pathBinDir]);
    assert.equal(
      await findTurbo({ workspaceRoot: workspace, log: noopLog }),
      globalTurbo
    );

    withIsolatedPath(t, []);
    assert.equal(
      await findTurbo({ workspaceRoot: workspace, log: noopLog }),
      localTurbo
    );
  }
);

describe("probe timeouts", { concurrency: true }, () => {
  test(
    "probeInternalLsp times out on a hanging binary instead of blocking",
    { skip: cannotSpawn },
    async () => {
      const dir = tmpdir();
      const turboPath = makeFakeTurbo(dir, { sleepSeconds: 30 });
      const start = Date.now();
      const probe = await probeInternalLsp(turboPath, {});
      const elapsed = Date.now() - start;

      assert.equal(probe.supported, false);
      assert.ok(
        elapsed < 10_000,
        `probe should have been killed by its timeout, took ${elapsed}ms`
      );
    }
  );

  test(
    "findInstalledTurboLsp falls back to workspace binary after a configured binary times out",
    { skip: cannotSpawn },
    async () => {
      const dir = tmpdir();
      const workspace = tmpdir();
      const logFile = path.join(dir, "probes.log");
      const hanging = makeFakeTurbo(path.join(dir, "hang"), {
        sleepSeconds: 30,
        logFile
      });
      const binDir = path.join(workspace, "node_modules", ".bin");
      fs.mkdirSync(binDir, { recursive: true });
      const supported = makeFakeTurbo(path.join(dir, "supported"), {
        output: "turbo-lsp",
        logFile
      });
      const workspaceTurbo = path.join(binDir, "turbo");
      fs.symlinkSync(supported, workspaceTurbo);

      const start = Date.now();
      const found = await findInstalledTurboLsp({
        workspaceRoot: workspace,
        configuredTurboPath: hanging,
        log: noopLog
      });
      const elapsed = Date.now() - start;

      assert.equal(found, workspaceTurbo);
      assert.ok(elapsed < 10_000, `took ${elapsed}ms`);
      assert.equal(readInvocations(logFile).length, 2);
      assert.ok(LSP_PROBE_TIMEOUT_MS <= 1000);
    }
  );
});
