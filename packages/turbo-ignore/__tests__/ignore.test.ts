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

function expectExit(mockExit: SpyExit, code: 0 | 1) {
  expect(mockExit.exit).toHaveBeenCalledTimes(1);
  expect(mockExit.exit).toHaveBeenCalledWith(code);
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

describe("turboIgnore()", () => {
  mockEnv();
  const mockExit = spyExit();
  const mockConsole = spyConsole();

  let fixtureRoot: string;
  let repoRoot: string;
  let appDir: string;
  let invalidAppDir: string;
  let missingAppDir: string;
  let noVersionHintsRoot: string;

  let execSyncSpy: jest.SpiedFunction<typeof childProcess.execSync>;
  let execFileSyncSpy: jest.SpiedFunction<typeof childProcess.execFileSync>;
  let execFileSpy: ExecFileSpy;

  const telemetry = new TurboIgnoreTelemetry({
    api: "https://example.com",
    packageInfo: { name: "turbo-ignore", version: "1.0.0" },
    config: new TelemetryConfig({
      configPath: "test-config-path",
      config: {
        telemetry_enabled: false,
        telemetry_id: "telemetry-test-id",
        telemetry_salt: "telemetry-salt"
      }
    })
  });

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

    for (const dir of [
      appDir,
      invalidAppDir,
      missingAppDir,
      noVersionHintsRoot
    ]) {
      fs.mkdirSync(dir, { recursive: true });
    }

    fs.writeFileSync(
      path.join(repoRoot, "package.json"),
      JSON.stringify({
        name: "test-monorepo",
        private: true,
        devDependencies: {}
      })
    );
    fs.writeFileSync(
      path.join(repoRoot, "turbo.json"),
      JSON.stringify({ tasks: { build: {} } })
    );
    fs.writeFileSync(
      path.join(appDir, "package.json"),
      JSON.stringify({ name: "test-app" })
    );
    fs.writeFileSync(
      path.join(invalidAppDir, "package.json"),
      JSON.stringify({ version: "1.0.0" })
    );
    fs.writeFileSync(
      path.join(noVersionHintsRoot, "package.json"),
      JSON.stringify({ name: "test-app" })
    );
    fs.writeFileSync(
      path.join(noVersionHintsRoot, "turbo.json"),
      JSON.stringify({})
    );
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

  describe("missing base and workspace prerequisites", () => {
    it("builds (exit 1) without invoking turbo when no monorepo root is found", () => {
      turboIgnore(undefined, { directory: path.parse(process.cwd()).root });

      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        "Monorepo root not found. turbo-ignore inferencing failed"
      );
      expect(execFileSpy).not.toHaveBeenCalled();
      expectExit(mockExit, 1);
    });

    it("builds (exit 1) without invoking turbo when workspace package.json is missing", () => {
      turboIgnore(undefined, { directory: missingAppDir });

      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        expect.stringContaining(
          " could not be found. turbo-ignore inferencing failed"
        )
      );
      expect(execFileSpy).not.toHaveBeenCalled();
      expectExit(mockExit, 1);
    });

    it("builds (exit 1) without invoking turbo when workspace package.json has no name", () => {
      turboIgnore(undefined, { directory: invalidAppDir });

      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        expect.stringContaining(' is missing the "name" field (required).')
      );
      expect(execFileSpy).not.toHaveBeenCalled();
      expectExit(mockExit, 1);
    });

    it("builds (exit 1) on Vercel when previous SHA is missing and no fallback is set", () => {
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
      expectExit(mockExit, 1);
    });

    it("builds (exit 1) on Vercel when previous SHA is unreachable and no fallback is set", () => {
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
      expectExit(mockExit, 1);
    });
  });

  describe("explicit overrides", () => {
    it("builds immediately (exit 1) when TURBO_FORCE is true without running git or turbo", () => {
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
      expectExit(mockExit, 1);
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
        expectExit(mockExit, 0);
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
        expectExit(mockExit, 0);
      } finally {
        cwdSpy.mockRestore();
      }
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
      expectExit(mockExit, 0);
    });

    it("builds (exit 1) without invoking turbo for a deploy commit override", () => {
      setVercelEnv({ message: "[vercel deploy]" });

      turboIgnore(undefined, { directory: appDir });

      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        "Found commit message: [vercel deploy]"
      );
      expect(execSyncSpy).not.toHaveBeenCalled();
      expect(execFileSyncSpy).not.toHaveBeenCalled();
      expect(execFileSpy).not.toHaveBeenCalled();
      expectExit(mockExit, 1);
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
      expectExit(mockExit, 0);
    });

    it("uses fallback ref when previous deployment SHA is unreachable on Vercel", () => {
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
      expectExit(mockExit, 1);
    });
  });

  describe("workspace change decisions", () => {
    it("skips build (exit 0) when dry-run reports no affected packages", () => {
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
      expectExit(mockExit, 0);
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
    ])("builds (exit 1) when %s", (_name, packages, expectedLog) => {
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
      expectExit(mockExit, 1);
    });

    it("builds (exit 1) for single-package repos where dry-run omits packages", () => {
      mockDryRun(execFileSpy, { stdout: '{"tasks":[]}' });

      turboIgnore(undefined, { directory: appDir });

      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        "Detected single package repo"
      );
      expectExit(mockExit, 1);
    });
  });

  describe("turbo command arguments and options", () => {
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
      expectExit(mockExit, 0);
    });

    it("defaults to unversioned turbo when no version hints exist", () => {
      mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

      turboIgnore(undefined, { directory: noVersionHintsRoot });

      expectDryRun({
        turbo: "turbo",
        filter: "test-app...[HEAD^]",
        cwd: noVersionHintsRoot
      });
      expectExit(mockExit, 0);
    });
  });

  describe("failure propagation", () => {
    it("logs unknown error and builds (exit 1) when turbo execution fails", () => {
      mockDryRun(execFileSpy, { error: "error details" });

      turboIgnore("test-workspace", { directory: appDir, telemetry });

      expectDryRun({ filter: "test-workspace...[HEAD^]" });
      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        "UNKNOWN_ERROR: error details"
      );
      expectExit(mockExit, 1);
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
      "warns and builds (exit 1) for known non-fatal turbo error (%s)",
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
        expectExit(mockExit, 1);
      }
    );

    it.each<[string, string | null]>([
      ["invalid JSON stdout", "stdout"],
      ["null stdout", null]
    ])("logs parse error and builds (exit 1) on %s", (_name, stdout) => {
      mockDryRun(execFileSpy, { stdout });

      turboIgnore(undefined, { directory: appDir });

      expectDryRun({ filter: "test-app...[HEAD^]" });
      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        'Failed to parse JSON output from `npx -y turbo@^2 run build --filter="test-app...[HEAD^]" --dry=json`.'
      );
      expectExit(mockExit, 1);
    });
  });
});
