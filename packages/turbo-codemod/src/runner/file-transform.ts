import os from "node:os";
import path from "node:path";
import * as logger from "@turbo/utils/logger";
import { readRegularFile } from "@turbo/utils/regular-file";
import picocolors from "picocolors";
import type { Change } from "diff";
import { diffLines } from "diff";
import { writeFileSync } from "fs-extra";
import { assertWritablePath } from "../utils/assert-writable-path";
import type { FileTransformArgs, LogFileArgs } from "./types";

function assertTextContent(filePath: string, content: unknown): void {
  if (
    content !== undefined &&
    content !== null &&
    typeof content !== "string"
  ) {
    throw new TypeError(
      `FileTransform writes text only: pass the text of ${filePath}, not an object. Edit turbo.json with editTurboJson.`
    );
  }
}

export class FileTransform {
  filePath: string;
  rootPath: string;
  before: string;
  after?: string | null;
  error?: Error;
  changes: Array<Change> = [];

  constructor(args: FileTransformArgs) {
    assertTextContent(args.filePath, args.before);
    assertTextContent(args.filePath, args.after);

    this.filePath = args.filePath;
    this.rootPath = args.rootPath;
    this.after = args.after;
    this.error = args.error;

    // load original file for comparison
    if (args.before === undefined) {
      try {
        this.before = readRegularFile(args.filePath).toString("utf8");
      } catch (err) {
        this.before = "";
      }
    } else if (args.before === null) {
      this.before = "";
    } else {
      this.before = args.before;
    }

    // determine diff
    if (args.after) {
      this.changes = diffLines(this.before, args.after);
    } else {
      this.changes = [];
    }
  }

  fileName(): string {
    return path.relative(this.rootPath, this.filePath);
  }

  write(): void {
    if (this.after) {
      assertWritablePath(this.rootPath, this.filePath);
      writeFileSync(this.filePath, this.after);
    }
  }

  additions(): number {
    return this.changes.filter((c) => c.added).length;
  }

  deletions(): number {
    return this.changes.filter((c) => c.removed).length;
  }

  hasChanges(): boolean {
    return this.additions() > 0 || this.deletions() > 0;
  }

  log(args: LogFileArgs): void {
    if (args.diff) {
      for (const part of this.changes) {
        if (part.added) {
          process.stdout.write(picocolors.green(part.value));
        } else if (part.removed) {
          process.stdout.write(picocolors.red(part.value));
        } else {
          process.stdout.write(picocolors.dim(part.value));
        }
      }
      logger.log(os.EOL);
    } else {
      logger.log(this.after);
    }
  }
}
