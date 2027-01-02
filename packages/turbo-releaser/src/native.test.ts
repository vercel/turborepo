import assert from "node:assert/strict";
import {
  mkdir,
  mkdtemp,
  readdir,
  readFile,
  rm,
  writeFile
} from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, it } from "node:test";
import { supportedPlatforms } from "./config";
import native, { getNativePackageName } from "./native";

const templateDir = path.join(__dirname, "..", "template");
const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((directory) => rm(directory, { recursive: true, force: true }))
  );
});

async function createTempBase() {
  const base = await mkdtemp(path.join(tmpdir(), "turbo-releaser-native-"));
  tempDirectories.push(base);
  return base;
}

describe("getNativePackageName", () => {
  it("calculates scoped and unscoped package names for every supported platform", () => {
    assert.deepEqual(
      supportedPlatforms.map((platform) =>
        getNativePackageName("@turbo", platform)
      ),
      [
        "@turbo/darwin-64",
        "@turbo/darwin-arm64",
        "@turbo/linux-64",
        "@turbo/linux-arm64",
        "@turbo/windows-64",
        "@turbo/windows-arm64"
      ]
    );
    assert.deepEqual(
      supportedPlatforms.map((platform) =>
        getNativePackageName("turbo", platform)
      ),
      [
        "turbo-darwin-64",
        "turbo-darwin-arm64",
        "turbo-linux-64",
        "turbo-linux-arm64",
        "turbo-windows-64",
        "turbo-windows-arm64"
      ]
    );
  });
});

describe("generateNativePackage", () => {
  it("generates a clean scoped package for non-Windows platforms", async () => {
    const outputBaseDir = await createTempBase();
    const outputDir = path.join(outputBaseDir, "output");
    await mkdir(outputDir, { recursive: true });
    await writeFile(path.join(outputDir, "stale.txt"), "old");

    await native.generateNativePackage({
      platform: { os: "darwin", arch: "x64" },
      version: "1.0.0",
      outputDir,
      outputBaseDir,
      packagePrefix: "@turbo"
    });

    assert.deepEqual((await readdir(outputDir)).sort(), [
      "LICENSE",
      "README.md",
      "bin",
      "package.json"
    ]);
    assert.deepEqual(await readdir(path.join(outputDir, "bin")), []);
    assert.equal(
      await readFile(path.join(outputDir, "README.md"), "utf8"),
      await readFile(path.join(templateDir, "README.md"), "utf8")
    );
    assert.equal(
      await readFile(path.join(outputDir, "LICENSE"), "utf8"),
      await readFile(path.join(templateDir, "LICENSE"), "utf8")
    );
    assert.deepEqual(
      JSON.parse(await readFile(path.join(outputDir, "package.json"), "utf8")),
      {
        name: "@turbo/darwin-64",
        version: "1.0.0",
        description:
          "The darwin-x64 binary for turbo, a monorepo build system.",
        repository: "https://github.com/vercel/turborepo",
        bugs: "https://github.com/vercel/turborepo/issues",
        homepage: "https://turborepo.dev",
        license: "MIT",
        os: ["darwin"],
        cpu: ["x64"],
        preferUnplugged: true,
        publishConfig: { access: "public" }
      }
    );
  });

  it("includes the bin/turbo wrapper and win32 os metadata for Windows", async () => {
    const outputBaseDir = await createTempBase();
    const outputDir = path.join(outputBaseDir, "output");

    await native.generateNativePackage({
      platform: { os: "windows", arch: "x64" },
      version: "1.0.0",
      outputDir,
      outputBaseDir,
      packagePrefix: "@turbo"
    });

    assert.deepEqual(await readdir(path.join(outputDir, "bin")), ["turbo"]);
    assert.equal(
      await readFile(path.join(outputDir, "bin", "turbo"), "utf8"),
      await readFile(path.join(templateDir, "bin", "turbo"), "utf8")
    );
    const packageJson = JSON.parse(
      await readFile(path.join(outputDir, "package.json"), "utf8")
    ) as Record<string, unknown>;
    assert.equal(packageJson.name, "@turbo/windows-64");
    assert.deepEqual(packageJson.os, ["win32"]);
    assert.deepEqual(packageJson.cpu, ["x64"]);
  });

  it("marks Linux packages as installable on android", async () => {
    const outputBaseDir = await createTempBase();
    const outputDir = path.join(outputBaseDir, "output");

    await native.generateNativePackage({
      platform: { os: "linux", arch: "arm64" },
      version: "1.0.0",
      outputDir,
      outputBaseDir,
      packagePrefix: "@turbo"
    });

    const packageJson = JSON.parse(
      await readFile(path.join(outputDir, "package.json"), "utf8")
    ) as Record<string, unknown>;
    assert.equal(packageJson.name, "@turbo/linux-arm64");
    assert.deepEqual(packageJson.os, ["android", "linux"]);
    assert.deepEqual(packageJson.cpu, ["arm64"]);
  });

  it("omits publishConfig for unscoped packages and applies custom descriptions", async () => {
    const outputBaseDir = await createTempBase();
    const outputDir = path.join(outputBaseDir, "output");

    await native.generateNativePackage({
      platform: { os: "linux", arch: "x64" },
      version: "1.0.0",
      outputDir,
      outputBaseDir,
      packagePrefix: "turbo",
      description: "Custom turbo binary"
    });

    const packageJson = JSON.parse(
      await readFile(path.join(outputDir, "package.json"), "utf8")
    ) as Record<string, unknown>;
    assert.equal(packageJson.name, "turbo-linux-64");
    assert.equal(packageJson.description, "Custom turbo binary");
    assert.equal("publishConfig" in packageJson, false);
  });

  it("refuses output directories outside or equal to the package base without modifying files", async () => {
    const parent = await createTempBase();
    const outputBaseDir = path.join(parent, "base");
    const outsideDir = path.join(parent, "elsewhere");
    await mkdir(outputBaseDir, { recursive: true });
    await mkdir(outsideDir, { recursive: true });
    await writeFile(path.join(outputBaseDir, "keep-base.txt"), "base");
    await writeFile(path.join(outsideDir, "keep-outside.txt"), "outside");

    await assert.rejects(
      native.generateNativePackage({
        platform: { os: "linux", arch: "x64" },
        version: "1.2.0",
        outputDir: outsideDir,
        outputBaseDir,
        packagePrefix: "@turbo"
      }),
      {
        message: `Refusing to clean output directory outside package base: ${outsideDir}`
      }
    );

    await assert.rejects(
      native.generateNativePackage({
        platform: { os: "linux", arch: "x64" },
        version: "1.2.0",
        outputDir: outputBaseDir,
        outputBaseDir,
        packagePrefix: "@turbo"
      }),
      {
        message: `Refusing to clean output directory outside package base: ${outputBaseDir}`
      }
    );

    assert.equal(
      await readFile(path.join(outputBaseDir, "keep-base.txt"), "utf8"),
      "base"
    );
    assert.equal(
      await readFile(path.join(outsideDir, "keep-outside.txt"), "utf8"),
      "outside"
    );
  });

  it("propagates filesystem errors when the output path cannot be prepared", async () => {
    const outputBaseDir = await createTempBase();
    const blocker = path.join(outputBaseDir, "blocker");
    await writeFile(blocker, "not a directory");

    await assert.rejects(
      native.generateNativePackage({
        platform: { os: "linux", arch: "x64" },
        version: "1.2.0",
        outputDir: path.join(blocker, "output"),
        outputBaseDir,
        packagePrefix: "@turbo"
      }),
      (error: NodeJS.ErrnoException) =>
        error.code === "ENOTDIR" || error.code === "EEXIST"
    );
  });
});
