import fs from "node:fs";

/**
 * The most a configuration, manifest or dotenv file may hold. No repository
 * keeps one near this size.
 */
export const MAX_CONFIG_FILE_BYTES = 8 * 1024 * 1024;

const READ_CHUNK_BYTES = 64 * 1024;

/**
 * Read a file a checkout places at `filePath`, refusing anything that is not a
 * regular file and anything over `maxBytes`.
 *
 * A checkout can commit a symlink where a file is expected and point it at a
 * device, a FIFO or a socket. Reading one of those never ends, or blocks the
 * open itself, so the file is opened without blocking and the opened
 * descriptor is what decides: a link to a regular file is read as the regular
 * file it names, and a link to a stream is refused. The bytes are read at most
 * one past the limit, so a file that keeps growing is refused rather than read
 * to the end.
 */
export function readRegularFile(
  filePath: string,
  maxBytes: number = MAX_CONFIG_FILE_BYTES
): Buffer {
  const nonBlock = fs.constants.O_NONBLOCK ?? 0;

  // eslint-disable-next-line no-bitwise -- POSIX open(2) flags bitmask
  const fd = fs.openSync(filePath, fs.constants.O_RDONLY | nonBlock);
  try {
    const stat = fs.fstatSync(fd);
    if (!stat.isFile()) {
      throw new Error(`Not a regular file: ${filePath}`);
    }

    const chunks: Array<Uint8Array> = [];
    let totalBytes = 0;
    for (;;) {
      const remaining = maxBytes - totalBytes + 1;
      const toRead = Math.min(READ_CHUNK_BYTES, remaining);
      const buffer = new Uint8Array(toRead);
      const bytesRead = fs.readSync(fd, buffer, 0, toRead, null);
      if (bytesRead === 0) {
        break;
      }
      totalBytes += bytesRead;
      if (totalBytes > maxBytes) {
        throw new Error(
          `File exceeds maximum size of ${maxBytes} bytes: ${filePath}`
        );
      }
      chunks.push(buffer.subarray(0, bytesRead));
    }

    const merged = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
      merged.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return Buffer.from(merged.buffer, merged.byteOffset, merged.byteLength);
  } finally {
    fs.closeSync(fd);
  }
}
