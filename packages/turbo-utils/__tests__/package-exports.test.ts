import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "@jest/globals";

const packageRoot = path.join(__dirname, "..");
const packageJson = JSON.parse(
  fs.readFileSync(path.join(packageRoot, "package.json"), "utf8")
) as {
  exports?: Record<string, string>;
  main?: string;
  module?: string;
  types?: string;
};

describe("@turbo/utils entry points", () => {
  it("exposes one subpath per source module and no root barrel", () => {
    const exports = packageJson.exports ?? {};
    const sourceFiles = fs
      .readdirSync(path.join(packageRoot, "src"))
      .filter((file) => file.endsWith(".ts"))
      .map((file) => file.slice(0, -".ts".length))
      .sort();

    expect(sourceFiles).not.toContain("index");
    expect(exports["."]).toBeUndefined();
    expect(packageJson.main).toBeUndefined();
    expect(packageJson.module).toBeUndefined();
    expect(packageJson.types).toBeUndefined();
    expect(Object.keys(exports).sort()).toEqual(
      sourceFiles.map((file) => `./${file}`)
    );

    for (const [entry, target] of Object.entries(exports)) {
      expect(target).toBe(`./src/${entry.slice(2)}.ts`);
      expect(fs.existsSync(path.join(packageRoot, target))).toBe(true);
    }
  });
});
