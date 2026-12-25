import { convertCase } from "@turbo/utils/convert-case";
import * as logger from "@turbo/utils/logger";
import type { RepoDescription } from "@turbo/utils/types";
import { parseRepoDescription } from "../../utils/repo-description";
import { workspace, type TurboGeneratorCLIOptions } from "../workspace";
import { run, type CustomGeneratorCLIOptions } from "../run";

interface CustomRawArgs extends CustomGeneratorCLIOptions {
  generatorName?: string;
}

type WorkspaceRawArgs = Omit<
  TurboGeneratorCLIOptions,
  "empty" | "showAllDependencies"
> & {
  // these have to be made optional
  empty?: boolean;
  showAllDependencies?: boolean;
};

interface ParsedArguments<T> {
  args: T;
  repoDescription?: RepoDescription;
}

// 🐪
function parseToCamel<T>(str: string): ParsedArguments<T> {
  try {
    const parsed: unknown = JSON.parse(str);
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      Array.isArray(parsed)
    ) {
      throw new Error("Arguments must be a JSON object");
    }
    const camelCased: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(parsed)) {
      const camelKey = convertCase(key, { to: "camel" });
      camelCased[camelKey] = value;
    }
    const { repoDescription: rawRepoDescription, ...args } = camelCased;
    const repoDescription =
      rawRepoDescription === undefined
        ? undefined
        : parseRepoDescription(rawRepoDescription);
    return repoDescription === undefined
      ? { args: args as T }
      : { args: args as T, repoDescription };
  } catch (err) {
    logger.error("Error parsing arguments", err);
    process.exit(1);
  }
}

/**
 * Given a command and a JSON string of options, attempt to deserialize the JSON and run the command
 *
 * Used by the turbo Rust cli to handoff commands to the \@turbo/gen binary
 */
export async function raw(command: string, options: { json: string }) {
  if (command === "workspace") {
    const { args: parsedArgs, repoDescription } =
      parseToCamel<WorkspaceRawArgs>(options.json);
    parsedArgs.showAllDependencies = parsedArgs.showAllDependencies ?? false;

    // massage copy and empty
    let copy: string | boolean = false;
    let empty: boolean = parsedArgs.empty || true;

    // arg was passed with no value or as bool (explicitly)
    if (parsedArgs.copy === "" || parsedArgs.copy === true) {
      copy = true;
      empty = false;
      // arg was passed with a value
    } else if (parsedArgs.copy && parsedArgs.copy.length > 0) {
      copy = parsedArgs.copy;
      empty = false;
    }

    // update options values
    parsedArgs.copy = copy;
    parsedArgs.empty = empty;

    if (repoDescription) {
      await workspace(parsedArgs as TurboGeneratorCLIOptions, repoDescription);
    } else {
      await workspace(parsedArgs as TurboGeneratorCLIOptions);
    }
  } else if (command === "run") {
    const { args: parsedArgs, repoDescription } = parseToCamel<CustomRawArgs>(
      options.json
    );
    const { generatorName, ...rest } = parsedArgs;
    if (repoDescription) {
      await run(generatorName, rest, repoDescription);
    } else {
      await run(generatorName, rest);
    }
  } else {
    logger.error(
      `Received unknown command - "${command}" (must be one of "workspace" | "run")`
    );
    process.exit(1);
  }
}
