import type { ChangelogEntry } from "@vercel/geistdocs/changelog";

export interface GitHubRelease {
  body?: string | null;
  draft?: boolean;
  html_url?: string | null;
  name?: string | null;
  prerelease?: boolean;
  published_at?: string | null;
  tag_name?: string | null;
}

const ENTRY_ID_START_PATTERN = /^[a-zA-Z0-9]/;
const ENTRY_ID_INVALID_CHARS = /[^a-zA-Z0-9._-]+/g;
const ISO_DATE_PATTERN =
  /^\d{4}-\d{2}-\d{2}(?:T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z|[+-](?:[01]\d|2[0-3]):[0-5]\d))?$/;
const LEADING_WHATS_CHANGED_WITH_SUBHEADING =
  /^##\s+What['’]s Changed[ \t]*\n+(?=###\s+)/i;
const FENCED_CODE_BLOCK_PATTERN = /(^```[^\n]*\n[\s\S]*?^```[ \t]*$)/gm;
const INLINE_CODE_OR_LINK_PATTERN =
  /(`[^`\n]+`|\[[^\]]+\]\([^)\s]+\)|<https?:\/\/[^>\s]+>)/g;
const GITHUB_MENTION_PATTERN =
  /\bby @([a-zA-Z0-9](?:[a-zA-Z0-9-]{0,37}[a-zA-Z0-9])?)(?![\w-[])/g;
const NEXT_LINK_PATTERN = /<([^>]+)>;\s*rel="next"/i;

export function getNextGitHubPageUrl(
  linkHeader: string | null,
  expectedOrigin: string
): string | null {
  if (!linkHeader) {
    return null;
  }

  const match = NEXT_LINK_PATTERN.exec(linkHeader);
  if (!match?.[1]) {
    return null;
  }

  try {
    const parsed = new URL(match[1]);
    return parsed.origin === expectedOrigin ? parsed.toString() : null;
  } catch {
    return null;
  }
}

export function isPublishedGitHubRelease(release: GitHubRelease): boolean {
  if (release.draft) {
    return false;
  }

  return Boolean(release.tag_name?.trim());
}

export function toChangelogEntryId(tagName: string): string | null {
  const sanitized = tagName
    .trim()
    .replace(ENTRY_ID_INVALID_CHARS, "-")
    .replace(/^[^a-zA-Z0-9]+/, "");

  if (!sanitized || !ENTRY_ID_START_PATTERN.test(sanitized)) {
    return null;
  }

  return sanitized;
}

function isValidIsoDate(value: string | null | undefined): value is string {
  if (!value || !ISO_DATE_PATTERN.test(value)) {
    return false;
  }

  if (!Number.isFinite(Date.parse(value))) {
    return false;
  }

  const calendarDate = value.slice(0, 10);
  return (
    new Date(`${calendarDate}T00:00:00Z`).toISOString().slice(0, 10) ===
    calendarDate
  );
}

function extractCustomTitle(
  name: string | null | undefined,
  tagName: string
): string | undefined {
  const trimmedName = name?.trim();
  if (!trimmedName) {
    return undefined;
  }

  const normalizedTag = tagName.trim().toLowerCase();
  const bareVersion = normalizedTag.replace(/^v/, "");
  const normalizedName = trimmedName.toLowerCase();

  if (
    normalizedName === normalizedTag ||
    normalizedName === bareVersion ||
    normalizedName === `v${bareVersion}` ||
    normalizedName === `turborepo ${normalizedTag}` ||
    normalizedName === `turborepo ${bareVersion}` ||
    normalizedName === `turborepo v${bareVersion}`
  ) {
    return undefined;
  }

  return trimmedName;
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function formatMarkdownSegment(
  segment: string,
  repoSlug: string
): string {
  const escapedSlug = escapeRegExp(repoSlug);
  const prOrIssuePattern = new RegExp(
    `https://github\\.com/${escapedSlug}/(pull|issues)/(\\d+)\\b`,
    "g"
  );
  const comparePattern = new RegExp(
    `https://github\\.com/${escapedSlug}/compare/([^\\s)>]+)`,
    "g"
  );

  return segment
    .replace(
      prOrIssuePattern,
      (_match, kind: string, num: string) =>
        `[#${num}](https://github.com/${repoSlug}/${kind}/${num})`
    )
    .replace(
      comparePattern,
      (_match, range: string) =>
        `[${range}](https://github.com/${repoSlug}/compare/${range})`
    )
    .replace(
      GITHUB_MENTION_PATTERN,
      (_match, username: string) =>
        `by [@${username}](https://github.com/${username})`
    );
}

export function formatGitHubReleaseBody(
  rawBody: string | null | undefined,
  options: {
    htmlUrl?: string | null;
    owner: string;
    repo: string;
  }
): string {
  const normalized = (rawBody ?? "").replace(/\r\n/g, "\n").trim();

  if (!normalized) {
    return options.htmlUrl
      ? `View this release on [GitHub](${options.htmlUrl}).`
      : "Release published on GitHub.";
  }

  const withoutRedundantHeading = normalized.replace(
    LEADING_WHATS_CHANGED_WITH_SUBHEADING,
    ""
  );
  const repoSlug = `${options.owner}/${options.repo}`;

  return withoutRedundantHeading
    .split(FENCED_CODE_BLOCK_PATTERN)
    .map((block, blockIndex) => {
      // Odd indices are fenced code blocks captured by the regex group.
      if (blockIndex % 2 === 1) {
        return block;
      }

      return block
        .split(INLINE_CODE_OR_LINK_PATTERN)
        .map((part, partIndex) =>
          partIndex % 2 === 1 ? part : formatMarkdownSegment(part, repoSlug)
        )
        .join("");
    })
    .join("");
}

export function mapGitHubReleasesToEntries(
  releases: ReadonlyArray<GitHubRelease>,
  options: {
    owner: string;
    repo: string;
  }
): ChangelogEntry[] {
  const seenIds = new Set<string>();
  const entries: ChangelogEntry[] = [];

  for (const release of releases) {
    if (!isPublishedGitHubRelease(release)) {
      continue;
    }

    const tagName = release.tag_name!.trim();
    const id = toChangelogEntryId(tagName);
    if (!id || seenIds.has(id)) {
      continue;
    }

    seenIds.add(id);

    const customTitle = extractCustomTitle(release.name, tagName);
    const body = formatGitHubReleaseBody(release.body, {
      htmlUrl: release.html_url,
      owner: options.owner,
      repo: options.repo
    });

    entries.push({
      id,
      version: tagName,
      ...(customTitle ? { title: customTitle } : {}),
      ...(isValidIsoDate(release.published_at)
        ? { publishedAt: release.published_at }
        : {}),
      body
    });
  }

  return entries;
}
