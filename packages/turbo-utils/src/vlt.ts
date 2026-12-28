import fs from "node:fs";

export const DEFAULT_MAX_VLT_CONFIG_BYTES = 10 * 1024 * 1024;
const READ_CHUNK_BYTES = 64 * 1024;

function getErrorCode(err: unknown): string | undefined {
  if (err && typeof err === "object" && "code" in err) {
    const code = (err as { code?: unknown }).code;
    return typeof code === "string" ? code : undefined;
  }
  return undefined;
}

/**
 * Read and parse a `vlt.json` configuration file without following symlinks,
 * verifying the opened descriptor is a regular file, and enforcing an upper
 * byte limit before decoding JSON.
 *
 * Returns `undefined` when the file does not exist.
 */
export function readVltConfigFile(
  filePath: string,
  options?: { maxBytes?: number }
): unknown {
  const maxBytes = options?.maxBytes ?? DEFAULT_MAX_VLT_CONFIG_BYTES;
  const noFollow = fs.constants.O_NOFOLLOW ?? 0;
  const nonBlock = fs.constants.O_NONBLOCK ?? 0;

  if (noFollow === 0) {
    try {
      if (fs.lstatSync(filePath).isSymbolicLink()) {
        throw new Error(`Refusing to read symlinked vlt config: ${filePath}`);
      }
    } catch (err) {
      if (getErrorCode(err) === "ENOENT") {
        return undefined;
      }
      throw err;
    }
  }

  let fd: number;
  try {
    // eslint-disable-next-line no-bitwise -- POSIX open(2) flags bitmask
    const openFlags = fs.constants.O_RDONLY | noFollow | nonBlock;
    fd = fs.openSync(filePath, openFlags);
  } catch (err) {
    const code = getErrorCode(err);
    if (code === "ENOENT") {
      return undefined;
    }
    if (code === "ELOOP") {
      throw new Error(`Refusing to read symlinked vlt config: ${filePath}`);
    }
    throw err;
  }

  try {
    const stat = fs.fstatSync(fd);
    if (!stat.isFile()) {
      throw new Error(`vlt config must be a regular file: ${filePath}`);
    }

    const chunks: Array<Uint8Array> = [];
    let totalBytes = 0;

    for (;;) {
      const remaining = maxBytes - totalBytes + 1;
      const toRead = Math.min(READ_CHUNK_BYTES, remaining);
      const buf = new Uint8Array(toRead);
      const bytesRead = fs.readSync(fd, buf, 0, toRead, null);
      if (bytesRead === 0) {
        break;
      }
      totalBytes += bytesRead;
      if (totalBytes > maxBytes) {
        throw new Error(
          `vlt config exceeds maximum size of ${maxBytes} bytes: ${filePath}`
        );
      }
      chunks.push(buf.subarray(0, bytesRead));
    }

    const merged = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
      merged.set(chunk, offset);
      offset += chunk.byteLength;
    }
    const content = new TextDecoder("utf-8").decode(merged);
    return JSON.parse(content) as unknown;
  } finally {
    fs.closeSync(fd);
  }
}
