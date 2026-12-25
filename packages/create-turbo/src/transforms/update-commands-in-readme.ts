import path from "node:path";
import fs from "fs-extra";
import type { PackageJson, PackageManager } from "@turbo/utils/types";
import { TransformError } from "./errors";
import type { TransformInput, TransformResult } from "./types";

const meta = {
  name: "update-commands-in-readme"
};

const PACKAGE_MANAGERS: Array<PackageManager> = ["pnpm", "npm", "yarn", "bun"];

// Ordered longest-first so regex alternation matches "pnpm run" before bare "pnpm".
const PM_RUN_PATTERN = PACKAGE_MANAGERS.map((pm) => `${pm} run`).join("|");
const PM_BARE_PATTERN = PACKAGE_MANAGERS.join("|");

// Matches compound "<pm> run" commands inside word boundaries.
const PM_RUN_REGEX = new RegExp(`\\b(?:${PM_RUN_PATTERN})\\b`, "g");
// Matches bare "<pm>" not followed by " run" (negative lookahead prevents double-replacement).
const PM_BARE_REGEX = new RegExp(
  `\\b(?:${PM_BARE_PATTERN})\\b(?!\\s+run)(?:([ \\t]+)([\\w:.-]+))?`,
  "g"
);

// Matches fenced code blocks (``` ... ```) or inline code spans (` ... `).
// Fenced blocks are checked first to avoid partial backtick matches.
const CODE_REGION_REGEX = /```[\s\S]*?```|`[^`]+`/g;

/**
 * Replaces package manager command references inside markdown code spans and
 * fenced code blocks in README.md to match the user's selected package manager.
 */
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
    const { scripts = {} }: Partial<PackageJson> = await fs
      .readJson(path.join(prompts.root, "package.json"))
      .catch(() => ({}));
    const updatedData = replacePackageManagerReferences(
      prompts.packageManager.name,
      data,
      Object.keys(scripts)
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

/**
 * Within backtick-delimited code regions, replaces package manager references:
 * - "<pm> run" → "<selected> run"
 * - bare "<pm>" (not followed by "run") → the equivalent <selected> command
 */
export function replacePackageManagerReferences(
  targetPm: PackageManager,
  text: string,
  scripts: Array<string> = []
): string {
  const replaceBare = (_match: string, space = "", word = ""): string => {
    if (targetPm === "npm" || targetPm === "bun") {
      // "npm exec" consumes flags such as "--filter", and "bun exec" runs a shell string
      if (word === "exec" || word === "dlx") {
        return targetPm === "npm" ? "npx" : "bunx";
      }
      // "bun build" and "bun test" run Bun's own tools instead of the script
      if (scripts.includes(word)) {
        return `${targetPm} run${space}${word}`;
      }
      if (targetPm === "npm" && word === "turbo") {
        return `npx${space}${word}`;
      }
    }
    return `${targetPm}${space}${word}`;
  };

  return text.replace(CODE_REGION_REGEX, (codeBlock) => {
    // Pass 1: replace compound "<pm> run" → "<selected> run"
    let result = codeBlock.replace(PM_RUN_REGEX, `${targetPm} run`);
    // Pass 2: replace bare "<pm>" (not followed by "run") → "<selected>"
    result = result.replace(PM_BARE_REGEX, replaceBare);
    return result;
  });
}
