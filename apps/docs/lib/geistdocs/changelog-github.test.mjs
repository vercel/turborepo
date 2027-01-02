import assert from "node:assert/strict";
import test from "node:test";

import {
  formatGitHubReleaseBody,
  getNextGitHubPageUrl,
  isPublishedGitHubRelease,
  mapGitHubReleasesToEntries,
  toChangelogEntryId
} from "./changelog-github.ts";

test("includes published stable and canary releases while excluding drafts", () => {
  assert.equal(
    isPublishedGitHubRelease({
      tag_name: "v2.11.18",
      draft: false,
      prerelease: false
    }),
    true
  );
  assert.equal(
    isPublishedGitHubRelease({
      tag_name: "v2.11.18",
      draft: true,
      prerelease: false
    }),
    false
  );
  assert.equal(
    isPublishedGitHubRelease({
      tag_name: "v2.11.18-canary.1",
      draft: false,
      prerelease: true
    }),
    true
  );
  assert.equal(
    isPublishedGitHubRelease({
      tag_name: "v2.11.18-rc.1",
      draft: false,
      prerelease: false
    }),
    true
  );
  assert.equal(isPublishedGitHubRelease({ tag_name: "   " }), false);
});

test("maps stable and canary releases to version headings and preserves custom titles", () => {
  const entries = mapGitHubReleasesToEntries(
    [
      {
        tag_name: "v2.11.18",
        name: "Turborepo v2.11.18",
        published_at: "2026-12-28T22:21:52Z",
        body: "## What's Changed\n### Changelog\n* fix: Caching by @anthonyshew in https://github.com/vercel/turborepo/pull/15467",
        html_url: "https://github.com/vercel/turborepo/releases/tag/v2.11.18"
      },
      {
        tag_name: "v2.11.18-canary.12",
        name: "Turborepo v2.11.18-canary.12",
        prerelease: true,
        published_at: "2026-12-28T19:57:45Z",
        body: "**Full Changelog**: https://github.com/vercel/turborepo/compare/v2.11.18-canary.11...v2.11.18-canary.12"
      },
      {
        tag_name: "v2.11.18-draft",
        draft: true,
        body: "Draft should be skipped."
      },
      {
        tag_name: "v2.0.0",
        name: "Turborepo 2.0",
        published_at: "2024-06-04T16:00:00Z",
        body: "Major release highlights."
      }
    ],
    { owner: "vercel", repo: "turborepo" }
  );

  assert.equal(entries.length, 3);
  assert.deepEqual(entries[0], {
    id: "v2.11.18",
    version: "v2.11.18",
    publishedAt: "2026-12-28T22:21:52Z",
    body: "### Changelog\n* fix: Caching by [@anthonyshew](https://github.com/anthonyshew) in [#15467](https://github.com/vercel/turborepo/pull/15467)"
  });
  assert.deepEqual(entries[1], {
    id: "v2.11.18-canary.12",
    version: "v2.11.18-canary.12",
    publishedAt: "2026-12-28T19:57:45Z",
    body: "**Full Changelog**: [v2.11.18-canary.11...v2.11.18-canary.12](https://github.com/vercel/turborepo/compare/v2.11.18-canary.11...v2.11.18-canary.12)"
  });
  assert.deepEqual(entries[2], {
    id: "v2.0.0",
    version: "v2.0.0",
    title: "Turborepo 2.0",
    publishedAt: "2024-06-04T16:00:00Z",
    body: "Major release highlights."
  });
});

test("formats PR links, compare links, and mentions without mutating code or existing links", () => {
  const input = [
    "## What's Changed",
    "* feat: Add flag by @jaredpalmer in https://github.com/vercel/turborepo/pull/101",
    "* fix: Keep `https://github.com/vercel/turborepo/pull/202` and [PR 303](https://github.com/vercel/turborepo/pull/303) intact",
    "* chore: Bump @turbo/codemod by @dependabot[bot] in https://github.com/vercel/turborepo/pull/404",
    "",
    "```bash",
    "# by @someone in https://github.com/vercel/turborepo/pull/505",
    "turbo run build",
    "```",
    "",
    "**Full Changelog**: https://github.com/vercel/turborepo/compare/v2.11.17...v2.11.18"
  ].join("\n");

  const formatted = formatGitHubReleaseBody(input, {
    owner: "vercel",
    repo: "turborepo"
  });

  assert.equal(
    formatted,
    [
      "## What's Changed",
      "* feat: Add flag by [@jaredpalmer](https://github.com/jaredpalmer) in [#101](https://github.com/vercel/turborepo/pull/101)",
      "* fix: Keep `https://github.com/vercel/turborepo/pull/202` and [PR 303](https://github.com/vercel/turborepo/pull/303) intact",
      "* chore: Bump @turbo/codemod by @dependabot[bot] in [#404](https://github.com/vercel/turborepo/pull/404)",
      "",
      "```bash",
      "# by @someone in https://github.com/vercel/turborepo/pull/505",
      "turbo run build",
      "```",
      "",
      "**Full Changelog**: [v2.11.17...v2.11.18](https://github.com/vercel/turborepo/compare/v2.11.17...v2.11.18)"
    ].join("\n")
  );
});

test("falls back cleanly when release body is empty and deduplicates IDs", () => {
  const entries = mapGitHubReleasesToEntries(
    [
      {
        tag_name: "v1.0.0",
        body: "   ",
        html_url: "https://github.com/vercel/turborepo/releases/tag/v1.0.0",
        published_at: "not-a-date"
      },
      {
        tag_name: "v1.0.0",
        body: "Duplicate should be skipped"
      }
    ],
    { owner: "vercel", repo: "turborepo" }
  );

  assert.deepEqual(entries, [
    {
      id: "v1.0.0",
      version: "v1.0.0",
      body: "View this release on [GitHub](https://github.com/vercel/turborepo/releases/tag/v1.0.0)."
    }
  ]);
});

test("sanitizes entry IDs and resolves GitHub pagination Link headers", () => {
  assert.equal(toChangelogEntryId("v2.11.18"), "v2.11.18");
  assert.equal(toChangelogEntryId("v2.11.18-canary.12"), "v2.11.18-canary.12");
  assert.equal(toChangelogEntryId("  @v2/11+18  "), "v2-11-18");
  assert.equal(toChangelogEntryId("---"), null);

  assert.equal(
    getNextGitHubPageUrl(
      '<https://api.github.com/repositories/1/releases?page=2>; rel="next", <https://api.github.com/repositories/1/releases?page=11>; rel="last"',
      "https://api.github.com"
    ),
    "https://api.github.com/repositories/1/releases?page=2"
  );
  assert.equal(
    getNextGitHubPageUrl(
      '<https://evil.example/releases?page=2>; rel="next"',
      "https://api.github.com"
    ),
    null
  );
  assert.equal(
    getNextGitHubPageUrl(
      '<https://api.github.com/repositories/1/releases?page=1>; rel="prev"',
      "https://api.github.com"
    ),
    null
  );
  assert.equal(getNextGitHubPageUrl(null, "https://api.github.com"), null);
});
