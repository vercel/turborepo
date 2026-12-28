import semver from "semver";
import { getNativePackageName } from "./native";
import {
  mainReleasePackage,
  nativePackagePrefix,
  supportingReleasePackages,
  supportedPlatforms
} from "./config";
import {
  NOT_FOUND_ERROR,
  NPM_OUTPUT_BUFFER_BYTES,
  NPM_REGISTRY,
  type NpmSpawn
} from "./npm";

const MAX_SKIPPED_VERSIONS = 3;

export interface ReleaseStateDependencies {
  spawn: NpmSpawn;
  tagExists: (tag: string) => boolean;
}

export interface PublishOrder {
  readonly native: ReadonlyArray<string>;
  readonly supporting: ReadonlyArray<string>;
  readonly main: typeof mainReleasePackage.name;
}

export function publishOrder(): PublishOrder {
  return {
    native: supportedPlatforms.map((platform) =>
      getNativePackageName(nativePackagePrefix, platform)
    ),
    supporting: supportingReleasePackages.map(({ name }) => name),
    main: mainReleasePackage.name
  };
}

export function releasePackageNames(): readonly [
  ...Array<string>,
  typeof mainReleasePackage.name
] {
  const order = publishOrder();
  return [...order.native, ...order.supporting, order.main];
}

// Returns undefined when the package has never been published.
function publishedVersions(
  packageName: string,
  spawn: NpmSpawn
): Array<string> | undefined {
  const result = spawn(
    "npm",
    ["view", packageName, "versions", "--json", "--registry", NPM_REGISTRY],
    { encoding: "utf8", maxBuffer: NPM_OUTPUT_BUFFER_BYTES }
  );
  if (result.status !== 0 || result.error) {
    const output = `${result.stdout ?? ""}\n${result.stderr ?? ""}`;
    if (NOT_FOUND_ERROR.test(output)) {
      return undefined;
    }
    throw new Error(
      `Unable to read the published versions of ${packageName} from npm (status ${result.status ?? "unknown"})`,
      { cause: result.error }
    );
  }

  let versions: unknown;
  try {
    versions = JSON.parse(result.stdout ?? "");
  } catch (error) {
    throw new Error(`npm returned invalid versions for ${packageName}`, {
      cause: error
    });
  }
  // npm prints a bare string for a package with exactly one version.
  const list = typeof versions === "string" ? [versions] : versions;
  if (
    !Array.isArray(list) ||
    list.some((version) => typeof version !== "string")
  ) {
    throw new Error(`npm returned invalid versions for ${packageName}`);
  }
  return list as Array<string>;
}

// Picks the version to release, starting from the one version.txt asks for.
//
// npm versions are immutable, so a version that a stopped release left on npm
// can only be finished from that release's own tarballs. A new release moves
// past such a prerelease version; it refuses to move past a stable one.
export function selectReleaseVersion(
  requestedVersion: string,
  dependencies: ReleaseStateDependencies
): { version: string; skippedVersions: Array<string> } {
  const packages = releasePackageNames().map((packageName) => ({
    packageName,
    versions: publishedVersions(packageName, dependencies.spawn)
  }));

  const unpublishable = packages
    .filter(({ versions }) => versions === undefined)
    .map(({ packageName }) => packageName);
  if (unpublishable.length > 0) {
    throw new Error(
      `Not on npm yet: ${unpublishable.join(", ")}. npm trusted publishing cannot create a package, so the release would fail with ENEEDAUTH after publishing the packages before it. Publish each of these once by hand and configure its trusted publisher, or remove it from the release.`
    );
  }

  const skippedVersions: Array<string> = [];
  let version = requestedVersion;
  for (;;) {
    if (dependencies.tagExists(`v${version}`)) {
      throw new Error(
        `Tag v${version} already exists. ${version} was released, so version.txt is behind: merge its release PR before releasing again.`
      );
    }

    const candidate = version;
    const published = packages
      .filter(({ versions }) => versions?.includes(candidate))
      .map(({ packageName }) => packageName);
    if (published.length === 0) {
      return { version, skippedVersions };
    }

    const prerelease = semver.prerelease(version);
    if (!prerelease) {
      throw new Error(
        `${version} has no release tag but is already on npm for ${published.join(", ")}. A stable version is never skipped. Finish it by re-running the failed jobs of the release run that published it.`
      );
    }
    if (skippedVersions.length === MAX_SKIPPED_VERSIONS) {
      throw new Error(
        `${MAX_SKIPPED_VERSIONS} versions after ${requestedVersion} are already on npm without a release tag. Refusing to skip further.`
      );
    }

    console.log(
      `${version} has no release tag but is already on npm for ${published.join(", ")}. Skipping it.`
    );
    skippedVersions.push(version);
    const next = semver.inc(version, "prerelease", String(prerelease[0]));
    if (!next) {
      throw new Error(`Unable to increment invalid version: ${version}`);
    }
    version = next;
  }
}
