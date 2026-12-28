import path from "node:path";
import fs from "fs-extra";
import type { PackageManager } from "@turbo/utils/types";
import { TransformError } from "./errors";
import type { TransformInput, TransformResult } from "./types";

const meta = {
  name: "update-commands-in-readme"
};

const PACKAGE_MANAGERS: Array<PackageManager> = ["pnpm", "npm", "yarn", "bun"];

const PM_RUN_PATTERN = PACKAGE_MANAGERS.map((pm) => `${pm} run`).join("|");
const PM_BARE_PATTERN = PACKAGE_MANAGERS.join("|");

const PM_RUN_REGEX = new RegExp(`\\b(?:${PM_RUN_PATTERN})\\b`, "g");
const PM_BARE_REGEX = new RegExp(
  `\\b(?:${PM_BARE_PATTERN})\\b(?!\\s+run)`,
  "g"
);

const CODE_REGION_REGEX = /```[\s\S]*?```|`[^`]+`/g;

export async function transform(args: TransformInput): TransformResult {
  const { prompts } = args;

  if (!prompts.packageManager) {
    return { result: "not-applicable", ...meta };
  }

  const readmeFilePath = path.join(prompts.root, "README.md");
  if (!fs.existsSync(readmeFilePath)) {
    return { result: "not-applicable", ...meta };
  }

  try {
    const data = await fs.readFile(readmeFilePath, "utf8");
    const updatedData = replacePackageManagerReferences(
      prompts.packageManager.name,
      data
    );
    await fs.writeFile(readmeFilePath, updatedData, "utf8");
  } catch (err) {
    throw new TransformError("Unable to update README.md", {
      transform: meta.name,
      fatal: false
    });
  }

  return { result: "success", ...meta };
}

export function replacePackageManagerReferences(
  targetPm: PackageManager,
  text: string
): string {
  return text.replace(CODE_REGION_REGEX, (codeBlock) => {
    let result = codeBlock.replace(PM_RUN_REGEX, `${targetPm} run`);
    result = result.replace(PM_BARE_REGEX, targetPm);
    return result;
  });
}
