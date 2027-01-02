import { gte, coerce, parse } from "semver";
import { defineTurboJsonTransform } from "../runner";

const TRANSFORMER = "update-versioned-schema-json";
const DESCRIPTION =
  'Update the "$schema" property in turbo.json to use the versioned subdomain format (e.g., https://v2-7-5.turborepo.dev/schema.json)';

const INTRODUCED_IN = "2.7.5";

const MIN_VERSIONED_SCHEMA_VERSION = INTRODUCED_IN;

const OLD_SCHEMA_URLS = new Set([
  "https://turborepo.dev/schema.json",
  "https://turborepo.dev/schema.v2.json",
  "https://turborepo.com/schema.json",
  "https://turborepo.com/schema.v2.json",
  "https://turbo.build/schema.json",
  "https://turbo.build/schema.v2.json"
]);

const VERSIONED_SCHEMA_URL_PATTERN =
  /^https:\/\/v\d+-\d+-\d+[a-zA-Z0-9-]*\.turborepo\.dev\/schema\.json$/;

interface VersionedSchemaConfig {
  $schema?: unknown;
}

function getBaseVersion(version: string): string | null {
  const coerced = coerce(version);
  return coerced ? coerced.version : null;
}

function versionToSubdomain(version: string): string {
  return `v${version.replaceAll(".", "-")}`;
}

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

function needsVersionedSchemaUrl(value: unknown, newUrl: string): boolean {
  if (typeof value !== "string") {
    return false;
  }
  if (OLD_SCHEMA_URLS.has(value)) {
    return true;
  }
  return VERSIONED_SCHEMA_URL_PATTERN.test(value) && value !== newUrl;
}

const transformerMeta = defineTurboJsonTransform<VersionedSchemaConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  idempotent: true,
  skip: ({ options }) => {
    const baseVersion = options.toVersion
      ? getBaseVersion(options.toVersion)
      : null;

    if (!baseVersion || !gte(baseVersion, MIN_VERSIONED_SCHEMA_VERSION)) {
      return `Skipping schema URL update: target version ${options.toVersion || "unknown"} does not support versioned schema URLs`;
    }
    return undefined;
  },
  info: 'Updating "$schema" property in turbo.json files to versioned format...',
  edits: ({ file, options }) => {
    const toVersion = options.toVersion;
    if (!toVersion) {
      return [];
    }

    const newSchemaUrl = getVersionedSchemaUrl(toVersion);
    if (!needsVersionedSchemaUrl(file.value.$schema, newSchemaUrl)) {
      return [];
    }

    return [{ kind: "set", path: ["$schema"], value: newSchemaUrl }];
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
