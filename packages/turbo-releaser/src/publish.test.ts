import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync, writeFileSync } from "node:fs";
import {
  cp,
  mkdir,
  mkdtemp,
  readFile,
  rm,
  unlink,
  writeFile
} from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { after, afterEach, before, describe, it, mock } from "node:test";
import * as tar from "tar";
import {
  NPM_OUTPUT_BUFFER_BYTES,
  publishWithRetries,
  type NpmSpawn
} from "./npm";
import operations from "./operations";
import { packRelease, publishRelease } from "./publish";
import type { Platform } from "./types";

const EXPECTED_NPM_REGISTRY = "https://registry.npmjs.org";

const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((directory) => rm(directory, { recursive: true, force: true }))
  );
});

const EXPECTED_NATIVE_PLATFORMS: ReadonlyArray<{
  platform: Platform;
  packageName: string;
  tarball: string;
  binaryName: string;
}> = [
  {
    platform: { os: "darwin", arch: "x64" },
    packageName: "@turbo/darwin-64",
    tarball: "turbo-darwin-x64-1.2.3.tar.gz",
    binaryName: "turbo"
  },
  {
    platform: { os: "darwin", arch: "arm64" },
    packageName: "@turbo/darwin-arm64",
    tarball: "turbo-darwin-arm64-1.2.3.tar.gz",
    binaryName: "turbo"
  },
  {
    platform: { os: "linux", arch: "x64" },
    packageName: "@turbo/linux-64",
    tarball: "turbo-linux-x64-1.2.3.tar.gz",
    binaryName: "turbo"
  },
  {
    platform: { os: "linux", arch: "arm64" },
    packageName: "@turbo/linux-arm64",
    tarball: "turbo-linux-arm64-1.2.3.tar.gz",
    binaryName: "turbo"
  },
  {
    platform: { os: "windows", arch: "x64" },
    packageName: "@turbo/windows-64",
    tarball: "turbo-windows-x64-1.2.3.tar.gz",
    binaryName: "turbo.exe"
  },
  {
    platform: { os: "windows", arch: "arm64" },
    packageName: "@turbo/windows-arm64",
    tarball: "turbo-windows-arm64-1.2.3.tar.gz",
    binaryName: "turbo.exe"
  }
];

const EXPECTED_WORKSPACE_PACKAGES: ReadonlyArray<{
  packageName: string;
  directory: string;
  tarball: string;
}> = [
  {
    packageName: "create-turbo",
    directory: "packages/create-turbo",
    tarball: "create-turbo-1.2.3.tgz"
  },
  {
    packageName: "@turbo/codemod",
    directory: "packages/turbo-codemod",
    tarball: "turbo-codemod-1.2.3.tgz"
  },
  {
    packageName: "turbo-ignore",
    directory: "packages/turbo-ignore",
    tarball: "turbo-ignore-1.2.3.tgz"
  },
  {
    packageName: "@turbo/workspaces",
    directory: "packages/turbo-workspaces",
    tarball: "turbo-workspaces-1.2.3.tgz"
  },
  {
    packageName: "@turbo/gen",
    directory: "packages/turbo-gen",
    tarball: "turbo-gen-1.2.3.tgz"
  },
  {
    packageName: "eslint-plugin-turbo",
    directory: "packages/eslint-plugin-turbo",
    tarball: "eslint-plugin-turbo-1.2.3.tgz"
  },
  {
    packageName: "eslint-config-turbo",
    directory: "packages/eslint-config-turbo",
    tarball: "eslint-config-turbo-1.2.3.tgz"
  },
  {
    packageName: "@turbo/types",
    directory: "packages/turbo-types",
    tarball: "turbo-types-1.2.3.tgz"
  },
  {
    packageName: "turbo",
    directory: "packages/turbo",
    tarball: "turbo-1.2.3.tgz"
  }
];

const EXPECTED_RELEASE_PLAN: ReadonlyArray<{
  packageName: string;
  tarball: string;
  accessPublic: boolean;
}> = [
  ...EXPECTED_NATIVE_PLATFORMS.map(({ packageName, tarball }) => ({
    packageName,
    tarball,
    accessPublic: true
  })),
  ...EXPECTED_WORKSPACE_PACKAGES.map(({ packageName, tarball }) => ({
    packageName,
    tarball,
    accessPublic: false
  }))
];

async function createRepoFixture({
  versionFile = "1.2.3\ncanary\n",
  platforms = EXPECTED_NATIVE_PLATFORMS,
  trackCleanup = true
}: {
  versionFile?: string;
  platforms?: ReadonlyArray<(typeof EXPECTED_NATIVE_PLATFORMS)[number]>;
  trackCleanup?: boolean;
} = {}) {
  const root = await mkdtemp(path.join(tmpdir(), "turbo-releaser-publish-"));
  if (trackCleanup) {
    tempDirectories.push(root);
  }
  await writeFile(path.join(root, "version.txt"), versionFile);

  for (const { platform, binaryName } of platforms) {
    const binaryDir = path.join(
      root,
      "release-artifacts",
      `dist-${platform.os}-${platform.arch}`
    );
    await mkdir(binaryDir, { recursive: true });
    await writeFile(
      path.join(binaryDir, binaryName),
      `prebuilt-${platform.os}-${platform.arch}`
    );
  }

  const run = mock.fn(
    (command: string, _args: Array<string>, options: { cwd: string }) => {
      if (command !== "pnpm") {
        return;
      }
      const workspacePackage = EXPECTED_WORKSPACE_PACKAGES.find(
        ({ directory }) => path.join(root, directory) === options.cwd
      );
      assert.ok(workspacePackage, `unexpected pnpm cwd: ${options.cwd}`);
      writeFileSync(
        path.join(root, workspacePackage.tarball),
        `${workspacePackage.packageName} tarball`
      );
    }
  );

  return {
    root,
    tarballsDir: path.join(root, "release-tarballs"),
    run
  };
}

async function packFixture(trackCleanup = true) {
  const { root, tarballsDir, run } = await createRepoFixture({ trackCleanup });
  const manifest = await packRelease({
    repoRoot: root,
    artifactsDir: "release-artifacts",
    versionPath: "version.txt",
    outDir: "release-tarballs",
    dependencies: { run, packPlatform: operations.packPlatform }
  });
  return { root, tarballsDir, manifest, run };
}

function createFakeNpmPublishDependency() {
  const calls: Array<{ args: Array<string> }> = [];
  const spawn: NpmSpawn = (command, args, options) => {
    assert.equal(command, "npm");
    assert.deepEqual(options, {
      encoding: "utf8",
      maxBuffer: NPM_OUTPUT_BUFFER_BYTES
    });
    calls.push({ args: [...args] });
    if (args[0] === "view") {
      return { status: 1, stdout: "", stderr: "npm error code E404" };
    }
    return { status: 0, stdout: "published", stderr: "" };
  };

  return {
    calls,
    views: () => calls.filter(({ args }) => args[0] === "view"),
    publishes: () => calls.filter(({ args }) => args[0] === "publish"),
    publishWithRetries: (options: Parameters<typeof publishWithRetries>[0]) =>
      publishWithRetries({
        ...options,
        dependencies: { spawn, wait: async () => undefined }
      })
  };
}

async function readArchivePackageName(tarballPath: string): Promise<string> {
  let packageName = "";
  await tar.list({
    file: tarballPath,
    onReadEntry(entry) {
      if (!entry.path.endsWith("/package.json")) {
        return;
      }
      const chunks: Array<Uint8Array> = [];
      entry.on("data", (chunk: Buffer) => {
        chunks.push(new Uint8Array(chunk));
      });
      entry.on("end", () => {
        const parsed = JSON.parse(
          Buffer.concat(chunks).toString("utf8")
        ) as Record<string, unknown>;
        if (typeof parsed.name === "string") {
          packageName = parsed.name;
        }
      });
    }
  });
  return packageName;
}

describe("packRelease", () => {
  it("builds supporting packages, packs real platform archives, and records the release manifest in publish order", async () => {
    const { root, tarballsDir, manifest, run } = await packFixture();

    assert.deepEqual(run.mock.calls[0].arguments.slice(0, 2), [
      "turbo",
      [
        "run",
        "build",
        "copy-schema",
        "--filter=create-turbo",
        "--filter=@turbo/codemod",
        "--filter=turbo-ignore",
        "--filter=@turbo/workspaces",
        "--filter=@turbo/gen",
        "--filter=eslint-plugin-turbo",
        "--filter=eslint-config-turbo",
        "--filter=@turbo/types"
      ]
    ]);
    assert.deepEqual(
      run.mock.calls
        .slice(1)
        .map(({ arguments: [command, args, options] }) => ({
          command,
          args,
          cwd: options.cwd
        })),
      EXPECTED_WORKSPACE_PACKAGES.map(({ directory }) => ({
        command: "pnpm",
        args: ["pack", `--pack-destination=${root}`],
        cwd: path.join(root, directory)
      }))
    );

    assert.deepEqual(
      JSON.parse(
        await readFile(path.join(tarballsDir, "manifest.json"), "utf8")
      ),
      manifest
    );
    assert.equal(manifest.version, "1.2.3");
    assert.equal(manifest.npmTag, "canary");
    assert.deepEqual(
      manifest.packages.map(({ packageName, tarball, accessPublic }) => ({
        packageName,
        tarball,
        accessPublic
      })),
      EXPECTED_RELEASE_PLAN
    );

    for (const { tarball, integrity } of manifest.packages) {
      const contents = await readFile(path.join(tarballsDir, tarball));
      assert.equal(
        integrity,
        `sha512-${createHash("sha512").update(new Uint8Array(contents)).digest("base64")}`
      );
    }

    for (const { packageName, tarball } of EXPECTED_NATIVE_PLATFORMS) {
      assert.equal(
        await readArchivePackageName(path.join(tarballsDir, tarball)),
        packageName
      );
    }
  });

  it("refuses an invalid npm tag before running builds or writing output", async () => {
    const { root, tarballsDir, run } = await createRepoFixture({
      versionFile: "1.2.3\n../bad\n"
    });

    await assert.rejects(
      packRelease({
        repoRoot: root,
        artifactsDir: "release-artifacts",
        versionPath: "version.txt",
        outDir: "release-tarballs",
        dependencies: { run, packPlatform: operations.packPlatform }
      }),
      /Invalid npm tag/
    );
    assert.equal(run.mock.callCount(), 0);
    assert.equal(existsSync(tarballsDir), false);
  });

  it("refuses packing when a platform binary is missing without writing a manifest", async () => {
    const { root, tarballsDir, run } = await createRepoFixture({
      platforms: EXPECTED_NATIVE_PLATFORMS.slice(0, -1)
    });

    await assert.rejects(
      packRelease({
        repoRoot: root,
        artifactsDir: "release-artifacts",
        versionPath: "version.txt",
        outDir: "release-tarballs",
        dependencies: { run, packPlatform: operations.packPlatform }
      }),
      (error: NodeJS.ErrnoException) => error.code === "ENOENT"
    );
    assert.equal(
      run.mock.calls.filter(({ arguments: args }) => args[0] === "pnpm").length,
      0
    );
    assert.equal(existsSync(tarballsDir), false);
  });
});

describe("publishRelease", () => {
  let packedFixture: Awaited<ReturnType<typeof packFixture>>;

  before(async () => {
    packedFixture = await packFixture(false);
  });

  after(async () => {
    await rm(packedFixture.root, { recursive: true, force: true });
  });

  async function copyTarballsDir() {
    const dir = await mkdtemp(path.join(tmpdir(), "turbo-releaser-copy-"));
    tempDirectories.push(dir);
    await cp(packedFixture.tarballsDir, dir, { recursive: true });
    return dir;
  }

  it("publishes all packed tarballs through the npm transport in order with turbo last", async () => {
    const tarballsDir = await copyTarballsDir();
    const transport = createFakeNpmPublishDependency();

    await publishRelease({
      tarballsDir,
      dependencies: { publishWithRetries: transport.publishWithRetries }
    });

    assert.deepEqual(
      transport.views().map(({ args }) => args[1]),
      EXPECTED_RELEASE_PLAN.map(({ packageName }) => `${packageName}@1.2.3`)
    );
    assert.deepEqual(
      transport.publishes().map(({ args }) => args),
      EXPECTED_RELEASE_PLAN.map(({ tarball, accessPublic }) => [
        "publish",
        "-ddd",
        "--registry",
        EXPECTED_NPM_REGISTRY,
        "--tag",
        "canary",
        path.join(tarballsDir, tarball),
        ...(accessPublic ? ["--access", "public"] : [])
      ])
    );
  });

  it("verifies all tarballs without calling npm during a dry run and still rejects tampering", async () => {
    const tarballsDir = await copyTarballsDir();
    const transport = createFakeNpmPublishDependency();

    await publishRelease({
      tarballsDir,
      skipPublish: true,
      dependencies: { publishWithRetries: transport.publishWithRetries }
    });
    assert.equal(transport.calls.length, 0);

    await writeFile(path.join(tarballsDir, "turbo-1.2.3.tgz"), "tampered");
    await assert.rejects(
      publishRelease({
        tarballsDir,
        skipPublish: true,
        dependencies: { publishWithRetries: transport.publishWithRetries }
      }),
      /turbo-1\.2\.3\.tgz does not match the integrity recorded for turbo/
    );
    assert.equal(transport.calls.length, 0);
  });

  it("publishes nothing when a tarball changed or is missing after packing", async () => {
    const tamperedDir = await copyTarballsDir();
    const missingDir = await copyTarballsDir();

    const transport = createFakeNpmPublishDependency();
    await writeFile(path.join(tamperedDir, "turbo-1.2.3.tgz"), "rebuilt");
    await assert.rejects(
      publishRelease({
        tarballsDir: tamperedDir,
        dependencies: { publishWithRetries: transport.publishWithRetries }
      }),
      /turbo-1\.2\.3\.tgz does not match the integrity recorded for turbo/
    );

    await unlink(path.join(missingDir, "create-turbo-1.2.3.tgz"));
    await assert.rejects(
      publishRelease({
        tarballsDir: missingDir,
        dependencies: { publishWithRetries: transport.publishWithRetries }
      }),
      (error: NodeJS.ErrnoException) => error.code === "ENOENT"
    );
    assert.equal(transport.calls.length, 0);
  });

  it("rejects misordered, duplicate-main, or malformed manifests without calling npm", async () => {
    const { manifest } = packedFixture;
    const transport = createFakeNpmPublishDependency();
    const mainEntry = manifest.packages.at(-1);
    assert.ok(mainEntry);

    const invalidManifests: ReadonlyArray<{
      payload: unknown;
      error: RegExp;
    }> = [
      {
        payload: { ...manifest, packages: manifest.packages.toReversed() },
        error: /Release manifest must publish turbo last/
      },
      {
        payload: { ...manifest, packages: [mainEntry, ...manifest.packages] },
        error: /Release manifest lists turbo more than once/
      },
      {
        payload: { version: manifest.version, packages: [] },
        error: /missing required release metadata/
      }
    ];

    for (const { payload, error } of invalidManifests) {
      const caseDir = await copyTarballsDir();
      await writeFile(
        path.join(caseDir, "manifest.json"),
        JSON.stringify(payload)
      );

      await assert.rejects(
        publishRelease({
          tarballsDir: caseDir,
          dependencies: { publishWithRetries: transport.publishWithRetries }
        }),
        error
      );
    }
    assert.equal(transport.calls.length, 0);
  });
});
