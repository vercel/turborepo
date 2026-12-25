/**
 * @module update-versioned-schema-json
 *
 * Migrates turbo.json $schema URLs from legacy formats to versioned subdomains.
 *
 * ## Migration Path
 * Legacy URLs (stable: v{X}-{Y}-{Z}, canary: v{X}-{Y}-{Z}-canary-{N}):
 * - `https://turborepo.dev/schema.json` -> `https://v{...}.turborepo.dev/schema.json`
 * - `https://turborepo.dev/schema.v2.json` -> `https://v{...}.turborepo.dev/schema.json`
 * - `https://turborepo.com/schema.json` -> `https://v{...}.turborepo.dev/schema.json`
 * - `https://turborepo.com/schema.v2.json` -> `https://v{...}.turborepo.dev/schema.json`
 * - `https://turbo.build/schema.json` -> `https://v{...}.turborepo.dev/schema.json`
 * - `https://turbo.build/schema.v2.json` -> `https://v{...}.turborepo.dev/schema.json`
 *
 * Outdated versioned URLs (including canary subdomains):
 * - `https://v{old}.turborepo.dev/schema.json` -> `https://v{new}.turborepo.dev/schema.json`
 *
 * ## Relationship to update-schema-json-url
 * - `update-schema-json-url` (introduced 2.0.0): Handles schema.v1.json -> schema.v2.json
 * - This transformer (introduced 2.7.5): Handles legacy URLs -> versioned subdomains
 *
 * Both run during migrations. For a 1.x -> 2.8.x migration:
 * 1. update-schema-json-url runs first (v1 -> v2)
 * 2. This transformer runs second (schema.v2.json -> v2-8-0.turborepo.dev)
 *
 * ## Version Gating
 * Two constants control when this transformer runs:
 * - INTRODUCED_IN: Controls when this codemod is included in migrations (used by getTransformsForMigration)
 * - MIN_VERSIONED_SCHEMA_VERSION: Runtime check to skip if target version doesn't support versioned URLs
 *
 * These are currently identical but could diverge if this transformer is backported.
 *
 * ## Idempotency
 * Marked idempotent because running twice with the same toVersion is a no-op.
 */

import path from "node:path";
import { gte, coerce, parse } from "semver";
import {
  getTurboConfigs,
  resolveTurboConfigPath
} from "@turbo/utils/get-turbo-configs";
import { readTurboJson } from "@turbo/utils/turbo-json";
import type { TransformerResults } from "../runner";
import { getTransformerHelpers } from "../utils/get-transformer-helpers";
import type { Transformer, TransformerArgs } from "../types";

// transformer details
const TRANSFORMER = "update-versioned-schema-json";
const DESCRIPTION =
  'Update the "$schema" property in turbo.json to use the versioned subdomain format (e.g., https://v2-7-5.turborepo.dev/schema.json)';

// INTRODUCED_IN: Controls when this codemod is included in migrations (via getTransformsForMigration)
const INTRODUCED_IN = "2.7.5";

// MIN_VERSIONED_SCHEMA_VERSION: Runtime check - skip if target version doesn't support versioned URLs.
// Currently identical to INTRODUCED_IN but could diverge if this transformer is backported.
const MIN_VERSIONED_SCHEMA_VERSION = INTRODUCED_IN;

// Old schema URL patterns to migrate (static strings).
// NOTE: Intentionally excludes schema.v1.json - that's handled by update-schema-json-url
const OLD_SCHEMA_URLS = [
  "https://turborepo.dev/schema.json",
  "https://turborepo.dev/schema.v2.json",
  "https://turborepo.com/schema.json",
  "https://turborepo.com/schema.v2.json",
  "https://turbo.build/schema.json",
  "https://turbo.build/schema.v2.json"
];

// Regex to match existing versioned schema URLs (e.g., https://v2-7-4.turborepo.dev/schema.json)
// The [a-zA-Z0-9-]* after the patch digits handles prerelease info in the subdomain
// (e.g., v2-9-3-canary-1.turborepo.dev) which older codemod versions may have produced.
const VERSIONED_SCHEMA_URL_REGEX =
  /https:\/\/v\d+-\d+-\d+[a-zA-Z0-9-]*\.turborepo\.dev\/schema\.json/g;

/**
 * Extracts the base version (major.minor.patch) from a semver string,
 * stripping any prerelease or build metadata.
 * e.g., "2.7.5-canary.13" -> "2.7.5"
 */
function getBaseVersion(version: string): string | null {
  const coerced = coerce(version);
  return coerced ? coerced.version : null;
}

/**
 * Converts a semver version to the subdomain format.
 * Replaces dots with hyphens to create a valid DNS subdomain.
 * e.g., "2.7.5" -> "v2-7-5", "2.9.4-canary.5" -> "v2-9-4-canary-5"
 */
function versionToSubdomain(version: string): string {
  return `v${version.replaceAll(".", "-")}`;
}

/**
 * Generates the new versioned schema URL.
 * Uses semver.parse to preserve prerelease identifiers (e.g., canary.5),
 * falling back to semver.coerce for non-standard version strings.
 */
export function getVersionedSchemaUrl(version: string): string {
  // parse preserves prerelease: "2.9.4-canary.5" -> "2.9.4-canary.5"
  // coerce strips it: "2.9.4-canary.5" -> "2.9.4"
  const parsed = parse(version);
  const resolved = parsed ? parsed.version : coerce(version)?.version;
  if (!resolved) {
    throw new Error(`Invalid version: ${version}`);
  }
  const subdomain = versionToSubdomain(resolved);
  return `https://${subdomain}.turborepo.dev/schema.json`;
}

/**
 * Updates any old schema URLs in file content to the new versioned URL
 */
function updateSchemaUrls(content: string, newUrl: string): string {
  let updated = content;
  // Replace static old URLs
  for (const oldUrl of OLD_SCHEMA_URLS) {
    updated = updated.replaceAll(oldUrl, newUrl);
  }
  // Replace outdated versioned URLs (e.g., v2-7-4 -> v2-7-5)
  updated = updated.replaceAll(VERSIONED_SCHEMA_URL_REGEX, newUrl);
  return updated;
}

/**
 * Checks if the content contains any schema URLs that need updating
 */
function hasUpdatableSchemaUrl(content: string, newUrl: string): boolean {
  // Check for static old URLs
  if (OLD_SCHEMA_URLS.some((url) => content.includes(url))) {
    return true;
  }
  // Check for outdated versioned URLs (any versioned URL that isn't the target)
  const matches = content.match(VERSIONED_SCHEMA_URL_REGEX);
  if (matches) {
    return matches.some((match) => match !== newUrl);
  }
  return false;
}

export function transformer({
  root,
  options
}: TransformerArgs): TransformerResults {
  const { log, runner } = getTransformerHelpers({
    transformer: TRANSFORMER,
    rootPath: root,
    options
  });

  const { toVersion } = options;

  // Get base version (strips prerelease/build metadata)
  const baseVersion = toVersion ? getBaseVersion(toVersion) : null;

  // If no version specified or version is below minimum, skip
  if (!baseVersion || !gte(baseVersion, MIN_VERSIONED_SCHEMA_VERSION)) {
    log.info(
      `Skipping schema URL update: target version ${toVersion || "unknown"} does not support versioned schema URLs`
    );
    return runner.finish();
  }

  log.info(
    'Updating "$schema" property in turbo.json files to versioned format...'
  );

  const { configPath: rootTurboConfigPath, error: resolveError } =
    resolveTurboConfigPath(root);
  if (resolveError) {
    return runner.abortTransform({ reason: resolveError });
  }
  if (!rootTurboConfigPath) {
    return runner.abortTransform({
      reason: `No turbo.json or turbo.jsonc found at ${root}. Is the path correct?`
    });
  }

  try {
    const newSchemaUrl = getVersionedSchemaUrl(toVersion!);

    // Get all turbo.json files (root + workspaces)
    const allTurboJsons = getTurboConfigs(root);

    for (const { turboConfigPath } of allTurboJsons) {
      // The text, not the value, is what this transform rewrites
      const turboConfigContent = readTurboJson(turboConfigPath).text;

      // Check if it has any schema URL that needs updating
      if (hasUpdatableSchemaUrl(turboConfigContent, newSchemaUrl)) {
        const updatedContent = updateSchemaUrls(
          turboConfigContent,
          newSchemaUrl
        );

        runner.modifyFile({
          filePath: turboConfigPath,
          before: turboConfigContent,
          after: updatedContent
        });

        log.info(`Updated "$schema" in ${turboConfigPath}`);
      }
    }
  } catch (err) {
    return runner.abortTransform({
      reason: `Error updating schema URL: ${String(err)}`
    });
  }

  return runner.finish();
}

const transformerMeta: Transformer = {
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  transformer,
  idempotent: true
};

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
