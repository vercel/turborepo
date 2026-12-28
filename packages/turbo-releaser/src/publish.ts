import path from "node:path";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFile, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import {
  mainReleasePackage,
  nativePackagePrefix,
  releaseBuildFilters,
  releasePackages,
  supportingReleasePackages,
  supportedPlatforms
} from "./config";
import { getVersionInfo } from "./version";
import { publishWithRetries } from "./npm";
import operations, { validateNpmTag } from "./operations";

const MANIFEST_FILE = "manifest.json";

export interface ReleaseManifest {
  version: string;
  npmTag: string;
  packages: readonly [
    ...Array<ManifestPackage>,
    ManifestPackage & { packageName: typeof mainReleasePackage.name }
  ];
}

export interface ManifestPackage {
  packageName: string;
  tarball: string;
  integrity: string;
  accessPublic: boolean;
}

function isManifestPackage(value: unknown): value is ManifestPackage {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.packageName === "string" &&
    typeof candidate.tarball === "string" &&
    typeof candidate.integrity === "string" &&
    typeof candidate.accessPublic === "boolean"
  );
}

export function parseReleaseManifest(raw: unknown): ReleaseManifest {
  if (typeof raw !== "object" || raw === null) {
    throw new Error("Release manifest must be a JSON object");
  }
  const candidate = raw as Record<string, unknown>;
  if (
    typeof candidate.version !== "string" ||
    typeof candidate.npmTag !== "string" ||
    !Array.isArray(candidate.packages) ||
    candidate.packages.length === 0 ||
    !candidate.packages.every(isManifestPackage)
  ) {
    throw new Error("Release manifest is missing required release metadata");
  }

  const packages = candidate.packages as Array<ManifestPackage>;
  const last = packages.at(-1);
  if (!last || last.packageName !== mainReleasePackage.name) {
    throw new Error(
      `Release manifest must publish ${mainReleasePackage.name} last (found ${last?.packageName ?? "none"})`
    );
  }
  const preceding = packages.slice(0, -1);
  if (
    preceding.some(({ packageName }) => packageName === mainReleasePackage.name)
  ) {
    throw new Error(
      `Release manifest lists ${mainReleasePackage.name} more than once`
    );
  }

  const mainEntry: ManifestPackage & {
    packageName: typeof mainReleasePackage.name;
  } = {
    ...last,
    packageName: mainReleasePackage.name
  };

  return {
    version: candidate.version,
    npmTag: candidate.npmTag,
    packages: [...preceding, mainEntry]
  };
}

export async function writeReleaseManifest(
  tarballsDir: string,
  manifest: ReleaseManifest
): Promise<void> {
  const validated = parseReleaseManifest(manifest);
  await writeFile(
    path.join(tarballsDir, MANIFEST_FILE),
    `${JSON.stringify(validated, null, 2)}\n`
  );
}

export async function readReleaseManifest(
  tarballsDir: string
): Promise<ReleaseManifest> {
  const raw: unknown = JSON.parse(
    await readFile(path.join(tarballsDir, MANIFEST_FILE), "utf8")
  );
  return parseReleaseManifest(raw);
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
}

const defaultPackDependencies: PackReleaseDependencies = {
  run: (command, args, options) => execFileSync(command, args, options),
  packPlatform: operations.packPlatform
};

const defaultPublishDependencies: PublishReleaseDependencies = {
  publishWithRetries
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
    ...supportingReleasePackages.map((releasePackage) => ({
      packageName: releasePackage.name,
      source: path.join(root, `${releasePackage.tarball}-${version}.tgz`),
      accessPublic: false
    }))
  ];

  await rm(tarballsDir, { recursive: true, force: true });
  await mkdir(tarballsDir, { recursive: true });
  const supportingEntries: Array<ManifestPackage> = [];
  for (const { packageName, source, accessPublic } of tarballs) {
    const tarball = path.basename(source);
    await copyFile(source, path.join(tarballsDir, tarball));
    supportingEntries.push({
      packageName,
      tarball,
      integrity: integrityOf(new Uint8Array(await readFile(source))),
      accessPublic
    });
  }

  const mainSource = path.join(
    root,
    `${mainReleasePackage.tarball}-${version}.tgz`
  );
  const mainTarball = path.basename(mainSource);
  await copyFile(mainSource, path.join(tarballsDir, mainTarball));
  const mainEntry: ManifestPackage & {
    packageName: typeof mainReleasePackage.name;
  } = {
    packageName: mainReleasePackage.name,
    tarball: mainTarball,
    integrity: integrityOf(new Uint8Array(await readFile(mainSource))),
    accessPublic: false
  };

  const manifest: ReleaseManifest = {
    version,
    npmTag,
    packages: [...supportingEntries, mainEntry]
  };
  await writeReleaseManifest(tarballsDir, manifest);
  console.log(
    `Packed ${manifest.packages.length} tarballs into ${tarballsDir}`
  );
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
  const { version, npmTag, packages } = await readReleaseManifest(directory);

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
