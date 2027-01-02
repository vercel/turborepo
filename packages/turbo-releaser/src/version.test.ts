import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, it } from "node:test";
import { getVersionInfo } from "./version";

const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((dir) => rm(dir, { recursive: true, force: true }))
  );
});

describe("getVersionInfo", () => {
  it("reads version and npm tag from version.txt", async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "turbo-version-test-"));
    tempDirectories.push(dir);
    const versionPath = path.join(dir, "version.txt");
    await writeFile(versionPath, "1.0.0\nbeta\n");

    const result = await getVersionInfo(versionPath);
    assert.deepEqual(result, { version: "1.0.0", npmTag: "beta" });
  });

  it("rejects when version.txt does not exist", async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "turbo-version-test-"));
    tempDirectories.push(dir);

    await assert.rejects(
      () => getVersionInfo(path.join(dir, "missing-version.txt")),
      (error: NodeJS.ErrnoException) => error.code === "ENOENT"
    );
  });
});
