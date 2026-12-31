import { createChangelogPage } from "@vercel/geistdocs/pages/changelog";
import { changelogOptions } from "@/lib/geistdocs/changelog";
import { getRootLang } from "@/lib/geistdocs/root-params";

const changelogPage = createChangelogPage({
  ...changelogOptions,
  getLang: getRootLang
});

// Archive pages render on demand backed by the cached GitHub Releases source
// so builds do not depend on remote release pagination being available at build time.
export const instant = false;
export const generateMetadata = changelogPage.generatePaginatedMetadata;
export default changelogPage.PaginatedPage;
