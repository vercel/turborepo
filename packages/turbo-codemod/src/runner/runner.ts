import picocolors from "picocolors";
import * as logger from "@turbo/utils/logger";
import { Logger } from "../utils/logger";
import type { UtilityArgs } from "../types";
import { FileTransform } from "./file-transform";
import type {
  FileResult,
  ModifyFileArgs,
  AbortTransformArgs,
  TransformerResults
} from "./types";

export class Runner {
  transform: string;
  rootPath: string;
  dry: boolean;
  print: boolean;
  modifications: Record<string, FileTransform> = {};
  logger: Logger;

  constructor(options: UtilityArgs) {
    this.transform = options.transformer;
    this.rootPath = options.rootPath;
    this.dry = options.dryRun;
    this.print = options.print;
    this.logger = new Logger(options);
  }

  abortTransform(args: AbortTransformArgs): TransformerResults {
    this.logger.error(args.reason);
    return {
      fatalError: new Error(args.reason),
      changes: args.changes || {}
    };
  }

  // add a file to be transformed
  modifyFile(args: ModifyFileArgs): void {
    this.modifications[args.filePath] = new FileTransform({
      rootPath: this.rootPath,
      ...args
    });
  }

  // execute all transforms and track results for reporting
  finish(): TransformerResults {
    const results: TransformerResults = { changes: {} };
    // perform all actions and track results
    for (const filePath of Object.keys(this.modifications)) {
      const mod = this.modifications[filePath];
      const result: FileResult = {
        action: "unchanged",
        additions: mod.additions(),
        deletions: mod.deletions()
      };

      if (mod.hasChanges()) {
        if (this.dry) {
          result.action = "skipped";
          this.logger.skipped(picocolors.dim(mod.fileName()));
        } else {
          try {
            mod.write();
            result.action = "modified";
            this.logger.modified(picocolors.bold(mod.fileName()));
          } catch (err) {
            let message = "Unknown error";
            if (err instanceof Error) {
              message = err.message;
            }
            result.error = new Error(message);
            result.action = "error";
            this.logger.error(mod.fileName(), message);
          }
        }

        if (this.print) {
          mod.log({ diff: true });
        }
      } else {
        this.logger.unchanged(picocolors.dim(mod.fileName()));
      }

      results.changes[mod.fileName()] = result;
    }

    const encounteredError = Object.keys(results.changes).some((fileName) => {
      return results.changes[fileName].action === "error";
    });

    if (encounteredError) {
      return this.abortTransform({
        reason: "Encountered an error while transforming files",
        changes: results.changes
      });
    }

    return results;
  }

  static logResults(results: TransformerResults): void {
    const changedFiles = Object.keys(results.changes);
    logger.log();
    if (changedFiles.length > 0) {
      logger.bold("Results:");
      const table: Record<
        string,
        {
          action: FileResult["action"];
          additions: FileResult["additions"];
          deletions: FileResult["deletions"];
          error?: string;
        }
      > = {};

      for (const fileName of changedFiles) {
        const fileChanges = results.changes[fileName];
        table[fileName] = {
          action: fileChanges.action,
          additions: fileChanges.additions,
          deletions: fileChanges.deletions,
          error: fileChanges.error?.message || "None"
        };
      }

      // eslint-disable-next-line no-console -- CLI utility
      console.table(table);
      logger.log();
    }
  }
}
