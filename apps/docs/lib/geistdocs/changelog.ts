import {
  type ChangelogEntry,
  type ChangelogSource,
  validateChangelogEntries
} from "@vercel/geistdocs/changelog";
import { cacheLife } from "next/cache";
import { github } from "@/geistdocs";
import {
  type GitHubRelease,
  getNextGitHubPageUrl,
  mapGitHubReleasesToEntries
} from "./changelog-github";
import { config } from "./config";

const GITHUB_RELEASES_PER_PAGE = 100;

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
  const expectedOrigin = new URL(apiBaseUrl).origin;
  const visitedUrls = new Set<string>();
  let nextUrl: string | null =
    `${apiBaseUrl}/repos/${github.owner}/${github.repo}/releases?per_page=${GITHUB_RELEASES_PER_PAGE}&page=1`;

  while (nextUrl && !visitedUrls.has(nextUrl)) {
    visitedUrls.add(nextUrl);

    let response: Response;
    try {
      response = await fetch(nextUrl, { headers: getGitHubHeaders() });
    } catch (error) {
      console.warn("Failed to fetch Turborepo GitHub releases:", error);
      hadFailure = true;
      break;
    }

    if (!response.ok) {
      console.warn(
        `Failed to fetch Turborepo GitHub releases (${nextUrl}): ${response.status}`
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

    if (batch.length < GITHUB_RELEASES_PER_PAGE) {
      break;
    }

    nextUrl = getNextGitHubPageUrl(
      response.headers.get("link"),
      expectedOrigin
    );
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
