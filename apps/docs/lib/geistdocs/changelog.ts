import {
  type ChangelogEntry,
  type ChangelogSource,
  validateChangelogEntries
} from "@vercel/geistdocs/changelog";
import { cacheLife } from "next/cache";
import { github } from "@/geistdocs";
import {
  type GitHubRelease,
  hasNextGitHubPage,
  mapGitHubReleasesToEntries
} from "./changelog-github";
import { config } from "./config";

const GITHUB_RELEASES_PER_PAGE = 100;
// Turborepo publishes frequent canary prereleases alongside stable releases;
// 5 pages (500 GitHub releases) yields ~80 stable releases (~8 changelog pages)
// while keeping unauthenticated API usage low per hourly cache refresh.
const MAX_GITHUB_PAGES = 5;

const getGitHubApiBaseUrl = (): string =>
  (process.env.GITHUB_API_URL ?? "https://api.github.com").replace(/\/+$/, "");

const getGitHubHeaders = (): HeadersInit => {
  const token = process.env.GITHUB_TOKEN ?? process.env.GH_TOKEN;
  return {
    Accept: "application/vnd.github+json",
    "User-Agent": "turborepo-docs",
    "X-GitHub-Api-Version": "2022-11-28",
    ...(token ? { Authorization: `Bearer ${token}` } : {})
  };
};

const readChangelogEntries = async (): Promise<ChangelogEntry[]> => {
  "use cache";

  const releases: GitHubRelease[] = [];
  let hadFailure = false;

  const apiBaseUrl = getGitHubApiBaseUrl();

  for (let page = 1; page <= MAX_GITHUB_PAGES; page += 1) {
    const url = `${apiBaseUrl}/repos/${github.owner}/${github.repo}/releases?per_page=${GITHUB_RELEASES_PER_PAGE}&page=${page}`;

    let response: Response;
    try {
      response = await fetch(url, { headers: getGitHubHeaders() });
    } catch (error) {
      console.warn("Failed to fetch Turborepo GitHub releases:", error);
      hadFailure = true;
      break;
    }

    if (!response.ok) {
      console.warn(
        `Failed to fetch Turborepo GitHub releases (page ${page}): ${response.status}`
      );
      hadFailure = true;
      break;
    }

    const batch = (await response.json()) as unknown;
    if (!Array.isArray(batch)) {
      console.warn("Unexpected GitHub releases payload: expected an array.");
      hadFailure = true;
      break;
    }

    releases.push(...(batch as GitHubRelease[]));

    if (
      batch.length < GITHUB_RELEASES_PER_PAGE ||
      !hasNextGitHubPage(response.headers.get("link"))
    ) {
      break;
    }
  }

  if (hadFailure) {
    cacheLife({ expire: 300, revalidate: 60, stale: 60 });
  } else {
    cacheLife("hours");
  }

  return validateChangelogEntries(
    mapGitHubReleasesToEntries(releases, {
      owner: github.owner,
      repo: github.repo
    })
  );
};

const source: ChangelogSource = {
  getEntries: () => readChangelogEntries()
};

export const changelogOptions = {
  config,
  dataPath: "/changelog/entries",
  description: "The latest Turborepo releases, improvements, and fixes.",
  markdownPath: "/changelog.md",
  pageSize: 10,
  path: "/changelog",
  source,
  title: "Changelog"
};
