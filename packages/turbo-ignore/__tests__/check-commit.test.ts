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
    type Case = [
      name: string,
      workspace: string,
      message: string,
      result: ReturnType<typeof checkCommit>["result"],
      scope: ReturnType<typeof checkCommit>["scope"],
      reason: string
    ];

    it.each<Case>([
      [
        "continues when no override token is present",
        "test-workspace",
        "fixing a test in test-workspace",
        "continue",
        "global",
        "No deploy or skip string found in commit message."
      ],
      [
        "skips globally for [vercel skip]",
        "test-workspace",
        "skip deployment [vercel skip]",
        "skip",
        "global",
        "Found commit message: [vercel skip]"
      ],
      [
        "skips globally for [skip ci]",
        "test-workspace",
        "docs: typo [skip ci]",
        "skip",
        "global",
        "Found commit message: [skip ci]"
      ],
      [
        "deploys globally for [vercel deploy]",
        "test-workspace",
        "deploying [vercel deploy]",
        "deploy",
        "global",
        "Found commit message: [vercel deploy]"
      ],
      [
        "deploys globally for [vercel build]",
        "test-workspace",
        "deploying [vercel build]",
        "deploy",
        "global",
        "Found commit message: [vercel build]"
      ],
      [
        "reports global conflict when global deploy and skip are both present",
        "test-workspace",
        "deploying [vercel deploy] and skipping [vercel skip]",
        "conflict",
        "global",
        "Conflicting commit messages found: [vercel deploy] and [vercel skip]"
      ],
      [
        "deploys matching workspace for [vercel deploy <workspace>]",
        "test-workspace",
        "deploying [vercel deploy test-workspace]",
        "deploy",
        "workspace",
        "Found commit message: [vercel deploy test-workspace]"
      ],
      [
        "deploys matching workspace for [vercel build <workspace>]",
        "test-workspace",
        "deploying [vercel build test-workspace]",
        "deploy",
        "workspace",
        "Found commit message: [vercel build test-workspace]"
      ],
      [
        "skips matching workspace for [vercel skip <workspace>]",
        "test-workspace",
        "skip deployment [vercel skip test-workspace]",
        "skip",
        "workspace",
        "Found commit message: [vercel skip test-workspace]"
      ],
      [
        "reports workspace conflict when workspace deploy and skip are both present",
        "test-workspace",
        "deploying [vercel deploy test-workspace] and skipping [vercel skip test-workspace]",
        "conflict",
        "workspace",
        "Conflicting commit messages found: [vercel deploy test-workspace] and [vercel skip test-workspace]"
      ],
      [
        "deploys matching workspace for [vercel only <workspace>]",
        "test-workspace",
        "deploying [vercel only test-workspace]",
        "deploy",
        "workspace",
        "Found commit message: [vercel only test-workspace]"
      ],
      [
        "skips non-matching workspace for [vercel only <workspace>]",
        "test-workspace2",
        "deploying [vercel only test-workspace]",
        "skip",
        "workspace",
        "Found commit message: [vercel only test-workspace]"
      ],
      [
        "prefers workspace override over global override",
        "test-workspace",
        "[vercel deploy test-workspace] [vercel skip]",
        "deploy",
        "workspace",
        "Found commit message: [vercel deploy test-workspace]"
      ],
      [
        "prefers [vercel only <workspace>] over workspace skip on a separate line",
        "test-workspace",
        "[vercel only test-workspace]\n[vercel skip test-workspace]",
        "deploy",
        "workspace",
        "Found commit message: [vercel only test-workspace]"
      ]
    ])("%s", (_name, workspace, message, result, scope, reason) => {
      process.env.VERCEL = "1";
      process.env.VERCEL_GIT_COMMIT_MESSAGE = message;

      expect(checkCommit({ workspace })).toEqual({ result, scope, reason });
      expect(execSyncSpy).not.toHaveBeenCalled();
    });
  });
});
