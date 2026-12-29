import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const MAX_RAW_BYTES = 480_000;
const MAX_GZIP_BYTES = 150_000;
const bundlePath = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "../dist/index.js"
);

let bundle;
try {
  bundle = readFileSync(bundlePath);
} catch (error) {
  console.error(
    `Could not read ${path.relative(process.cwd(), bundlePath)}. Run the build first.`
  );
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
}

const rawBytes = bundle.byteLength;
const gzipBytes = gzipSync(bundle).byteLength;
const format = (bytes) => `${(bytes / 1024).toFixed(1)} KiB (${bytes} bytes)`;

console.log(
  `eslint-plugin-turbo bundle: ${format(rawBytes)} raw, ${format(gzipBytes)} gzipped`
);

let failed = false;
if (rawBytes > MAX_RAW_BYTES) {
  console.error(
    `Bundle raw size exceeds ${MAX_RAW_BYTES} bytes by ${rawBytes - MAX_RAW_BYTES} bytes.`
  );
  failed = true;
}
if (gzipBytes > MAX_GZIP_BYTES) {
  console.error(
    `Bundle gzip size exceeds ${MAX_GZIP_BYTES} bytes by ${gzipBytes - MAX_GZIP_BYTES} bytes.`
  );
  failed = true;
}

if (failed) {
  process.exit(1);
}
