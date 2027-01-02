import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, it } from "node:test";
import * as tar from "tar";
import operations, { validateNpmTag } from "./operations";
import type { Platform } from "./types";

const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((directory) => rm(directory, { recursive: true, force: true }))
  );
});

async function createTempDir() {
  const directory = await mkdtemp(
    path.join(tmpdir(), "turbo-releaser-operations-")
  );
  tempDirectories.push(directory);
  return directory;
}

interface ArchiveEntry {
  path: string;
  mode: number | undefined;
  contents: string;
}

async function readArchive(tarballPath: string): Promise<Array<ArchiveEntry>> {
  const entries: Array<ArchiveEntry> = [];
  await tar.list({
    file: tarballPath,
    onReadEntry(entry) {
      const chunks: Array<Uint8Array> = [];
      entry.on("data", (chunk: Buffer) => {
        chunks.push(new Uint8Array(chunk));
      });
      entry.on("end", () => {
        if (entry.type === "File") {
          entries.push({
            path: entry.path,
            mode: entry.mode,
            contents: Buffer.concat(chunks).toString("utf8")
          });
        }
      });
    }
  });
  return entries.sort((a, b) =>
    a.path < b.path ? -1 : a.path > b.path ? 1 : 0
  );
}

const EXPECTED_PLATFORM_ARTIFACTS: ReadonlyArray<{
  platform: Platform;
  packageName: string;
  tarballName: string;
  dirName: string;
  binaryName: string;
  os: ReadonlyArray<string>;
}> = [
  {
    platform: { os: "darwin", arch: "x64" },
    packageName: "@turbo/darwin-64",
    tarballName: "turbo-darwin-x64-1.2.3-canary.4.tar.gz",
    dirName: "turbo-darwin-x64",
    binaryName: "turbo",
    os: ["darwin"]
  },
  {
    platform: { os: "darwin", arch: "arm64" },
    packageName: "@turbo/darwin-arm64",
    tarballName: "turbo-darwin-arm64-1.2.3-canary.4.tar.gz",
    dirName: "turbo-darwin-arm64",
    binaryName: "turbo",
    os: ["darwin"]
  },
  {
    platform: { os: "linux", arch: "x64" },
    packageName: "@turbo/linux-64",
    tarballName: "turbo-linux-x64-1.2.3-canary.4.tar.gz",
    dirName: "turbo-linux-x64",
    binaryName: "turbo",
    os: ["android", "linux"]
  },
  {
    platform: { os: "linux", arch: "arm64" },
    packageName: "@turbo/linux-arm64",
    tarballName: "turbo-linux-arm64-1.2.3-canary.4.tar.gz",
    dirName: "turbo-linux-arm64",
    binaryName: "turbo",
    os: ["android", "linux"]
  },
  {
    platform: { os: "windows", arch: "x64" },
    packageName: "@turbo/windows-64",
    tarballName: "turbo-windows-x64-1.2.3-canary.4.tar.gz",
    dirName: "turbo-windows-x64",
    binaryName: "turbo.exe",
    os: ["win32"]
  },
  {
    platform: { os: "windows", arch: "arm64" },
    packageName: "@turbo/windows-arm64",
    tarballName: "turbo-windows-arm64-1.2.3-canary.4.tar.gz",
    dirName: "turbo-windows-arm64",
    binaryName: "turbo.exe",
    os: ["win32"]
  }
];

describe("packPlatform", () => {
  it("packs executable platform archives with calculated package names for all supported targets", async () => {
    const srcDir = await createTempDir();
    const version = "1.2.3-canary.4";

    for (const expected of EXPECTED_PLATFORM_ARTIFACTS) {
      const { os, arch } = expected.platform;
      const binaryDir = path.join(srcDir, `dist-${os}-${arch}`);
      const binaryContent = `binary-${os}-${arch}`;
      await mkdir(binaryDir, { recursive: true });
      await writeFile(
        path.join(binaryDir, expected.binaryName),
        binaryContent,
        { mode: 0o644 }
      );

      const artifact = await operations.packPlatform({
        platform: expected.platform,
        version,
        srcDir,
        packagePrefix: "@turbo"
      });

      assert.deepEqual(artifact, {
        packageName: expected.packageName,
        version,
        tarball: path.join(srcDir, "dist", expected.tarballName)
      });

      const entries = await readArchive(artifact.tarball);
      const expectedPaths = [
        `${expected.dirName}/LICENSE`,
        `${expected.dirName}/README.md`,
        ...(os === "windows" ? [`${expected.dirName}/bin/turbo`] : []),
        `${expected.dirName}/bin/${expected.binaryName}`,
        `${expected.dirName}/package.json`
      ].sort();
      assert.deepEqual(
        entries.map((entry) => entry.path),
        expectedPaths
      );

      const binaryEntry = entries.find(
        (entry) =>
          entry.path === `${expected.dirName}/bin/${expected.binaryName}`
      );
      assert.ok(binaryEntry);
      assert.equal(binaryEntry.contents, binaryContent);
      const permissionDigits = ((binaryEntry.mode ?? 0) % 0o1000)
        .toString(8)
        .padStart(3, "0");
      assert.ok(
        [...permissionDigits].every((digit) => Number(digit) % 2 === 1),
        `expected executable mode bits, got 0o${permissionDigits}`
      );

      const packageJsonEntry = entries.find(
        (entry) => entry.path === `${expected.dirName}/package.json`
      );
      assert.ok(packageJsonEntry);
      const packageJson = JSON.parse(packageJsonEntry.contents) as Record<
        string,
        unknown
      >;
      assert.equal(packageJson.name, expected.packageName);
      assert.equal(packageJson.version, version);
      assert.deepEqual(packageJson.os, expected.os);
      assert.deepEqual(packageJson.cpu, [arch]);
      assert.deepEqual(packageJson.publishConfig, { access: "public" });
    }
  });

  it("supports custom packagePrefix, binaryName, srcDirPrefix, and description", async () => {
    const srcDir = await createTempDir();
    await mkdir(path.join(srcDir, "dist-gen-linux-x64"), { recursive: true });
    await writeFile(
      path.join(srcDir, "dist-gen-linux-x64", "turbo-gen"),
      "gen-binary"
    );

    const artifact = await operations.packPlatform({
      platform: { os: "linux", arch: "x64" },
      version: "2.0.0",
      srcDir,
      packagePrefix: "turbo",
      binaryName: "turbo-gen",
      srcDirPrefix: "dist-gen",
      description: "Custom generator binary"
    });

    assert.deepEqual(artifact, {
      packageName: "turbo-linux-64",
      version: "2.0.0",
      tarball: path.join(srcDir, "dist", "turbo-linux-x64-2.0.0.tar.gz")
    });

    const entries = await readArchive(artifact.tarball);
    const binaryEntry = entries.find(
      (entry) => entry.path === "turbo-linux-x64/bin/turbo-gen"
    );
    assert.equal(binaryEntry?.contents, "gen-binary");
    const packageJsonEntry = entries.find(
      (entry) => entry.path === "turbo-linux-x64/package.json"
    );
    assert.ok(packageJsonEntry);
    const packageJson = JSON.parse(packageJsonEntry.contents) as Record<
      string,
      unknown
    >;
    assert.equal(packageJson.name, "turbo-linux-64");
    assert.equal(packageJson.description, "Custom generator binary");
    assert.equal("publishConfig" in packageJson, false);
  });

  it("refuses unsafe version, prefix, binary name, or source prefix without writing files", async () => {
    const srcDir = await createTempDir();
    const cases: ReadonlyArray<{
      options: Parameters<typeof operations.packPlatform>[0];
      error: RegExp;
    }> = [
      {
        options: {
          platform: { os: "linux", arch: "x64" },
          version: "../../latest",
          srcDir
        },
        error: /Invalid version/
      },
      {
        options: {
          platform: { os: "linux", arch: "x64" },
          version: "1.0.0",
          srcDir,
          packagePrefix: "../evil"
        },
        error: /Invalid package prefix/
      },
      {
        options: {
          platform: { os: "linux", arch: "x64" },
          version: "1.0.0",
          srcDir,
          binaryName: "../turbo"
        },
        error: /Invalid binary name/
      },
      {
        options: {
          platform: { os: "linux", arch: "x64" },
          version: "1.0.0",
          srcDir,
          srcDirPrefix: "../dist"
        },
        error: /Invalid source directory prefix/
      }
    ];

    for (const { options, error } of cases) {
      await assert.rejects(operations.packPlatform(options), error);
    }
    assert.equal(existsSync(path.join(srcDir, "dist")), false);
  });

  it("fails without creating a tarball when the prebuilt binary is missing", async () => {
    const srcDir = await createTempDir();

    await assert.rejects(
      operations.packPlatform({
        platform: { os: "windows", arch: "arm64" },
        version: "1.0.0",
        srcDir,
        packagePrefix: "@turbo"
      }),
      (error: NodeJS.ErrnoException) => error.code === "ENOENT"
    );

    const distEntries = existsSync(path.join(srcDir, "dist"))
      ? await readdir(path.join(srcDir, "dist"))
      : [];
    assert.equal(
      distEntries.some((entry) => entry.endsWith(".tar.gz")),
      false
    );
  });
});

describe("validateNpmTag", () => {
  it("accepts valid dist-tags and rejects malformed tags", () => {
    for (const tag of ["latest", "canary", "release-2.x", "rc_1"]) {
      assert.doesNotThrow(() => validateNpmTag(tag));
    }
    for (const tag of [
      "",
      "-canary",
      "bad/tag",
      "../escape",
      "a".repeat(129)
    ]) {
      assert.throws(() => validateNpmTag(tag), /Invalid npm tag/);
    }
  });
});
