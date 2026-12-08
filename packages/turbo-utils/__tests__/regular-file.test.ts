import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, it, expect } from "@jest/globals";
import { MAX_CONFIG_FILE_BYTES, readRegularFile } from "../src/regular-file";

describe("readRegularFile", () => {
  const cleanup: Array<string> = [];

  const tempDir = (): string => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-regular-file-"));
    cleanup.push(dir);
    return dir;
  };

  afterEach(() => {
    for (const dir of cleanup.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("reads a regular file", () => {
    const filePath = path.join(tempDir(), "config.json");
    fs.writeFileSync(filePath, '{"setting":"value"}\n');

    expect(readRegularFile(filePath).toString("utf8")).toEqual(
      '{"setting":"value"}\n'
    );
  });

  it("reads a symlink to a regular file", () => {
    const dir = tempDir();
    const target = path.join(dir, "real.json");
    fs.writeFileSync(target, '{"setting":"value"}\n');
    const link = path.join(dir, "link.json");
    fs.symlinkSync(target, link);

    expect(readRegularFile(link).toString("utf8")).toEqual(
      '{"setting":"value"}\n'
    );
  });

  it("refuses a file over the limit", () => {
    const filePath = path.join(tempDir(), "config.json");
    fs.writeFileSync(filePath, "a".repeat(MAX_CONFIG_FILE_BYTES + 1));

    expect(() => readRegularFile(filePath)).toThrow(/maximum size/);
  });

  // The reported shape: a committed link to a host stream. It is refused on the
  // opened descriptor, so the read never starts.
  it("refuses a symlink to a device", () => {
    if (process.platform === "win32") {
      return;
    }
    const dir = tempDir();
    const link = path.join(dir, "config.json");
    fs.symlinkSync("/dev/zero", link);

    expect(() => readRegularFile(link)).toThrow(/regular file/);
  });
});
