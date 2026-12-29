import path from "node:path";
import fs from "fs-extra";
import { major } from "semver";
import { describe, it, expect } from "@jest/globals";
import {
  TRANSFORMS,
  findTransform,
  loadAllTransforms
} from "../src/utils/load-transformers";
import { V1_TRANSFORMS } from "../src/transforms/v1";

function transformFiles(directory: string): Array<string> {
  return fs
    .readdirSync(path.join(__dirname, directory))
    .filter((file) => file.endsWith(".ts") && file !== "index.ts")
    .map((file) => file.slice(0, -".ts".length))
    .sort();
}

describe("load-transformers", () => {
  it("lists every current transform file in order", () => {
    expect(TRANSFORMS.map((transformer) => transformer.name)).toEqual(
      transformFiles("../src/transforms")
    );
  });

  it("lists every v1 transform file in order", () => {
    expect(V1_TRANSFORMS.map((transformer) => transformer.name)).toEqual(
      transformFiles("../src/transforms/v1")
    );
  });

  it("has a transformer function for every transform", () => {
    for (const transformer of [...TRANSFORMS, ...V1_TRANSFORMS]) {
      expect(transformer.name.length).toBeGreaterThan(0);
      expect(transformer.description.length).toBeGreaterThan(0);
      expect(transformer.introducedIn.length).toBeGreaterThan(0);
      expect(transformer.transformer).toEqual(expect.any(Function));
    }
  });

  it("keeps 1.x transforms in the v1 folder except add-package-manager", () => {
    for (const transformer of V1_TRANSFORMS) {
      expect(major(transformer.introducedIn)).toBeLessThan(2);
    }

    const currentV1Transforms = TRANSFORMS.filter(
      (transformer) => major(transformer.introducedIn) < 2
    );
    expect(currentV1Transforms.map((transformer) => transformer.name)).toEqual([
      "add-package-manager"
    ]);
  });

  it("finds current and v1 transforms by name", () => {
    expect(findTransform("add-package-manager")?.name).toBe(
      "add-package-manager"
    );
    expect(findTransform("clean-globs")?.name).toBe("clean-globs");
    expect(findTransform("missing-transform")).toBeUndefined();
  });

  it("loads all transforms sorted by name", () => {
    const allTransforms = loadAllTransforms();
    const names = allTransforms.map((transformer) => transformer.name);

    expect(names).toEqual([...names].sort());
    expect(names).toEqual(
      expect.arrayContaining([
        ...TRANSFORMS.map((transformer) => transformer.name),
        ...V1_TRANSFORMS.map((transformer) => transformer.name)
      ])
    );
  });
});
