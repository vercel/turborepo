import path from "node:path";
import fs from "fs-extra";
import type { PackageJson, PackageManager } from "@turbo/utils/types";
import { TransformError } from "./errors";
import type { TransformInput, TransformResult } from "./types";

const meta = {
  name: "update-commands-in-readme"
};

const PACKAGE_MANAGERS: Array<PackageManager> = ["pnpm", "npm", "yarn", "bun"];

const PM_SUBCOMMANDS = new Set([
  "install",
  "i",
  "add",
  "init",
  "create",
  "remove",
  "rm",
  "uninstall",
  "update",
  "up",
  "upgrade",
  "link",
  "unlink",
  "login",
  "logout",
  "publish",
  "pack",
  "ci",
  "audit",
  "outdated",
  "why",
  "config"
]);

const PM_RUN_PATTERN = PACKAGE_MANAGERS.map((pm) => `${pm} run`).join("|");
const PM_BARE_PATTERN = PACKAGE_MANAGERS.join("|");

const PM_RUN_REGEX = new RegExp(`\\b(?:${PM_RUN_PATTERN})\\b`, "g");
const PM_BARE_REGEX = new RegExp(
  `\\b(?:${PM_BARE_PATTERN})\\b(?!\\s+run)(?:([ \\t]+)([\\w-]+(?:[:.][\\w-]+)*))?`,
  "g"
);

// A script invocation from another package manager, plus the rest of its command
const PM_SCRIPT_ARGS_REGEX =
  /\b(?:pnpm|yarn|bun)([ \t]+run)?([ \t]+)(\w[\w-]*(?:[:.][\w-]+)*)(?=([ \t][^\n`&|;#]*))/g;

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
    const pkgJson = (await fs
      .readJson(path.join(prompts.root, "package.json"))
      .catch(() => null)) as Partial<PackageJson> | null;
    const rawScripts =
      pkgJson &&
      typeof pkgJson === "object" &&
      pkgJson.scripts &&
      typeof pkgJson.scripts === "object" &&
      !Array.isArray(pkgJson.scripts)
        ? pkgJson.scripts
        : {};
    const updatedData = replacePackageManagerReferences(
      prompts.packageManager.name,
      data,
      Object.keys(rawScripts)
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
  text: string,
  scripts: Array<string> = []
): string {
  const replaceBare = (_match: string, space = "", word = ""): string => {
    if (targetPm === "npm" || targetPm === "bun") {
      const execBin = targetPm === "npm" ? "npx" : "bunx";
      // "npm exec" consumes flags such as "--filter", and "bun exec" runs a shell string
      if (word === "exec" || word === "dlx") {
        return execBin;
      }
      if (word === "turbo") {
        return `${execBin}${space}${word}`;
      }
      // "bun build" and "bun test" run Bun's own tools instead of the script
      if (scripts.includes(word) && !PM_SUBCOMMANDS.has(word)) {
        return `${targetPm} run${space}${word}`;
      }
    }
    return `${targetPm}${space}${word}`;
  };

  // npm reads flags as its own config unless they come after "--"
  const separateScriptArgs = (
    match: string,
    run: string | undefined,
    space: string,
    word: string,
    args: string
  ): string => {
    const isScript =
      run !== undefined ||
      (scripts.includes(word) &&
        !PM_SUBCOMMANDS.has(word) &&
        !["exec", "dlx", "turbo"].includes(word));
    // Only flags ahead of an existing "--" still need one
    const hasFlags = /[ \t]--?[a-zA-Z]/.test(args.split(/[ \t]--(?!\S)/)[0]);

    return isScript && hasFlags ? `npm run${space}${word} --` : match;
  };

  return text.replace(CODE_REGION_REGEX, (codeBlock) => {
    let result =
      targetPm === "npm"
        ? codeBlock.replace(PM_SCRIPT_ARGS_REGEX, separateScriptArgs)
        : codeBlock;
    result = result.replace(PM_RUN_REGEX, `${targetPm} run`);
    result = result.replace(PM_BARE_REGEX, replaceBare);
    return result;
  });
}
