import childProcess from "node:child_process";
import type { SpawnSyncReturns } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { describe, expect, it, jest } from "@jest/globals";
import { setupTestFixtures } from "@turbo/test-utils";
import { DEFAULT_IGNORE, tryGitInit } from "../src/utils/git";

function spawnResult(status: number): SpawnSyncReturns<Buffer> {
  return {
    pid: 1,
    output: [],
    stdout: Buffer.from(""),
    stderr: Buffer.from(""),
    status,
    signal: null
  };
}

const SUCCESS = spawnResult(0);
const FAILURE = spawnResult(1);

describe("git", () => {
  it("default .gitignore includes .turbo", () => {
    expect(DEFAULT_IGNORE).toContain(".turbo");
  });

  describe("tryGitInit", () => {
    const { useFixture } = setupTestFixtures({
      directory: path.join(__dirname, "../"),
      options: { emptyFixture: true }
    });

    it("inits a repo with a single commit in the project root", () => {
      const { root } = useFixture({ fixture: "git" });
      const mockSpawnSync = jest
        .spyOn(childProcess, "spawnSync")
        .mockReturnValueOnce(FAILURE)
        .mockReturnValueOnce(FAILURE)
        .mockReturnValue(SUCCESS);

      const result = tryGitInit(root);
      expect(result).toBe(true);

      const expectedOpts = { stdio: "ignore", cwd: root };
      expect(mockSpawnSync.mock.calls).toEqual([
        ["git", ["rev-parse", "--is-inside-work-tree"], expectedOpts],
        ["hg", ["--cwd", ".", "root"], expectedOpts],
        ["git", ["init"], expectedOpts],
        ["git", ["checkout", "-b", "main"], expectedOpts],
        ["git", ["add", "-A"], expectedOpts],
        [
          "git",
          ["commit", "-m", "Initial commit from create-turbo"],
          expectedOpts
        ]
      ]);

      mockSpawnSync.mockRestore();
    });

    it("skips init if already in a git repo", () => {
      const { root } = useFixture({ fixture: "git" });
      fs.mkdirSync(path.join(root, ".git"), { recursive: true });
      fs.writeFileSync(
        path.join(root, ".git", "HEAD"),
        "ref: refs/heads/dev\n"
      );

      const mockSpawnSync = jest
        .spyOn(childProcess, "spawnSync")
        .mockReturnValueOnce(SUCCESS);

      const result = tryGitInit(root);
      expect(result).toBe(false);

      expect(mockSpawnSync.mock.calls).toEqual([
        [
          "git",
          ["rev-parse", "--is-inside-work-tree"],
          { stdio: "ignore", cwd: root }
        ]
      ]);
      expect(fs.readFileSync(path.join(root, ".git", "HEAD"), "utf8")).toBe(
        "ref: refs/heads/dev\n"
      );

      mockSpawnSync.mockRestore();
    });

    it("skips init if already in a mercurial repo", () => {
      const { root } = useFixture({ fixture: "git" });
      fs.mkdirSync(path.join(root, ".hg"), { recursive: true });
      fs.writeFileSync(path.join(root, ".hg", "dirstate"), "existing");

      const mockSpawnSync = jest
        .spyOn(childProcess, "spawnSync")
        .mockReturnValueOnce(FAILURE)
        .mockReturnValueOnce(SUCCESS);

      const result = tryGitInit(root);
      expect(result).toBe(false);

      const expectedOpts = { stdio: "ignore", cwd: root };
      expect(mockSpawnSync.mock.calls).toEqual([
        ["git", ["rev-parse", "--is-inside-work-tree"], expectedOpts],
        ["hg", ["--cwd", ".", "root"], expectedOpts]
      ]);
      expect(fs.readFileSync(path.join(root, ".hg", "dirstate"), "utf8")).toBe(
        "existing"
      );

      mockSpawnSync.mockRestore();
    });

    it("returns false without modifying files when git init fails", () => {
      const { root } = useFixture({ fixture: "git" });
      fs.writeFileSync(path.join(root, "package.json"), '{"name":"app"}');

      const mockSpawnSync = jest
        .spyOn(childProcess, "spawnSync")
        .mockReturnValueOnce(FAILURE)
        .mockReturnValueOnce(FAILURE)
        .mockReturnValueOnce(FAILURE);

      const result = tryGitInit(root);
      expect(result).toBe(false);

      const expectedOpts = { stdio: "ignore", cwd: root };
      expect(mockSpawnSync.mock.calls).toEqual([
        ["git", ["rev-parse", "--is-inside-work-tree"], expectedOpts],
        ["hg", ["--cwd", ".", "root"], expectedOpts],
        ["git", ["init"], expectedOpts]
      ]);
      expect(fs.readFileSync(path.join(root, "package.json"), "utf8")).toBe(
        '{"name":"app"}'
      );

      mockSpawnSync.mockRestore();
    });

    it.each([
      { failingStep: "checkout", description: "checkout fails after init" },
      {
        failingStep: "commit",
        description: "commit fails (e.g. missing git config)"
      }
    ])(
      "removes the created .git directory when $description",
      ({ failingStep }) => {
        const { root } = useFixture({ fixture: "git" });
        fs.writeFileSync(path.join(root, "package.json"), '{"name":"app"}');

        const mockSpawnSync = jest
          .spyOn(childProcess, "spawnSync")
          .mockImplementation((command, args) => {
            const cmd = String(command);
            const argList = (args ?? []) as Array<string>;
            if (cmd === "git" && argList[0] === "rev-parse") {
              return FAILURE;
            }
            if (cmd === "hg") {
              return FAILURE;
            }
            if (cmd === "git" && argList[0] === "init") {
              fs.mkdirSync(path.join(root, ".git"), { recursive: true });
              fs.writeFileSync(
                path.join(root, ".git", "HEAD"),
                "ref: refs/heads/master\n"
              );
              return SUCCESS;
            }
            if (cmd === "git" && argList[0] === failingStep) {
              return FAILURE;
            }
            return SUCCESS;
          });

        const result = tryGitInit(root);
        expect(result).toBe(false);
        expect(fs.existsSync(path.join(root, ".git"))).toBe(false);
        expect(fs.readFileSync(path.join(root, "package.json"), "utf8")).toBe(
          '{"name":"app"}'
        );

        mockSpawnSync.mockRestore();
      }
    );

    it("rejects directory paths with shell metacharacters without invoking git", () => {
      const mockSpawnSync = jest.spyOn(childProcess, "spawnSync");
      const dangerousPaths = [
        "/tmp/$(whoami)",
        "/tmp/`id`",
        "/tmp/foo;rm -rf /",
        "/tmp/foo|cat /etc/passwd",
        "/tmp/foo&bg"
      ];

      for (const unsafePath of dangerousPaths) {
        expect(() => tryGitInit(unsafePath)).toThrow(
          "Directory path contains potentially unsafe characters"
        );
      }
      expect(mockSpawnSync).not.toHaveBeenCalled();

      mockSpawnSync.mockRestore();
    });
  });
});
