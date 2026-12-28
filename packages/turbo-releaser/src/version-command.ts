import path from "node:path";
import { execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import semver from "semver";
import { spawnNpm } from "./npm";
import {
  selectReleaseVersion,
  type ReleaseStateDependencies
} from "./release-state";

function defaultDependencies(versionPath: string): ReleaseStateDependencies {
  const cwd = path.dirname(path.resolve(versionPath));
  return {
    spawn: spawnNpm,
    tagExists: (tag) =>
      execFileSync(
        "git",
        ["ls-remote", "--tags", "origin", `refs/tags/${tag}`],
        { cwd, encoding: "utf8" }
      ).trim().length > 0
  };
}

export async function updateVersion({
  versionPath,
  increment,
  tagOverride,
  checkRegistry = false,
  dependencies = defaultDependencies(versionPath)
}: {
  versionPath: string;
  increment: semver.ReleaseType;
  tagOverride?: string;
  // Verify the release against npm and the release tags before choosing the
  // version. Only the release itself wants this, not later version bumps.
  checkRegistry?: boolean;
  dependencies?: ReleaseStateDependencies;
}) {
  const [currentVersion] = (await readFile(versionPath, "utf8")).split("\n");
  const identifier = increment.startsWith("pre") ? "canary" : "latest";
  const requestedVersion = semver.inc(currentVersion, increment, identifier);
  if (!requestedVersion) {
    throw new Error(`Unable to increment invalid version: ${currentVersion}`);
  }

  const { version, skippedVersions } = checkRegistry
    ? selectReleaseVersion(requestedVersion, dependencies)
    : { version: requestedVersion, skippedVersions: [] };

  const parsed = semver.parse(version);
  const npmTag = tagOverride || parsed?.prerelease[0] || "latest";
  await writeFile(versionPath, `${version}\n${npmTag}\n`);

  console.log(`New version: ${version}`);
  return { version, npmTag, skippedVersions };
}
