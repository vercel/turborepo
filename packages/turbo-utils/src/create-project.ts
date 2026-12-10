import path from "node:path";
import retry from "async-retry";
import picocolors from "picocolors";
import fs from "fs-extra";
import * as logger from "./logger";
import { readRegularFile } from "./regular-file";
import {
  downloadAndExtractExample,
  downloadAndExtractRepo,
  getRepoInfo,
  existsInRepo,
  hasRepo,
  type RepoInfo
} from "./examples";
import { isWriteable } from "./is-writeable";
import { isFolderEmpty } from "./is-folder-empty";
import type { PackageJson } from "./types";

function isErrorLike(err: unknown): err is { message: string } {
  return (
    typeof err === "object" &&
    err !== null &&
    typeof (err as { message?: unknown }).message === "string"
  );
}

export class DownloadError extends Error {}

/**
 * Validates that a URL is a valid GitHub repository URL.
 * Uses hostname check instead of origin to prevent SSRF bypasses
 * (e.g., https://github.com.evil.com would bypass an origin check).
 */
export function isValidGitHubRepoUrl(url: URL): boolean {
  return url.hostname === "github.com";
}

export async function createProject({
  appPath,
  example,
  isDefaultExample,
  examplePath
}: {
  appPath: string;
  example: string;
  isDefaultExample?: boolean;
  examplePath?: string;
}): Promise<{
  cdPath: string;
  hasPackageJson: boolean;
  availableScripts: Array<string>;
  repoInfo?: RepoInfo;
}> {
  let repoInfo: RepoInfo | undefined;
  let repoUrl: URL | undefined;

  logger.log();
  const loader = logger.turboLoader("Downloading files...");
  loader.start();

  try {
    if (!isDefaultExample) {
      try {
        repoUrl = new URL(example);
      } catch (err: unknown) {
        const urlError = err as Error & { code?: string };
        if (urlError.code !== "ERR_INVALID_URL") {
          loader.stop();
          logger.error(err);
          process.exit(1);
        }
      }

      if (repoUrl) {
        if (!isValidGitHubRepoUrl(repoUrl)) {
          loader.stop();
          logger.error(
            `Invalid URL: ${picocolors.red(
              `"${example}"`
            )}. Only GitHub repositories are supported. Please use a GitHub URL and try again.`
          );
          process.exit(1);
        }

        repoInfo = await getRepoInfo(repoUrl, examplePath);

        if (!repoInfo) {
          loader.stop();
          logger.error(
            `Unable to fetch repository information from: ${picocolors.red(
              `"${example}"`
            )}. Please fix the URL and try again.`
          );
          process.exit(1);
        }

        const found = await hasRepo(repoInfo);

        if (!found) {
          loader.stop();
          logger.error(
            `Could not locate the repository for ${picocolors.red(
              `"${example}"`
            )}. Please check that the repository exists and try again.`
          );
          process.exit(1);
        }
      } else {
        const found = await existsInRepo(example);

        if (!found) {
          loader.stop();
          logger.error(
            `Could not locate an example named ${picocolors.red(
              `"${example}"`
            )}. It could be due to the following:\n`,
            `1. Your spelling of example ${picocolors.red(
              `"${example}"`
            )} might be incorrect.\n`,
            "2. You might not be connected to the internet or you are behind a proxy."
          );
          process.exit(1);
        }

        repoInfo = {
          username: "vercel",
          name: "turborepo",
          branch: "main",
          filePath: `examples/${example}`
        };
      }
    }

    const root = path.resolve(appPath);

    if (!(await isWriteable(path.dirname(root)))) {
      loader.stop();
      logger.error(
        "The application path is not writable, please check folder permissions and try again."
      );
      logger.error(
        "It is likely you do not have write permissions for this folder."
      );
      process.exit(1);
    }

    const appName = path.basename(root);
    try {
      await fs.mkdir(root, { recursive: true });
    } catch (err) {
      loader.stop();
      logger.error("Unable to create project directory");
      logger.error(err);
      process.exit(1);
    }
    const { isEmpty, conflicts } = isFolderEmpty(root);
    if (!isEmpty) {
      loader.stop();
      logger.error(
        `${picocolors.dim(root)} has ${conflicts.length} conflicting ${
          conflicts.length === 1 ? "file" : "files"
        } - please try a different location`
      );
      process.exit(1);
    }

    const originalDirectory = process.cwd();
    process.chdir(root);

    if (isDefaultExample) {
      await retry(() => downloadAndExtractExample(root, "basic"), {
        retries: 3
      });
    } else if (repoInfo) {
      const selectedRepoInfo = repoInfo;
      await retry(() => downloadAndExtractRepo(root, selectedRepoInfo), {
        retries: 3
      });
    } else {
      await retry(() => downloadAndExtractExample(root, example), {
        retries: 3
      });
    }

    loader.stop();

    const rootPackageJsonPath = path.join(root, "package.json");
    const hasPackageJson = fs.existsSync(rootPackageJsonPath);
    const availableScripts: Array<string> = [];

    if (hasPackageJson) {
      let packageJsonContent;
      try {
        packageJsonContent = JSON.parse(
          readRegularFile(rootPackageJsonPath)
            .toString("utf8")
            .replace(/^\uFEFF/, "")
        ) as PackageJson;
      } catch {
        // ignore
      }

      if (packageJsonContent) {
        // read the scripts from the package.json
        availableScripts.push(...Object.keys(packageJsonContent.scripts || {}));
      }
    }

    let cdPath: string = appPath;
    if (path.join(originalDirectory, appName) === appPath) {
      cdPath = appName;
    }

    return { cdPath, hasPackageJson, availableScripts, repoInfo };
  } catch (reason) {
    loader.stop();
    throw new DownloadError(
      isErrorLike(reason) ? reason.message : String(reason)
    );
  }
}
