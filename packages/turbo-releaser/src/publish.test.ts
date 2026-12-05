import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import path from "node:path";
import { afterEach, describe, it, mock } from "node:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { releasePackages, supportedPlatforms } from "./config";
import { getNativePackageName } from "./native";
import { packRelease, publishRelease } from "./publish";
import { releasePackageNames } from "./release-state";
import type operations from "./operations";
import type { publishWithRetries } from "./npm";

const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((directory) => rm(directory, { recursive: true, force: true }))
  );
});

// Packs a release whose build tools are replaced by ones that write a small
// file wherever the real tool would leave a tarball.
async function packFixture(versionFile = "1.2.3\ncanary\n") {
  const root = await mkdtemp(path.join(tmpdir(), "turbo-releaser-publish-"));
  tempDirectories.push(root);
  await writeFile(path.join(root, "version.txt"), versionFile);
  const version = versionFile.split("\n")[0];

  const run = mock.fn(
    (command: string, _args: Array<string>, options: { cwd: string }) => {
      if (command !== "pnpm") {
        return;
      }
      const releasePackage = releasePackages.find(
        ({ directory }) => path.join(root, directory) === options.cwd
      );
      assert.ok(releasePackage);
      return writeFile(
        path.join(root, `${releasePackage.tarball}-${version}.tgz`),
        `${releasePackage.name} tarball`
      );
    }
  );
  const pack = mock.fn(
    async ({ platform }: Parameters<typeof operations.packPlatform>[0]) => {
      const packageName = getNativePackageName("@turbo", platform);
      const tarball = path.join(
        root,
        `turbo-${platform.os}-${platform.arch}-${version}.tar.gz`
      );
      await writeFile(tarball, `${packageName} tarball`);
      return { packageName, version, tarball };
    }
  );

  const manifest = await packRelease({
    repoRoot: root,
    artifactsDir: "release-artifacts",
    versionPath: "version.txt",
    outDir: "release-tarballs",
    dependencies: { run, packPlatform: pack }
  });

  return {
    root,
    tarballsDir: path.join(root, "release-tarballs"),
    manifest,
    run,
    pack
  };
}

function recordPublishes() {
  return mock.fn((_options: Parameters<typeof publishWithRetries>[0]) =>
    Promise.resolve()
  );
}

function trustAll() {
  return mock.fn((_packageNames: Array<string>) =>
    Promise.resolve("verified" as const)
  );
}

describe("packRelease", () => {
  it("builds and packs every package", async () => {
    const { root, run, pack } = await packFixture();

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
        "--filter=@turbo/types",
        "--filter=@turbo/trace"
      ]
    ]);
    assert.deepEqual(
      pack.mock.calls.map(({ arguments: args }) => args[0].platform),
      supportedPlatforms
    );
    assert.equal(
      pack.mock.calls[0].arguments[0].srcDir,
      path.join(root, "release-artifacts")
    );
    assert.equal(run.mock.callCount(), releasePackages.length + 1);
  });

  it("records every tarball in publish order with its integrity", async () => {
    const { tarballsDir, manifest } = await packFixture();

    assert.deepEqual(
      JSON.parse(
        await readFile(path.join(tarballsDir, "manifest.json"), "utf8")
      ),
      manifest
    );
    assert.equal(manifest.version, "1.2.3");
    assert.equal(manifest.npmTag, "canary");
    assert.deepEqual(
      manifest.packages.map(({ packageName }) => packageName),
      releasePackageNames()
    );
    for (const { tarball, integrity } of manifest.packages) {
      const contents = await readFile(path.join(tarballsDir, tarball));
      assert.equal(
        integrity,
        `sha512-${createHash("sha512").update(new Uint8Array(contents)).digest("base64")}`
      );
    }
  });
});

describe("publishRelease", () => {
  it("publishes the packed tarballs in order, turbo last", async () => {
    const { tarballsDir } = await packFixture();
    const publish = recordPublishes();

    await publishRelease({
      tarballsDir,
      dependencies: {
        publishWithRetries: publish,
        verifyTrustedPublishers: trustAll()
      }
    });

    const published = publish.mock.calls.map(({ arguments: args }) => args[0]);
    assert.deepEqual(
      published.map(({ packageName }) => packageName),
      releasePackageNames()
    );
    assert.equal(published.at(-1)?.packageName, "turbo");
    assert.equal(
      published.at(-1)?.tarball,
      path.join(tarballsDir, "turbo-1.2.3.tgz")
    );
    assert.ok(
      published.every(
        ({ version, npmTag }) => version === "1.2.3" && npmTag === "canary"
      )
    );
    // Native packages are scoped and need public access; the rest keep the
    // access their package.json asks for.
    assert.deepEqual(
      published.map(({ accessPublic }) => accessPublic),
      releasePackageNames().map((_, index) => index < supportedPlatforms.length)
    );
  });

  it("verifies the tarballs without publishing during a dry run", async () => {
    const { tarballsDir } = await packFixture();
    const publish = recordPublishes();

    await publishRelease({
      tarballsDir,
      skipPublish: true,
      dependencies: {
        publishWithRetries: publish,
        verifyTrustedPublishers: trustAll()
      }
    });

    assert.equal(publish.mock.callCount(), 0);
  });

  it("checks the trusted publisher of every package, also during a dry run", async () => {
    const { tarballsDir } = await packFixture();

    for (const skipPublish of [false, true]) {
      const verify = trustAll();
      await publishRelease({
        tarballsDir,
        skipPublish,
        dependencies: {
          publishWithRetries: recordPublishes(),
          verifyTrustedPublishers: verify
        }
      });

      assert.deepEqual(
        verify.mock.calls.map(({ arguments: args }) => args[0]),
        [releasePackageNames()]
      );
    }
  });

  it("publishes nothing when npm would refuse one of the packages", async () => {
    const { tarballsDir } = await packFixture();
    const publish = recordPublishes();

    await assert.rejects(
      publishRelease({
        tarballsDir,
        dependencies: {
          publishWithRetries: publish,
          verifyTrustedPublishers: () =>
            Promise.reject(
              new Error("not a trusted publisher of: @turbo/trace")
            )
        }
      }),
      /not a trusted publisher of: @turbo\/trace/
    );
    assert.equal(publish.mock.callCount(), 0);
  });

  it("publishes nothing when a tarball changed after it was packed", async () => {
    const { tarballsDir } = await packFixture();
    const publish = recordPublishes();
    await writeFile(path.join(tarballsDir, "turbo-1.2.3.tgz"), "rebuilt");

    await assert.rejects(
      publishRelease({
        tarballsDir,
        dependencies: {
          publishWithRetries: publish,
          verifyTrustedPublishers: trustAll()
        }
      }),
      /turbo-1\.2\.3\.tgz does not match the integrity recorded for turbo/
    );
    assert.equal(publish.mock.callCount(), 0);
  });
});
