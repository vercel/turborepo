#!/usr/bin/env node

import { appendFileSync } from "node:fs";
import { Command } from "commander";
import { packRelease, publishRelease } from "./publish";
import { updateVersion } from "./version-command";
import { prepareStage } from "./stage";
import { createReleaseTag } from "./tag";

const turboReleaser = new Command();

turboReleaser
  .command("pack")
  .requiredOption("--repo-root <path>", "Path to the repository root")
  .requiredOption(
    "--artifacts-dir <path>",
    "Directory containing dist-<os>-<arch> directories"
  )
  .requiredOption("--version-path <path>", "Path to the version.txt file")
  .requiredOption(
    "--out-dir <path>",
    "Directory to write the tarballs and their manifest to"
  )
  .action(async (options) => {
    await packRelease(options);
  });

turboReleaser
  .command("publish")
  .requiredOption(
    "--tarballs-dir <path>",
    "Directory written by the pack command"
  )
  .option("--skip-publish", "Verify the tarballs without publishing to npm")
  .action(async (options) => {
    await publishRelease(options);
  });

turboReleaser
  .command("version")
  .requiredOption("--version-path <path>", "Path to the version.txt file")
  .requiredOption("--increment <type>", "SemVer release type")
  .option("--tag-override <tag>", "Override the npm dist-tag")
  .option(
    "--check-registry",
    "Require every release package to exist on npm, and skip prerelease versions a stopped release left there"
  )
  .action(async (options) => {
    const { skippedVersions } = await updateVersion(options);
    if (options.checkRegistry && process.env.GITHUB_OUTPUT) {
      appendFileSync(
        process.env.GITHUB_OUTPUT,
        `skipped-versions=${skippedVersions.join(" ")}\n`
      );
    }
  });

turboReleaser
  .command("prepare-stage")
  .requiredOption("--repo-root <path>", "Path to the repository root")
  .requiredOption("--version-path <path>", "Path to the version.txt file")
  .action(async (options) => {
    await prepareStage(options);
  });

turboReleaser
  .command("tag")
  .requiredOption("--repo-root <path>", "Path to the repository root")
  .requiredOption("--version-path <path>", "Path to the version.txt file")
  .action(createReleaseTag);

turboReleaser.parseAsync().catch((reason) => {
  console.error("Unexpected error. Please report it as a bug:", reason);
  process.exit(1);
});
