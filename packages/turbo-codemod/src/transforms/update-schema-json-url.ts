import { defineTurboJsonTransform } from "../runner";

// transformer details
const TRANSFORMER = "update-schema-json-url";
const DESCRIPTION =
  'Update the "$schema" property in turbo.json from "https://turborepo.dev/schema.v1.json" to "https://turborepo.dev/schema.v2.json"';
const INTRODUCED_IN = "2.0.0";
const V1_SCHEMA_URL = "https://turborepo.dev/schema.v1.json";
const V2_SCHEMA_URL = "https://turborepo.dev/schema.v2.json";

interface SchemaUrlConfig {
  $schema?: unknown;
}

const transformerMeta = defineTurboJsonTransform<SchemaUrlConfig>({
  name: TRANSFORMER,
  description: DESCRIPTION,
  introducedIn: INTRODUCED_IN,
  idempotent: true,
  info: 'Updating "$schema" property in turbo.json...',
  edits: ({ file }) => {
    if (file.value.$schema !== V1_SCHEMA_URL) {
      return [];
    }

    return [{ kind: "set", path: ["$schema"], value: V2_SCHEMA_URL }];
  }
});

export const transformer = transformerMeta.transformer;

// eslint-disable-next-line import/no-default-export -- transforms require default export
export default transformerMeta;
