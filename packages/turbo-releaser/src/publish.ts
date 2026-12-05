import path from "node:path";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFile, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import {
  nativePackagePrefix,
  releaseBuildFilters,
  releasePackages,
  supportedPlatforms
} from "./config";
import { getVersionInfo } from "./version";
import { publishWithRetries } from "./npm";
import { verifyTrustedPublishers } from "./trusted-publisher";
import operations, { validateNpmTag } from "./operations";

const MANIFEST_FILE = "manifest.json";

// Describes the tarballs of one release, in publish order. Packing writes it
// and publishing reads it, so a publish that is run again sends the same
// bytes as the first attempt.
interface ReleaseManifest {
  version: string;
  npmTag: string;
  packages: Array<ManifestPackage>;
}

interface ManifestPackage {
  packageName: string;
  // File name inside the tarballs directory.
  tarball: string;
  integrity: string;
  accessPublic: boolean;
}

interface PackReleaseDependencies {
  run: (
    command: string,
    args: Array<string>,
    options: { cwd: string; stdio: "inherit" }
  ) => unknown;
  packPlatform: typeof operations.packPlatform;
}

interface PublishReleaseDependencies {
  publishWithRetries: typeof publishWithRetries;
  verifyTrustedPublishers: (
    packageNames: Array<string>
  ) => Promise<"verified" | "skipped">;
}

const defaultPackDependencies: PackReleaseDependencies = {
  run: (command, args, options) => execFileSync(command, args, options),
  packPlatform: operations.packPlatform
};

const defaultPublishDependencies: PublishReleaseDependencies = {
  publishWithRetries,
  verifyTrustedPublishers
};

function integrityOf(contents: Uint8Array) {
  return `sha512-${createHash("sha512").update(contents).digest("base64")}`;
}

export async function packRelease({
  repoRoot,
  artifactsDir,
  versionPath,
  outDir,
  dependencies = defaultPackDependencies
}: {
  repoRoot: string;
  artifactsDir: string;
  versionPath: string;
  outDir: string;
  dependencies?: PackReleaseDependencies;
}) {
  const root = path.resolve(repoRoot);
  const artifacts = path.resolve(root, artifactsDir);
  const tarballsDir = path.resolve(root, outDir);
  const { version, npmTag } = await getVersionInfo(
    path.resolve(root, versionPath)
  );
  validateNpmTag(npmTag);

  dependencies.run(
    "turbo",
    [
      "run",
      "build",
      "copy-schema",
      ...releaseBuildFilters.map((name) => `--filter=${name}`)
    ],
    { cwd: root, stdio: "inherit" }
  );

  const nativeArtifacts = [];
  for (const platform of supportedPlatforms) {
    nativeArtifacts.push(
      await dependencies.packPlatform({
        platform,
        version,
        packagePrefix: nativePackagePrefix,
        srcDir: artifacts
      })
    );
  }

  for (const releasePackage of releasePackages) {
    dependencies.run("pnpm", ["pack", `--pack-destination=${root}`], {
      cwd: path.join(root, releasePackage.directory),
      stdio: "inherit"
    });
  }

  const tarballs = [
    ...nativeArtifacts.map(({ packageName, tarball }) => ({
      packageName,
      source: tarball,
      accessPublic: true
    })),
    ...releasePackages.map((releasePackage) => ({
      packageName: releasePackage.name,
      source: path.join(root, `${releasePackage.tarball}-${version}.tgz`),
      accessPublic: false
    }))
  ];

  await rm(tarballsDir, { recursive: true, force: true });
  await mkdir(tarballsDir, { recursive: true });
  const packages: Array<ManifestPackage> = [];
  for (const { packageName, source, accessPublic } of tarballs) {
    const tarball = path.basename(source);
    await copyFile(source, path.join(tarballsDir, tarball));
    packages.push({
      packageName,
      tarball,
      integrity: integrityOf(new Uint8Array(await readFile(source))),
      accessPublic
    });
  }

  const manifest: ReleaseManifest = { version, npmTag, packages };
  await writeFile(
    path.join(tarballsDir, MANIFEST_FILE),
    `${JSON.stringify(manifest, null, 2)}\n`
  );
  console.log(`Packed ${packages.length} tarballs into ${tarballsDir}`);
  return manifest;
}

export async function publishRelease({
  tarballsDir,
  skipPublish = false,
  dependencies = defaultPublishDependencies
}: {
  tarballsDir: string;
  skipPublish?: boolean;
  dependencies?: PublishReleaseDependencies;
}) {
  const directory = path.resolve(tarballsDir);
  const { version, npmTag, packages }: ReleaseManifest = JSON.parse(
    await readFile(path.join(directory, MANIFEST_FILE), "utf8")
  );

  // Check every tarball before publishing any, so a damaged download stops
  // the release while npm is still untouched.
  for (const { packageName, tarball, integrity } of packages) {
    const contents = new Uint8Array(
      await readFile(path.join(directory, tarball))
    );
    if (integrityOf(contents) !== integrity) {
      throw new Error(
        `${tarball} does not match the integrity recorded for ${packageName} when it was packed`
      );
    }
  }

  // Likewise, check that npm will let this workflow publish every package
  // before publishing any. A dry run checks it too: it is the one way to try
  // a new package's trusted publisher without releasing.
  await dependencies.verifyTrustedPublishers(
    packages.map(({ packageName }) => packageName)
  );

  if (skipPublish) {
    console.log(
      `Verified ${packages.length} tarballs for ${version}. Skipping publish.`
    );
    return;
  }

  for (const { packageName, tarball, accessPublic } of packages) {
    await dependencies.publishWithRetries({
      packageName,
      version,
      tarball: path.join(directory, tarball),
      npmTag,
      accessPublic
    });
  }
}
