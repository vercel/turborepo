import path from "node:path";
import fs from "fs-extra";
import type { PackageJson } from "@turbo/utils/types";
import { isDefaultExample } from "../utils/is-default-example";
import type { TransformInput, TransformResult, MetaJson } from "./types";
import { TransformError } from "./errors";

const REPO_NAMES = ["turbo", "turborepo"];

const meta = {
  name: "official-starter"
};

export async function transform(args: TransformInput): TransformResult {
  const { prompts, example, opts } = args;

  const defaultExample = isDefaultExample(example.name);
  const isOfficialStarter =
    !example.repo ||
    (example.repo.username === "vercel" &&
      REPO_NAMES.includes(example.repo.name));

  if (!isOfficialStarter) {
    return { result: "not-applicable", ...meta };
  }

  const rootPackageJsonPath = path.join(prompts.root, "package.json");
  const rootMetaJsonPath = path.join(prompts.root, "meta.json");
  const hasPackageJson = fs.existsSync(rootPackageJsonPath);

  let metaJson: MetaJson | undefined;

  try {
    metaJson = fs.readJsonSync(rootMetaJsonPath) as MetaJson;
    fs.rmSync(rootMetaJsonPath, { force: true });
  } catch (_err) {
    // do nothing
  }

  if (hasPackageJson) {
    let packageJsonContent: PackageJson | undefined;
    try {
      packageJsonContent = fs.readJsonSync(rootPackageJsonPath) as
        | PackageJson
        | undefined;
    } catch {
      throw new TransformError("Unable to read package.json", {
        transform: meta.name,
        fatal: false
      });
    }

    if (packageJsonContent) {
      if (defaultExample) {
        packageJsonContent.name = prompts.projectName;
      }

      if (packageJsonContent.devDependencies?.turbo) {
        if (opts.turboVersion) {
          packageJsonContent.devDependencies.turbo = opts.turboVersion;
        } else {
          // eslint-disable-next-line @typescript-eslint/no-var-requires -- Have to go get package.json
          const version = (require("../../package.json") as { version: string })
            .version;
          packageJsonContent.devDependencies.turbo = `^${version}`;
        }
      }

      try {
        fs.writeJsonSync(rootPackageJsonPath, packageJsonContent, {
          spaces: 2
        });
      } catch (err) {
        throw new TransformError("Unable to write package.json", {
          transform: meta.name,
          fatal: false
        });
      }
    }
  }

  return { result: "success", metaJson, ...meta };
}
