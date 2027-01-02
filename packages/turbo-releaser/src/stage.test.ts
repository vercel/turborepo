import assert from "node:assert/strict";
import path from "node:path";
import { afterEach, describe, it, mock } from "node:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { prepareStage } from "./stage";

const EXPECTED_PACKAGE_DIRECTORIES = [
  "packages/create-turbo",
  "packages/turbo-codemod",
  "packages/turbo-ignore",
  "packages/turbo-workspaces",
  "packages/turbo-gen",
  "packages/eslint-plugin-turbo",
  "packages/eslint-config-turbo",
  "packages/turbo-types",
  "packages/turbo"
];

const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((dir) => rm(dir, { recursive: true, force: true }))
  );
});

async function createStageFixture(versionFile = "1.2.3\ncanary\n") {
  const root = await mkdtemp(path.join(tmpdir(), "turbo-stage-test-"));
  tempDirectories.push(root);
  await writeFile(path.join(root, "version.txt"), versionFile);
  return root;
}

describe("prepareStage", () => {
  it("updates every release package before creating the staging branch", async () => {
    const root = await createStageFixture();

    const run = mock.fn(
      (
        _command: string,
        _args: Array<string>,
        _options: { cwd: string; stdio: "inherit" }
      ) => undefined
    );
    const capture = mock.fn(
      (_command: string, args: Array<string>, _cwd: string) =>
        args[0] === "diff" ? "version changed" : ""
    );

    const result = await prepareStage({
      repoRoot: root,
      versionPath: "version.txt",
      dependencies: { run, capture }
    });

    assert.deepEqual(result, { branch: "staging-1.2.3", version: "1.2.3" });
    const versionCalls = run.mock.calls.filter(
      ({ arguments: args }) => args[0] === "pnpm"
    );
    assert.deepEqual(
      versionCalls.map(({ arguments: args }) => args[2].cwd),
      EXPECTED_PACKAGE_DIRECTORIES.map((directory) =>
        path.join(root, directory)
      )
    );
    for (const call of versionCalls) {
      assert.deepEqual(call.arguments[1], [
        "version",
        "1.2.3",
        "--allow-same-version",
        "--no-git-checks",
        "--no-git-tag-version"
      ]);
    }
    assert.deepEqual(run.mock.calls.at(-1)?.arguments.slice(0, 2), [
      "git",
      ["checkout", "-b", "staging-1.2.3"]
    ]);
  });

  it("refuses to version packages or create a branch when version.txt is unchanged", async () => {
    const root = await createStageFixture();
    const run = mock.fn(
      (
        _command: string,
        _args: Array<string>,
        _options: { cwd: string; stdio: "inherit" }
      ) => undefined
    );
    const capture = mock.fn(
      (_command: string, _args: Array<string>, _cwd: string) => ""
    );

    await assert.rejects(
      prepareStage({
        repoRoot: root,
        versionPath: "version.txt",
        dependencies: { run, capture }
      }),
      /Refusing to publish with unupdated version\.txt/
    );

    assert.deepEqual(
      run.mock.calls.map(({ arguments: args }) => args.slice(0, 2)),
      [["git", ["status"]]]
    );
  });
});
