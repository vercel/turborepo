import { describeRepo } from "@turbo/utils/describe-repo";
import { ConvertError, type ConvertErrorType } from "./errors";
import { projectFromRepoDescription } from "./project-from-description";
import { directoryInfo } from "./utils";
import type { Project } from "./types";

function errorTypeFor(message: string): ConvertErrorType {
  if (message.startsWith('no "package.json" found')) {
    return "package_json-missing";
  }
  if (message.startsWith('failed to parse "package.json"')) {
    return "package_json-parse_error";
  }
  return "package_manager-unable_to_detect";
}

export async function getWorkspaceDetails({
  root
}: {
  root: string;
}): Promise<Project> {
  const { exists, absolute: workspaceRoot } = directoryInfo({
    directory: root
  });
  if (!exists) {
    throw new ConvertError(
      `Could not find directory at ${workspaceRoot}. Ensure the directory exists.`,
      {
        type: "invalid_directory"
      }
    );
  }

  let description;
  try {
    description = describeRepo(workspaceRoot, {
      fallback: "invalid-declaration",
      findRoot: false
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    throw new ConvertError(message, {
      type: errorTypeFor(message)
    });
  }

  return projectFromRepoDescription(description);
}
