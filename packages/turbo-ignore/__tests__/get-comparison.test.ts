import childProcess from "node:child_process";
import { spyConsole, mockEnv } from "@turbo/test-utils";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { getComparison } from "../src/get-comparison";

describe("getComparison()", () => {
  mockEnv();
  const mockConsole = spyConsole();

  let execFileSyncSpy: jest.SpiedFunction<typeof childProcess.execFileSync>;

  beforeEach(() => {
    delete process.env.VERCEL;
    delete process.env.VERCEL_GIT_PREVIOUS_SHA;
    delete process.env.VERCEL_GIT_COMMIT_REF;
    execFileSyncSpy = jest
      .spyOn(childProcess, "execFileSync")
      .mockImplementation(() => {
        throw new Error("unexpected git execFileSync call");
      });
  });

  afterEach(() => {
    execFileSyncSpy.mockRestore();
  });

  it("uses headRelative comparison when not running in Vercel CI", () => {
    expect(getComparison({ workspace: "test-workspace" })).toEqual({
      ref: "HEAD^",
      type: "headRelative"
    });
    expect(execFileSyncSpy).not.toHaveBeenCalled();
    expect(mockConsole.log).not.toHaveBeenCalled();
  });

  it("uses custom fallback when provided outside Vercel CI", () => {
    expect(
      getComparison({ workspace: "test-workspace", fallback: "HEAD^2" })
    ).toEqual({
      ref: "HEAD^2",
      type: "customFallback"
    });
    expect(execFileSyncSpy).not.toHaveBeenCalled();
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "Falling back to ref HEAD^2"
    );
  });

  it("returns null in Vercel CI when VERCEL_GIT_PREVIOUS_SHA is missing and no fallback is set", () => {
    process.env.VERCEL = "1";
    process.env.VERCEL_GIT_COMMIT_REF = "my-branch";

    expect(getComparison({ workspace: "test-workspace" })).toBeNull();
    expect(execFileSyncSpy).not.toHaveBeenCalled();
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      'No previous deployments found for "test-workspace" on branch "my-branch"'
    );
  });

  it.each([
    {
      name: "with branch name",
      branch: "my-branch",
      expectedLog:
        'No previous deployments found for "test-workspace" on branch "my-branch"'
    },
    {
      name: "without branch name",
      branch: undefined,
      expectedLog: 'No previous deployments found for "test-workspace"'
    }
  ])(
    "uses custom fallback in Vercel CI when VERCEL_GIT_PREVIOUS_SHA is missing ($name)",
    ({ branch, expectedLog }) => {
      process.env.VERCEL = "1";
      if (branch) {
        process.env.VERCEL_GIT_COMMIT_REF = branch;
      }

      expect(
        getComparison({ workspace: "test-workspace", fallback: "HEAD^2" })
      ).toEqual({
        ref: "HEAD^2",
        type: "customFallback"
      });
      expect(execFileSyncSpy).not.toHaveBeenCalled();
      expect(mockConsole.log).toHaveBeenCalledWith("≫  ", expectedLog);
      expect(mockConsole.log).toHaveBeenCalledWith(
        "≫  ",
        "Falling back to ref HEAD^2"
      );
    }
  );

  it.each([
    {
      name: "with branch name",
      sha: "mygitsha",
      branch: "my-branch",
      expectedLog:
        'Found previous deployment ("mygitsha") for "test-workspace" on branch "my-branch"'
    },
    {
      name: "without branch name",
      sha: "mygitsha",
      branch: undefined,
      expectedLog: 'Found previous deployment ("mygitsha") for "test-workspace"'
    },
    {
      name: "passing shell metacharacters as a literal argv element",
      sha: "mygitsha; echo injected",
      branch: "my-branch",
      expectedLog:
        'Found previous deployment ("mygitsha; echo injected") for "test-workspace" on branch "my-branch"'
    }
  ])(
    "uses previousDeploy when git cat-file validates VERCEL_GIT_PREVIOUS_SHA ($name)",
    ({ sha, branch, expectedLog }) => {
      execFileSyncSpy.mockReturnValue(Buffer.from("commit\n"));
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = sha;
      if (branch) {
        process.env.VERCEL_GIT_COMMIT_REF = branch;
      }

      expect(getComparison({ workspace: "test-workspace" })).toEqual({
        ref: sha,
        type: "previousDeploy"
      });
      expect(execFileSyncSpy).toHaveBeenCalledWith(
        "git",
        ["cat-file", "-t", sha],
        { stdio: "ignore" }
      );
      expect(mockConsole.log).toHaveBeenCalledWith("≫  ", expectedLog);
    }
  );

  it("uses custom fallback when git cat-file fails for VERCEL_GIT_PREVIOUS_SHA", () => {
    execFileSyncSpy.mockImplementation(() => {
      throw new Error("fatal: Not a valid object name mygitsha");
    });
    process.env.VERCEL = "1";
    process.env.VERCEL_GIT_PREVIOUS_SHA = "mygitsha";
    process.env.VERCEL_GIT_COMMIT_REF = "my-branch";

    expect(
      getComparison({ workspace: "test-workspace", fallback: "HEAD^2" })
    ).toEqual({
      ref: "HEAD^2",
      type: "customFallback"
    });
    expect(execFileSyncSpy).toHaveBeenCalledWith(
      "git",
      ["cat-file", "-t", "mygitsha"],
      { stdio: "ignore" }
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      'Previous deployment ("mygitsha") for "test-workspace" on branch "my-branch" is unreachable.'
    );
    expect(mockConsole.log).toHaveBeenCalledWith(
      "≫  ",
      "Falling back to ref HEAD^2"
    );
  });

  it.each([
    {
      name: "with branch name",
      branch: "my-branch",
      expectedLog:
        'Previous deployment ("mygitsha") for "test-workspace" on branch "my-branch" is unreachable.'
    },
    {
      name: "without branch name",
      branch: undefined,
      expectedLog:
        'Previous deployment ("mygitsha") for "test-workspace" is unreachable.'
    }
  ])(
    "returns null when git cat-file fails and no fallback is set ($name)",
    ({ branch, expectedLog }) => {
      execFileSyncSpy.mockImplementation(() => {
        throw new Error("fatal: Not a valid object name mygitsha");
      });
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_PREVIOUS_SHA = "mygitsha";
      if (branch) {
        process.env.VERCEL_GIT_COMMIT_REF = branch;
      }

      expect(getComparison({ workspace: "test-workspace" })).toBeNull();
      expect(execFileSyncSpy).toHaveBeenCalledWith(
        "git",
        ["cat-file", "-t", "mygitsha"],
        { stdio: "ignore" }
      );
      expect(mockConsole.log).toHaveBeenCalledWith("≫  ", expectedLog);
    }
  );
});
