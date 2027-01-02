import childProcess from "node:child_process";
import { mockEnv } from "@turbo/test-utils";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  jest
} from "@jest/globals";
import { checkCommit } from "../src/check-commit";

describe("checkCommit()", () => {
  mockEnv();

  let execSyncSpy: jest.SpiedFunction<typeof childProcess.execSync>;

  beforeEach(() => {
    delete process.env.VERCEL;
    delete process.env.VERCEL_GIT_COMMIT_MESSAGE;
    execSyncSpy = jest
      .spyOn(childProcess, "execSync")
      .mockImplementation(() => {
        throw new Error("unexpected git execSync call");
      });
  });

  afterEach(() => {
    execSyncSpy.mockRestore();
  });

  describe("commit message source", () => {
    it("reads VERCEL_GIT_COMMIT_MESSAGE on Vercel without invoking git", () => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = "skip deployment [vercel skip]";

      expect(checkCommit({ workspace: "test-workspace" })).toEqual({
        result: "skip",
        scope: "global",
        reason: "Found commit message: [vercel skip]"
      });
      expect(execSyncSpy).not.toHaveBeenCalled();
    });

    it("reads commit message from git when not on Vercel", () => {
      execSyncSpy.mockReturnValue(Buffer.from("deploying [vercel deploy]\n"));

      expect(checkCommit({ workspace: "test-workspace" })).toEqual({
        result: "deploy",
        scope: "global",
        reason: "Found commit message: [vercel deploy]"
      });
      expect(execSyncSpy).toHaveBeenCalledWith("git show -s --format=%B");
    });

    it("falls back to git on Vercel when VERCEL_GIT_COMMIT_MESSAGE is unset", () => {
      process.env.VERCEL = "1";
      execSyncSpy.mockReturnValue(
        Buffer.from("skip deployment [vercel skip test-workspace]\n")
      );

      expect(checkCommit({ workspace: "test-workspace" })).toEqual({
        result: "skip",
        scope: "workspace",
        reason: "Found commit message: [vercel skip test-workspace]"
      });
      expect(execSyncSpy).toHaveBeenCalledWith("git show -s --format=%B");
    });

    it("propagates errors when git fails", () => {
      execSyncSpy.mockImplementation(() => {
        throw new Error("fatal: not a git repository");
      });

      expect(() => checkCommit({ workspace: "test-workspace" })).toThrow(
        "fatal: not a git repository"
      );
      expect(execSyncSpy).toHaveBeenCalledWith("git show -s --format=%B");
    });
  });

  describe("override decisions", () => {
    it.each([
      {
        name: "continues when no override token is present",
        workspace: "test-workspace",
        message: "fixing a test in test-workspace",
        expected: {
          result: "continue",
          scope: "global",
          reason: "No deploy or skip string found in commit message."
        }
      },
      {
        name: "skips globally for [vercel skip]",
        workspace: "test-workspace",
        message: "skip deployment [vercel skip]",
        expected: {
          result: "skip",
          scope: "global",
          reason: "Found commit message: [vercel skip]"
        }
      },
      {
        name: "skips globally for [skip ci]",
        workspace: "test-workspace",
        message: "docs: typo [skip ci]",
        expected: {
          result: "skip",
          scope: "global",
          reason: "Found commit message: [skip ci]"
        }
      },
      {
        name: "deploys globally for [vercel deploy]",
        workspace: "test-workspace",
        message: "deploying [vercel deploy]",
        expected: {
          result: "deploy",
          scope: "global",
          reason: "Found commit message: [vercel deploy]"
        }
      },
      {
        name: "deploys globally for [vercel build]",
        workspace: "test-workspace",
        message: "deploying [vercel build]",
        expected: {
          result: "deploy",
          scope: "global",
          reason: "Found commit message: [vercel build]"
        }
      },
      {
        name: "reports global conflict when global deploy and skip are both present",
        workspace: "test-workspace",
        message: "deploying [vercel deploy] and skipping [vercel skip]",
        expected: {
          result: "conflict",
          scope: "global",
          reason:
            "Conflicting commit messages found: [vercel deploy] and [vercel skip]"
        }
      },
      {
        name: "deploys matching workspace for [vercel deploy <workspace>]",
        workspace: "test-workspace",
        message: "deploying [vercel deploy test-workspace]",
        expected: {
          result: "deploy",
          scope: "workspace",
          reason: "Found commit message: [vercel deploy test-workspace]"
        }
      },
      {
        name: "deploys matching workspace for [vercel build <workspace>]",
        workspace: "test-workspace",
        message: "deploying [vercel build test-workspace]",
        expected: {
          result: "deploy",
          scope: "workspace",
          reason: "Found commit message: [vercel build test-workspace]"
        }
      },
      {
        name: "skips matching workspace for [vercel skip <workspace>]",
        workspace: "test-workspace",
        message: "skip deployment [vercel skip test-workspace]",
        expected: {
          result: "skip",
          scope: "workspace",
          reason: "Found commit message: [vercel skip test-workspace]"
        }
      },
      {
        name: "reports workspace conflict when workspace deploy and skip are both present",
        workspace: "test-workspace",
        message:
          "deploying [vercel deploy test-workspace] and skipping [vercel skip test-workspace]",
        expected: {
          result: "conflict",
          scope: "workspace",
          reason:
            "Conflicting commit messages found: [vercel deploy test-workspace] and [vercel skip test-workspace]"
        }
      },
      {
        name: "deploys matching workspace for [vercel only <workspace>]",
        workspace: "test-workspace",
        message: "deploying [vercel only test-workspace]",
        expected: {
          result: "deploy",
          scope: "workspace",
          reason: "Found commit message: [vercel only test-workspace]"
        }
      },
      {
        name: "skips non-matching workspace for [vercel only <workspace>]",
        workspace: "test-workspace2",
        message: "deploying [vercel only test-workspace]",
        expected: {
          result: "skip",
          scope: "workspace",
          reason: "Found commit message: [vercel only test-workspace]"
        }
      },
      {
        name: "prefers workspace override over global override",
        workspace: "test-workspace",
        message: "[vercel deploy test-workspace] [vercel skip]",
        expected: {
          result: "deploy",
          scope: "workspace",
          reason: "Found commit message: [vercel deploy test-workspace]"
        }
      },
      {
        name: "prefers [vercel only <workspace>] over workspace skip on a separate line",
        workspace: "test-workspace",
        message: "[vercel only test-workspace]\n[vercel skip test-workspace]",
        expected: {
          result: "deploy",
          scope: "workspace",
          reason: "Found commit message: [vercel only test-workspace]"
        }
      }
    ])("$name", ({ workspace, message, expected }) => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = message;

      expect(checkCommit({ workspace })).toEqual(expected);
      expect(execSyncSpy).not.toHaveBeenCalled();
    });
  });
});
