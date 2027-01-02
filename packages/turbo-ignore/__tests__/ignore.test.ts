import childProcess, {
  type ChildProcess,
  type ExecException
} from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spyConsole, spyExit, type SpyExit, mockEnv } from "@turbo/test-utils";
import {
  afterAll,
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { TurboIgnoreTelemetry, TelemetryConfig } from "@turbo/telemetry";
import { turboIgnore } from "../src/ignore";

type ExecFileSpy = jest.SpiedFunction<typeof childProcess.execFile>;

function expectBuild(mockExit: SpyExit) {
  expect(mockExit.exit).toHaveBeenCalledTimes(1);
  expect(mockExit.exit).toHaveBeenCalledWith(1);
}

function expectIgnore(mockExit: SpyExit) {
  expect(mockExit.exit).toHaveBeenCalledTimes(1);
  expect(mockExit.exit).toHaveBeenCalledWith(0);
}

function mockDryRun(
  spy: ExecFileSpy,
  outcome: { error: string } | { stdout: string | null }
) {
  spy.mockImplementation((_file, _args, _options, callback) => {
    if (!callback) {
      return {} as unknown as ChildProcess;
    }
    if ("error" in outcome) {
      return callback(
        { message: outcome.error } as unknown as ExecException,
        "stdout",
        "stderr"
      ) as unknown as ChildProcess;
    }
    return callback(
      null,
      outcome.stdout as unknown as string,
      "stderr"
    ) as unknown as ChildProcess;
  });
}

function setVercelEnv(opts: {
  sha?: string;
  branch?: string;
  message?: string;
}) {
  process.env.VERCEL = "1";
  if (opts.sha !== undefined) {
    process.env.VERCEL_GIT_PREVIOUS_SHA = opts.sha;
  }
  if (opts.branch !== undefined) {
    process.env.VERCEL_GIT_COMMIT_REF = opts.branch;
  }
  if (opts.message !== undefined) {
    process.env.VERCEL_GIT_COMMIT_MESSAGE = opts.message;
  }
}

function writeJson(filePath: string, data: Record<string, unknown>) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, JSON.stringify(data));
}

describe("turboIgnore()", () => {
  mockEnv();
  const mockExit = spyExit();
  const mockConsole = spyConsole();

  const telemetry = new TurboIgnoreTelemetry({
    api: "https://example.com",
    packageInfo: {
      name: "turbo-ignore",
      version: "1.0.0"
    },
    config: new TelemetryConfig({
      configPath: "test-config-path",
      config: {
        telemetry_enabled: false,
        telemetry_id: "telemetry-test-id",
        telemetry_salt: "telemetry-salt"
      }
    })
  });

  let fixtureRoot: string;
  let repoRoot: string;
  let appDir: string;
  let invalidAppDir: string;
  let missingAppDir: string;
  let noVersionHintsRoot: string;

  let execSyncSpy: jest.SpiedFunction<typeof childProcess.execSync>;
  let execFileSyncSpy: jest.SpiedFunction<typeof childProcess.execFileSync>;
  let execFileSpy: ExecFileSpy;

  function expectDryRun(opts: {
    filter: string;
    task?: string;
    turbo?: string;
    cwd?: string;
    maxBuffer?: number;
  }) {
    const execOptions =
      opts.maxBuffer !== undefined
        ? { cwd: opts.cwd ?? repoRoot, maxBuffer: opts.maxBuffer }
        : { cwd: opts.cwd ?? repoRoot };
    expect(execFileSpy).toHaveBeenCalledWith(
      "npx",
      [
        "-y",
        opts.turbo ?? "turbo@^2",
        "run",
        opts.task ?? "build",
        `--filter=${opts.filter}`,
        "--dry=json"
      ],
      execOptions,
      expect.any(Function)
    );
  }

  beforeAll(() => {
    fixtureRoot = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-ignore-test-"));
    repoRoot = path.join(fixtureRoot, "monorepo");
    appDir = path.join(repoRoot, "apps", "web");
    invalidAppDir = path.join(repoRoot, "apps", "invalid");
    missingAppDir = path.join(repoRoot, "apps", "missing");
    noVersionHintsRoot = path.join(fixtureRoot, "no-version-hints");

    fs.mkdirSync(missingAppDir, { recursive: true });
    writeJson(path.join(repoRoot, "package.json"), {
      name: "test-monorepo",
      private: true,
      devDependencies: {}
    });
    writeJson(path.join(repoRoot, "turbo.json"), { tasks: { build: {} } });
    writeJson(path.join(appDir, "package.json"), { name: "test-app" });
    writeJson(path.join(invalidAppDir, "package.json"), { version: "1.0.0" });
    writeJson(path.join(noVersionHintsRoot, "package.json"), {
      name: "test-app"
    });
    writeJson(path.join(noVersionHintsRoot, "turbo.json"), {});
  });

  beforeEach(() => {
    delete process.env.VERCEL;
    delete process.env.VERCEL_GIT_PREVIOUS_SHA;
    delete process.env.VERCEL_GIT_COMMIT_REF;
    delete process.env.VERCEL_GIT_COMMIT_MESSAGE;
    delete process.env.TURBO_FORCE;

    execSyncSpy = jest
      .spyOn(childProcess, "execSync")
      .mockReturnValue(Buffer.from("chore: regular commit\n"));
    execFileSyncSpy = jest
      .spyOn(childProcess, "execFileSync")
      .mockImplementation(() => {
        throw new Error("unexpected git execFileSync call");
      });
    execFileSpy = jest
      .spyOn(childProcess, "execFile")
      .mockImplementation(() => {
        throw new Error("unexpected npx execFile call");
      });
  });

  afterEach(() => {
    execSyncSpy.mockRestore();
    execFileSyncSpy.mockRestore();
    execFileSpy.mockRestore();
  });

  afterAll(() => {
    fs.rmSync(fixtureRoot, { recursive: true, force: true });
  });

  it("logs unknown error and allows build (exit 1) when exec fails", () => {
    mockDryRun(execFileSpy, { error: "error details" });

    turboIgnore("test-workspace", { directory: appDir, telemetry });

    expectDryRun({ filter: "test-workspace...[HEAD^]" });
    expect(mockConsole.error).toHaveBeenCalledWith(
      "≫  ",
      "UNKNOWN_ERROR: error details"
    );
    expectBuild(mockExit);
  });

  it.each<
    [string, boolean, string | undefined, boolean, string, string, string]
  >([
    [
      "missing package manager",
      false,
      undefined,
      false,
      "test-workspace...[HEAD^]",
      "run failed: We did not detect an in-use package manager for your project",
      'turbo-ignore could not complete - no package manager detected, please commit a lockfile, or set "devEngines.packageManager" in your root "package.json"'
    ],
    [
      "missing previous SHA on Vercel",
      true,
      undefined,
      true,
      "test-workspace...[too-far-back]",
      " ERROR  run failed: failed to resolve packages to run: commit too-far-back does not exist",
      "turbo-ignore could not complete - a ref or SHA is invalid. It could have been removed from the branch history via a force push, or this could be a shallow clone with insufficient history"
    ],
    [
      "unreachable fallback parent commit",
      false,
      "HEAD^",
      false,
      "test-workspace...[HEAD^]",
      "ERROR run failed: failed to resolve packages to run: commit HEAD^ does not exist",
      "turbo-ignore could not complete - parent commit does not exist or is unreachable"
    ]
  ])(
    "warns and allows build (exit 1) for known non-fatal turbo error (%s)",
    (
      _name,
      vercel,
      fallback,
      useTelemetry,
      expectedFilter,
      errorMessage,
      expectedWarning
    ) => {
      if (vercel) {
        setVercelEnv({
          sha: "too-far-back",
          branch: "my-branch",
          message: "feat: update"
        });
        execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
      }
      mockDryRun(execFileSpy, { error: errorMessage });

      turboIgnore("test-workspace", {
        directory: appDir,
        fallback,
        telemetry: useTelemetry ? telemetry : undefined
      });

      expectDryRun({ filter: expectedFilter });
      expect(mockConsole.warn).toHaveBeenCalledWith("≫  ", expectedWarning);
      expectBuild(mockExit);
    }
  );

  it("skips checks and allows build (exit 1) when no workspace can be found", () => {
    turboIgnore(undefined, { directory: missingAppDir });

    expect(mockConsole.error).toHaveBeenCalledWith(
      "≫  ",
      expect.stringContaining(
        " could not be found. turbo-ignore inferencing failed"
      )
    );
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("skips checks and allows build (exit 1) when workspace package.json has no name", () => {
    turboIgnore(undefined, { directory: invalidAppDir });

    expect(mockConsole.error).toHaveBeenCalledWith(
      "≫  ",
      expect.stringContaining(' is missing the "name" field (required).')
    );
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("skips checks and allows build (exit 1) when no monorepo root can be found", () => {
    turboIgnore(undefined, { directory: path.parse(process.cwd()).root });

    expect(mockConsole.error).toHaveBeenCalledWith(
      "≫  ",
      "Monorepo root not found. turbo-ignore inferencing failed"
    );
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("skips checks and allows build (exit 1) when TURBO_FORCE is set", () => {
    process.env.TURBO_FORCE = "true";

    turboIgnore(undefined, { directory: appDir });

    expect(mockConsole.warn).toHaveBeenCalledWith(
      "≫  ",
      expect.stringContaining('Use "turbo query affected" instead.')
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "`TURBO_FORCE` detected"
    );
    expect(execSyncSpy).not.toHaveBeenCalled();
    expect(execFileSyncSpy).not.toHaveBeenCalled();
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("allows build (exit 1) on Vercel when previous SHA is missing and no fallback is set", () => {
    setVercelEnv({ sha: "", branch: "my-branch", message: "feat: update" });

    turboIgnore("test-app", { directory: appDir });

    expect(mockConsole.warn).toHaveBeenCalledWith(
      "≫  ",
      expect.stringContaining("Vercel's built-in project skipping")
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      'No previous deployments found for "test-app" on branch "my-branch"'
    );
    expect(execSyncSpy).not.toHaveBeenCalled();
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("allows build (exit 1) on Vercel when previous SHA is unreachable and no fallback is set", () => {
    setVercelEnv({
      sha: "missing-sha",
      branch: "my-branch",
      message: "feat: update"
    });
    execFileSyncSpy.mockImplementation(() => {
      throw new Error("fatal: Not a valid object name missing-sha");
    });

    turboIgnore("test-app", { directory: appDir });

    expect(execFileSyncSpy).toHaveBeenCalledWith(
      "git",
      ["cat-file", "-t", "missing-sha"],
      { stdio: "ignore" }
    );
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("skips build (exit 0) for previousDeploy comparison with no affected packages", () => {
    setVercelEnv({
      sha: "last-deployed-sha",
      branch: "my-branch",
      message: "feat: unrelated change"
    });
    execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
    mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

    turboIgnore(undefined, { directory: appDir, telemetry });

    expect(execFileSyncSpy).toHaveBeenCalledWith(
      "git",
      ["cat-file", "-t", "last-deployed-sha"],
      { stdio: "ignore" }
    );
    expectDryRun({ filter: "test-app...[last-deployed-sha]" });
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "This project and its dependencies are not affected"
    );
    expectIgnore(mockExit);
  });

  it.each<[string, string[], string]>([
    [
      "workspace itself changed",
      ["test-app"],
      'This commit affects "test-app"'
    ],
    [
      "workspace and one dependency changed",
      ["test-app", "ui"],
      'This commit affects "test-app" and 1 dependency (ui)'
    ],
    [
      "workspace and multiple dependencies changed",
      ["test-app", "ui", "tsconfig"],
      'This commit affects "test-app" and 2 dependencies (ui, tsconfig)'
    ]
  ])("allows build (exit 1) when %s", (_name, packages, expectedLog) => {
    setVercelEnv({
      sha: "last-deployed-sha",
      branch: "my-branch",
      message: "feat: update"
    });
    execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
    mockDryRun(execFileSpy, {
      stdout: JSON.stringify({ packages, tasks: [] })
    });

    turboIgnore(undefined, { directory: appDir });

    expectDryRun({ filter: "test-app...[last-deployed-sha]" });
    expect(mockConsole.log).toHaveBeenCalledWith("≫  ", expectedLog);
    expectBuild(mockExit);
  });

  it("allows build (exit 1) using fallback when previousDeploy SHA is unreachable", () => {
    setVercelEnv({
      sha: "last-deployed-sha",
      branch: "my-branch",
      message: "feat: update"
    });
    execFileSyncSpy.mockImplementation(() => {
      throw new Error("fatal: Not a valid object name last-deployed-sha");
    });
    mockDryRun(execFileSpy, {
      stdout: '{"packages":["test-app"],"tasks":[]}'
    });

    turboIgnore(undefined, {
      task: "workspace#build",
      fallback: "HEAD^2",
      directory: appDir
    });

    expect(execFileSyncSpy).toHaveBeenCalledWith(
      "git",
      ["cat-file", "-t", "last-deployed-sha"],
      { stdio: "ignore" }
    );
    expectDryRun({
      task: "workspace#build",
      filter: "test-app...[HEAD^2]"
    });
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      'Analyzing results of `npx -y turbo@^2 run "workspace#build" --filter="test-app...[HEAD^2]" --dry=json`'
    );
    expectBuild(mockExit);
  });

  it.each<[string, string | null]>([
    ["invalid JSON stdout", "stdout"],
    ["null stdout", null]
  ])("logs parse error and allows build (exit 1) on %s", (_name, stdout) => {
    mockDryRun(execFileSpy, { stdout });

    turboIgnore(undefined, { directory: appDir });

    expectDryRun({ filter: "test-app...[HEAD^]" });
    expect(mockConsole.error).toHaveBeenCalledWith(
      "≫  ",
      'Failed to parse JSON output from `npx -y turbo@^2 run build --filter="test-app...[HEAD^]" --dry=json`.'
    );
    expectBuild(mockExit);
  });

  it("skips build (exit 0) without invoking turbo for a skip commit override", () => {
    setVercelEnv({ message: "[vercel skip]" });

    turboIgnore(undefined, { directory: appDir });

    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "Found commit message: [vercel skip]"
    );
    expect(execSyncSpy).not.toHaveBeenCalled();
    expect(execFileSyncSpy).not.toHaveBeenCalled();
    expect(execFileSpy).not.toHaveBeenCalled();
    expectIgnore(mockExit);
  });

  it("allows build (exit 1) without invoking turbo for a deploy commit override", () => {
    setVercelEnv({ message: "[vercel deploy]" });

    turboIgnore(undefined, { directory: appDir });

    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "Found commit message: [vercel deploy]"
    );
    expect(execSyncSpy).not.toHaveBeenCalled();
    expect(execFileSyncSpy).not.toHaveBeenCalled();
    expect(execFileSpy).not.toHaveBeenCalled();
    expectBuild(mockExit);
  });

  it("runs dry-run comparison when commit message has conflicting overrides", () => {
    setVercelEnv({
      sha: "last-deployed-sha",
      branch: "my-branch",
      message: "[vercel deploy] [vercel skip]"
    });
    execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
    mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

    turboIgnore(undefined, { directory: appDir });

    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "Conflicting commit messages found: [vercel deploy] and [vercel skip]"
    );
    expectDryRun({ filter: "test-app...[last-deployed-sha]" });
    expectIgnore(mockExit);
  });

  it("falls back to process.cwd when --directory does not exist", () => {
    const cwdSpy = jest.spyOn(process, "cwd").mockReturnValue(appDir);
    mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

    try {
      const nonexistentDir = path.join(fixtureRoot, "does-not-exist");
      turboIgnore(undefined, { directory: nonexistentDir });

      expect(mockConsole.warn).toHaveBeenCalledWith(
        "≫  ",
        `Directory "${nonexistentDir}" does not exist, using current directory`
      );
      expectDryRun({ filter: "test-app...[HEAD^]" });
      expectIgnore(mockExit);
    } finally {
      cwdSpy.mockRestore();
    }
  });

  it("uses process.cwd when --directory is omitted", () => {
    const cwdSpy = jest.spyOn(process, "cwd").mockReturnValue(appDir);
    mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

    try {
      turboIgnore("explicit-workspace", {});

      expectDryRun({ filter: "explicit-workspace...[HEAD^]" });
      expectIgnore(mockExit);
    } finally {
      cwdSpy.mockRestore();
    }
  });

  it("forwards maxBuffer and passes unquoted task argument to execFile", () => {
    mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

    turboIgnore(undefined, {
      directory: appDir,
      task: "workspace#build",
      maxBuffer: 1024
    });

    expectDryRun({
      task: "workspace#build",
      filter: "test-app...[HEAD^]",
      maxBuffer: 1024
    });
    expectIgnore(mockExit);
  });

  it("allows build (exit 1) for single-package repos where dry-run omits packages", () => {
    mockDryRun(execFileSpy, { stdout: '{"tasks":[]}' });

    turboIgnore(undefined, { directory: appDir });

    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "Detected single package repo"
    );
    expectBuild(mockExit);
  });

  it("defaults to unversioned turbo when no version hints exist", () => {
    mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

    turboIgnore(undefined, { directory: noVersionHintsRoot });

    expectDryRun({
      turbo: "turbo",
      filter: "test-app...[HEAD^]",
      cwd: noVersionHintsRoot
    });
    expectIgnore(mockExit);
  });
});
