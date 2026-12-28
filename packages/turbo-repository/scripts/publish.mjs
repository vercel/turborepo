#!/usr/bin/env node

import path from "path";
import execa from "execa";
import fs from "fs-extra";

const cwd = process.cwd();
let platform = process.argv[process.argv.length - 1];

if (platform.endsWith("publish.mjs")) {
  platform = "darwin-arm64";
}
console.log("platform", platform);

(async function () {
  try {
    let version = JSON.parse(
      await fs.readFile(path.join(cwd, "js", "package.json"))
    ).version;

    let nativePackagesDir = path.join(cwd, "npm");

    try {
      let binaryName = `repository.${platform}.node`;
      await fs.copy(
        path.join(cwd, "native/@turbo", binaryName),
        path.join(nativePackagesDir, platform, binaryName)
      );
      let pkg = JSON.parse(
        await fs.readFile(
          path.join(nativePackagesDir, platform, "package.json")
        )
      );
      pkg.version = version;
      await fs.writeFile(
        path.join(nativePackagesDir, platform, "package.json"),
        JSON.stringify(pkg, null, 2)
      );
      await execa(
        `npm`,
        [`pack`, `${path.join(nativePackagesDir, platform)}`],
        {
          stdio: "inherit"
        }
      );
    } catch (err) {
      console.error(`Failed to publish`, platform, err);

      if (
        err.message &&
        err.message.includes(
          "You cannot publish over the previously published versions"
        )
      ) {
        console.error("Ignoring already published error", platform, err);
      } else {
        throw err;
      }
    }
  } catch (err) {
    console.error(err);
    process.exit(1);
  }
})();
