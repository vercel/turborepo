import fs from "node:fs";

export const MAX_CONFIG_FILE_BYTES = 8 * 1024 * 1024;

const READ_CHUNK_BYTES = 64 * 1024;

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
