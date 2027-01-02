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

function expectBuild(mockExit: SpyExit) {
  expect(mockExit.exit).toHaveBeenCalledTimes(1);
  expect(mockExit.exit).toHaveBeenCalledWith(1);
}

function expectIgnore(mockExit: SpyExit) {
  expect(mockExit.exit).toHaveBeenCalledTimes(1);
  expect(mockExit.exit).toHaveBeenCalledWith(0);
}

type ExecFileSpy = jest.SpiedFunction<typeof childProcess.execFile>;

function mockDryRun(
  spy: ExecFileSpy,
  outcome: { error: string } | { stdout: string | null }
) {
  spy.mockImplementation((_file, _args, _options, callback) => {
    if (callback) {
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
    }
    return {} as unknown as ChildProcess;
  });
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

  beforeAll(() => {
    fixtureRoot = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-ignore-test-"));
    repoRoot = path.join(fixtureRoot, "monorepo");
    appDir = path.join(repoRoot, "apps", "web");
    invalidAppDir = path.join(repoRoot, "apps", "invalid");
    missingAppDir = path.join(repoRoot, "apps", "missing");
    noVersionHintsRoot = path.join(fixtureRoot, "no-version-hints");

    fs.mkdirSync(appDir, { recursive: true });
    fs.mkdirSync(invalidAppDir, { recursive: true });
    fs.mkdirSync(missingAppDir, { recursive: true });
    fs.mkdirSync(noVersionHintsRoot, { recursive: true });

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
    it("builds without invoking turbo when no monorepo root is found", () => {
      turboIgnore(undefined, { directory: path.parse(process.cwd()).root });

      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        "Monorepo root not found. turbo-ignore inferencing failed"
      );
      expect(execFileSpy).not.toHaveBeenCalled();
      expectBuild(mockExit);
    });

    it("builds without invoking turbo when workspace package.json is missing", () => {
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

    it("builds without invoking turbo when workspace package.json has no name", () => {
      turboIgnore(undefined, { directory: invalidAppDir });

      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        expect.stringContaining(' is missing the "name" field (required).')
      );
      expect(execFileSpy).not.toHaveBeenCalled();
      expectBuild(mockExit);
    });

    it("builds without invoking turbo on Vercel when previous SHA is missing and no fallback is set", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "";
      process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "feat: update app";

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

    it("builds without invoking turbo on Vercel when previous SHA is unreachable and no fallback is set", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "missing-sha";
      process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "feat: update app";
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
  });

  describe("explicit overrides", () => {
    it("builds immediately when TURBO_FORCE is true without running git or turbo", () => {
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
        expect(execFileSpy).toHaveBeenCalledWith(
          "npx",
          [
            "-y",
            "turbo@^2",
            "run",
            "build",
            "--filter=test-app...[HEAD^]",
            "--dry=json"
          ],
          { cwd: repoRoot },
          expect.any(Function)
        );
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

        expect(execFileSpy).toHaveBeenCalledWith(
          "npx",
          [
            "-y",
            "turbo@^2",
            "run",
            "build",
            "--filter=explicit-workspace...[HEAD^]",
            "--dry=json"
          ],
          { cwd: repoRoot },
          expect.any(Function)
        );
        expectIgnore(mockExit);
      } finally {
        cwdSpy.mockRestore();
      }
    });

    it("skips build without invoking turbo when commit message has a skip override", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "[vercel skip]";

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

    it("builds without invoking turbo when commit message has a deploy override", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "[vercel deploy]";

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
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "[vercel deploy] [vercel skip]";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "last-deployed-sha";
      process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
      execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
      mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

      turboIgnore(undefined, { directory: appDir });

      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        "Conflicting commit messages found: [vercel deploy] and [vercel skip]"
      );
      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo@^2",
          "run",
          "build",
          "--filter=test-app...[last-deployed-sha]",
          "--dry=json"
        ],
        { cwd: repoRoot },
        expect.any(Function)
      );
      expectIgnore(mockExit);
    });

    it("uses fallback ref when previous deployment SHA is unreachable on Vercel", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "last-deployed-sha";
      process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "feat: update app";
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
      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo@^2",
          "run",
          "workspace#build",
          "--filter=test-app...[HEAD^2]",
          "--dry=json"
        ],
        { cwd: repoRoot },
        expect.any(Function)
      );
      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        'Analyzing results of `npx -y turbo@^2 run "workspace#build" --filter="test-app...[HEAD^2]" --dry=json`'
      );
      expectBuild(mockExit);
    });
  });

  describe("workspace change decisions", () => {
    it("skips build (exit 0) when dry-run reports no affected packages", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "last-deployed-sha";
      process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "feat: unrelated change";
      execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
      mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

      turboIgnore(undefined, { directory: appDir, telemetry });

      expect(execFileSyncSpy).toHaveBeenCalledWith(
        "git",
        ["cat-file", "-t", "last-deployed-sha"],
        { stdio: "ignore" }
      );
      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo@^2",
          "run",
          "build",
          "--filter=test-app...[last-deployed-sha]",
          "--dry=json"
        ],
        { cwd: repoRoot },
        expect.any(Function)
      );
      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        "This project and its dependencies are not affected"
      );
      expectIgnore(mockExit);
    });

    it.each([
      {
        name: "workspace itself changed",
        packages: ["test-app"],
        expectedLog: 'This commit affects "test-app"'
      },
      {
        name: "workspace and one dependency changed",
        packages: ["test-app", "ui"],
        expectedLog: 'This commit affects "test-app" and 1 dependency (ui)'
      },
      {
        name: "workspace and multiple dependencies changed",
        packages: ["test-app", "ui", "tsconfig"],
        expectedLog:
          'This commit affects "test-app" and 2 dependencies (ui, tsconfig)'
      }
    ])("builds (exit 1) when $name", ({ packages, expectedLog }) => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "last-deployed-sha";
      process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "feat: update";
      execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
      mockDryRun(execFileSpy, {
        stdout: JSON.stringify({ packages, tasks: [] })
      });

      turboIgnore(undefined, { directory: appDir });

      expect(mockConsole.log).toHaveBeenCalledWith("≫  ", expectedLog);
      expectBuild(mockExit);
    });

    it("builds (exit 1) for single-package repos where dry-run omits packages", () => {
      mockDryRun(execFileSpy, { stdout: '{"tasks":[]}' });

      turboIgnore(undefined, { directory: appDir });

      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        "Detected single package repo"
      );
      expectBuild(mockExit);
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

      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo@^2",
          "run",
          "workspace#build",
          "--filter=test-app...[HEAD^]",
          "--dry=json"
        ],
        { cwd: repoRoot, maxBuffer: 1024 },
        expect.any(Function)
      );
      expectIgnore(mockExit);
    });

    it("defaults to unversioned turbo when no version hints exist", () => {
      mockDryRun(execFileSpy, { stdout: '{"packages":[],"tasks":[]}' });

      turboIgnore(undefined, { directory: noVersionHintsRoot });

      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo",
          "run",
          "build",
          "--filter=test-app...[HEAD^]",
          "--dry=json"
        ],
        { cwd: noVersionHintsRoot },
        expect.any(Function)
      );
      expectIgnore(mockExit);
    });
  });

  describe("failure propagation", () => {
    it("logs unknown error and builds when turbo execution fails", () => {
      mockDryRun(execFileSpy, { error: "error details" });

      turboIgnore("test-workspace", { directory: appDir, telemetry });

      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo@^2",
          "run",
          "build",
          "--filter=test-workspace...[HEAD^]",
          "--dry=json"
        ],
        { cwd: repoRoot },
        expect.any(Function)
      );
      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        "UNKNOWN_ERROR: error details"
      );
      expectBuild(mockExit);
    });

    it.each([
      {
        name: "missing package manager",
        vercel: false,
        fallback: undefined,
        useTelemetry: false,
        expectedFilter: "--filter=test-workspace...[HEAD^]",
        errorMessage:
          "run failed: We did not detect an in-use package manager for your project",
        expectedWarning:
          'turbo-ignore could not complete - no package manager detected, please commit a lockfile, or set "devEngines.packageManager" in your root "package.json"'
      },
      {
        name: "missing previous SHA on Vercel",
        vercel: true,
        fallback: undefined,
        useTelemetry: true,
        expectedFilter: "--filter=test-workspace...[too-far-back]",
        errorMessage:
          " ERROR  run failed: failed to resolve packages to run: commit too-far-back does not exist",
        expectedWarning:
          "turbo-ignore could not complete - a ref or SHA is invalid. It could have been removed from the branch history via a force push, or this could be a shallow clone with insufficient history"
      },
      {
        name: "unreachable fallback parent commit",
        vercel: false,
        fallback: "HEAD^",
        useTelemetry: false,
        expectedFilter: "--filter=test-workspace...[HEAD^]",
        errorMessage:
          "ERROR run failed: failed to resolve packages to run: commit HEAD^ does not exist",
        expectedWarning:
          "turbo-ignore could not complete - parent commit does not exist or is unreachable"
      }
    ])(
      "warns and builds for known non-fatal turbo error ($name)",
      ({
        vercel,
        fallback,
        useTelemetry,
        expectedFilter,
        errorMessage,
        expectedWarning
      }) => {
        if (vercel) {
          process.env.VERCEL = "1";
          process.env.VERCEL_GIT_PREVIOUS_SHA = "too-far-back";
          process.env.VERCEL_GIT_COMMIT_REF = "my-branch";
          process.env.VERCEL_GIT_COMMIT_MESSAGE = "feat: update";
          execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
        }
        mockDryRun(execFileSpy, { error: errorMessage });

        turboIgnore("test-workspace", {
          directory: appDir,
          fallback,
          telemetry: useTelemetry ? telemetry : undefined
        });

        expect(execFileSpy).toHaveBeenCalledWith(
          "npx",
          ["-y", "turbo@^2", "run", "build", expectedFilter, "--dry=json"],
          { cwd: repoRoot },
          expect.any(Function)
        );
        expect(mockConsole.warn).toHaveBeenCalledWith("≫  ", expectedWarning);
        expectBuild(mockExit);
      }
    );

    it.each([
      { name: "invalid JSON stdout", stdout: "stdout" },
      { name: "null stdout", stdout: null }
    ])("logs parse error and builds on $name", ({ stdout }) => {
      mockDryRun(execFileSpy, { stdout });

      turboIgnore(undefined, { directory: appDir });

      expect(execFileSpy).toHaveBeenCalledWith(
        "npx",
        [
          "-y",
          "turbo@^2",
          "run",
          "build",
          "--filter=test-app...[HEAD^]",
          "--dry=json"
        ],
        { cwd: repoRoot },
        expect.any(Function)
      );
      expect(mockConsole.error).toHaveBeenCalledWith(
        "≫  ",
        'Failed to parse JSON output from `npx -y turbo@^2 run build --filter="test-app...[HEAD^]" --dry=json`.'
      );
      expectBuild(mockExit);
    });
  });
});
